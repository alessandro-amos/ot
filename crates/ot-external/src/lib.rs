//! External extensions: any stdio MCP server, mounted under `<name>_`.
//!
//! ```toml
//! [ext.opensc]
//! command = ["target/release/opensc-ot"]   # relative paths resolve against the project root
//! env = { RUST_LOG = "warn" }               # optional
//! ```
//!
//! `ot` runs one process per open project, so a child must not start just to be listed: its tool
//! list is cached on disk, keyed by the command, its environment and the program file's size and
//! mtime (rebuilding the binary invalidates it). The child starts on the first call, or on a cache
//! miss, and is restarted once if it died.

mod cache;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ot_core::config::Options;
use ot_core::{BoxFuture, Extension, Root};
use rmcp::model::{CallToolRequestParams, CallToolResponse, Tool};
use rmcp::service::{RequestContext, RunningService};
use rmcp::transport::TokioChildProcess;
use rmcp::{ErrorData, RoleClient, RoleServer, ServiceExt};
use tokio::process::Command;
use tokio::sync::Mutex;

/// The child command, resolved from `[ext.<name>]` options.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Spec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
}

impl Spec {
    /// # Errors
    /// `command` missing, empty or not a list of strings; `env` not a table of strings.
    pub fn from_options(root: &Root, options: &Options) -> Result<Self, String> {
        let command = options
            .get("command")
            .and_then(toml::Value::as_array)
            .ok_or("`command` must be a list, e.g. command = [\"my-server\", \"--stdio\"]")?;
        let mut words = command.iter().map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or("`command` items must be strings")
        });
        let program = words.next().ok_or("`command` is empty")??;
        let args = words.collect::<Result<Vec<_>, _>>()?;
        let env = match options.get("env") {
            None => BTreeMap::new(),
            Some(toml::Value::Table(t)) => t
                .iter()
                .map(|(k, v)| match v.as_str() {
                    Some(s) => Ok((k.clone(), s.to_owned())),
                    None => Err(format!("`env.{k}` must be a string")),
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err("`env` must be a table of strings".into()),
        };
        let cwd = root.path().to_path_buf();
        let program = if program.contains('/') {
            cwd.join(program)
        } else {
            PathBuf::from(program)
        };
        Ok(Self {
            program,
            args,
            env,
            cwd,
        })
    }

    fn command(&self) -> Command {
        let mut cmd = ot_core::sys::command(&self.program);
        cmd.args(&self.args).envs(&self.env).current_dir(&self.cwd);
        cmd
    }
}

type Client = RunningService<RoleClient, ()>;

pub struct External {
    name: String,
    spec: Spec,
    tools: Vec<Tool>,
    client: Mutex<Option<Client>>,
}

/// Builds an external extension: tools from the cache, or from a child started now (kept running).
///
/// # Errors
/// Bad options, or a cache miss where the child cannot start or list its tools.
pub async fn extension(
    name: &str,
    root: &Root,
    options: &Options,
) -> Result<Arc<dyn Extension>, String> {
    let spec = Spec::from_options(root, options)?;
    let key = cache::key(&spec);
    let cache_file = cache::file(name, key);
    let (tools, client) = if let Some(tools) = cache_file.as_deref().and_then(cache::read) {
        (tools, None)
    } else {
        let client = start(&spec).await?;
        let tools = client
            .peer()
            .list_all_tools()
            .await
            .map_err(|e| e.to_string())?;
        if let Some(file) = &cache_file {
            cache::write(file, &tools);
        }
        (tools, Some(client))
    };
    Ok(Arc::new(External {
        name: name.to_owned(),
        spec,
        tools,
        client: Mutex::new(client),
    }))
}

async fn start(spec: &Spec) -> Result<Client, String> {
    let transport = TokioChildProcess::new(spec.command())
        .map_err(|e| format!("cannot start {}: {e}", display(&spec.program)))?;
    ().serve(transport)
        .await
        .map_err(|e| format!("{}: {e}", display(&spec.program)))
}

fn display(p: &Path) -> String {
    p.display().to_string()
}

impl External {
    async fn call_once(&self, request: CallToolRequestParams) -> Result<CallToolResponse, String> {
        let peer = {
            let mut guard = self.client.lock().await;
            if guard.as_ref().is_none_or(RunningService::is_closed) {
                *guard = Some(start(&self.spec).await?);
            }
            guard
                .as_ref()
                .map(|c| c.peer().clone())
                .ok_or("child not running")?
        };
        peer.call_tool_once(request)
            .await
            .map_err(|e| e.to_string())
    }
}

impl Extension for External {
    fn tools(&self) -> Vec<Tool> {
        self.tools.clone()
    }

    fn call(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> BoxFuture<'_, Result<CallToolResponse, ErrorData>> {
        Box::pin(async move {
            match self.call_once(request.clone()).await {
                Ok(response) => Ok(response),
                // A child that died mid-session is restarted once.
                Err(first) => {
                    *self.client.lock().await = None;
                    self.call_once(request).await.map_err(|second| {
                        ErrorData::internal_error(
                            format!(
                                "extension `{}`: {first}; after restart: {second}",
                                self.name
                            ),
                            None,
                        )
                    })
                }
            }
        })
    }
}
