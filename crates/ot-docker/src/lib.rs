//! `docker` extension: read-only views of containers, logs and compose files, on the `docker` CLI.
//!
//! Nothing here starts, stops or execs into containers. Every tool runs one `docker` command with
//! JSON output (`--format '{{json .}}'`, `inspect`, `compose config --format json`) and returns
//! typed results; user strings are passed after `--` or as `--flag=value`, so they never become
//! flags. Environment values whose names look like secrets become `***`, and URL credentials
//! (`scheme://user:pw@`, `scheme://:pw@`, `scheme://token@`) are masked in env, commands and
//! health output. `compose` reads only files inside the project that the deny list allows (see
//! [`files`]).
//!
//! The CLI rather than the Engine API (`bollard`): it honors the user's docker context, config
//! and credentials exactly as their shell does, `compose config` has no API equivalent, and it
//! adds no async HTTP stack for a few calls a minute.
//!
//! Options (`[ext.docker]`): `secret_patterns = ["*_WEBHOOK", "^STRIPE_", …]`, more variable names
//! to mask besides [`ot_core::SECRET_WORDS`] and `AUTH`/`COOKIE`/`SESSION` (case-insensitive; a
//! pattern with `*`/`?` is a glob on the whole name, anything else a regex found anywhere).

pub mod files;
mod logs;
mod mask;
mod parse;

use std::sync::Arc;
use std::time::Duration;

use ot_core::config::Options;
use ot_core::run::{self, Limits};
use ot_core::{Extension, OneOrMany, Page, PageArgs, Root, Routed, Window};
use regex::{Regex, RegexBuilder};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{Json, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use tokio::process::Command;

pub use logs::{ContainerLogs, Filter, Level};
pub use mask::{Env, EnvMode, Masker};
pub use parse::{Compose, ComposeLabels, Container, Health, Inspected, Service, Stat, json_lines};

const QUICK: Limits = Limits {
    timeout: Duration::from_secs(30),
    cap: 16 << 20,
};
const SLOW: Limits = Limits {
    timeout: Duration::from_secs(60),
    cap: 16 << 20,
};
const LOGS: Limits = Limits {
    timeout: Duration::from_secs(30),
    cap: 32 << 20,
};

/// Builds the extension from `[ext.docker]` options. Runs nothing.
///
/// # Errors
/// Invalid options.
pub fn extension(root: Root, options: &Options) -> Result<Arc<dyn Extension>, String> {
    let docker = Docker::new(root, options)?;
    Ok(Arc::new(Routed::new(docker, Docker::tool_router())))
}

pub struct Docker {
    root: Root,
    masker: Masker,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct PsArgs {
    // Include stopped containers (docker ps -a)
    pub all: Option<bool>,
    /// Regex on name, image or service (case-insensitive)
    #[serde(rename = "match")]
    pub pattern: Option<String>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LogsArgs {
    /// Names or ids
    pub containers: OneOrMany,
    /// Lines read per container, before filters (default 300; 0 = all)
    pub tail: Option<usize>,
    /// `10m`, `2026-12-17T10:00`
    pub since: Option<String>,
    pub until: Option<String>,
    /// Regex (case-insensitive)
    pub grep: Option<String>,
    /// Minimum level; continuation lines of a kept entry (tracebacks) stay
    pub level: Option<Level>,
    /// Newest lines kept per container (default 80; 0 = all)
    pub max_lines: Option<usize>,
    /// Longer lines are cut (default 400; 0 = no cut)
    pub max_line_chars: Option<usize>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InspectArgs {
    /// Names or ids
    pub containers: OneOrMany,
    pub env: Option<EnvMode>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct StatsArgs {
    /// Names or ids (default: all running)
    pub containers: Option<OneOrMany>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ComposeArgs {
    /// Compose file or its directory (default: root)
    pub path: Option<String>,
    pub services: Option<OneOrMany>,
    pub env: Option<EnvMode>,
}

#[tool_router]
impl Docker {
    #[tool(
        description = "Containers (docker ps). 200/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn ps(
        &self,
        Parameters(args): Parameters<PsArgs>,
    ) -> Result<Json<Page<Container>>, String> {
        self.containers(args).await.map(Json)
    }

    #[tool(
        description = "Recent log lines per container, ANSI-stripped, stdout and stderr in \
                       order, filtered, repeats collapsed.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn logs(
        &self,
        Parameters(args): Parameters<LogsArgs>,
    ) -> Result<Json<Page<ContainerLogs>>, String> {
        self.container_logs(args).await.map(Json)
    }

    #[tool(
        description = "Compact docker inspect: state, health (last probe), restarts, ports, \
                       mounts, networks, command, compose labels, env (secrets masked). 50/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn inspect(
        &self,
        Parameters(args): Parameters<InspectArgs>,
    ) -> Result<Json<Page<Inspected>>, String> {
        self.inspect_containers(args).await.map(Json)
    }

    #[tool(
        description = "One CPU/memory/IO snapshot per running container (docker stats \
                       --no-stream). 200/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn stats(
        &self,
        Parameters(args): Parameters<StatsArgs>,
    ) -> Result<Json<Page<Stat>>, String> {
        self.snapshot(args).await.map(Json)
    }

    #[tool(
        description = "Resolved compose file (docker compose config: interpolation and overrides \
                       applied), summarized per service, env masked.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn compose(
        &self,
        Parameters(args): Parameters<ComposeArgs>,
    ) -> Result<Json<Compose>, String> {
        self.compose_config(args).await.map(Json)
    }
}

impl Docker {
    /// # Errors
    /// Invalid options.
    pub fn new(root: Root, options: &Options) -> Result<Self, String> {
        let mut extra = Vec::new();
        for (key, value) in options {
            match (key.as_str(), value) {
                ("secret_patterns", toml::Value::Array(items)) => {
                    for item in items {
                        let p = item
                            .as_str()
                            .ok_or("`secret_patterns` items must be strings")?;
                        extra.push(p.to_owned());
                    }
                }
                ("secret_patterns", _) => return Err("`secret_patterns` must be a list".into()),
                (other, _) => return Err(format!("[ext.docker]: unknown option `{other}`")),
            }
        }
        Ok(Self {
            root,
            masker: Masker::new(&extra)?,
        })
    }

    /// # Errors
    /// docker fails, or `match` is not a valid regex.
    pub async fn containers(&self, args: PsArgs) -> Result<Page<Container>, String> {
        let rx = args.pattern.as_deref().map(regex).transpose()?;
        let mut cmd = docker(["ps", "--no-trunc", "--format", "{{json .}}"]);
        if args.all == Some(true) {
            cmd.arg("--all");
        }
        let rows = json_lines(&run::run(cmd, QUICK).await?.checked()?)?;
        let mut window = Window::new(args.page, 200);
        window.extend(rows.iter().map(Container::from_ps).filter(|c| {
            rx.as_ref().is_none_or(|rx| {
                [Some(&c.name), Some(&c.image), c.service.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|s| rx.is_match(s))
            })
        }));
        Ok(window.finish())
    }

    /// Reads every container concurrently; a container that fails is reported in `errors`.
    ///
    /// # Errors
    /// No container named, or an invalid `grep` regex.
    pub async fn container_logs(&self, args: LogsArgs) -> Result<Page<ContainerLogs>, String> {
        let names = names(args.containers)?;
        let filter = Arc::new(Filter {
            grep: args.grep.as_deref().map(regex).transpose()?,
            level: args.level,
            max_lines: args.max_lines.unwrap_or(80),
            max_line_chars: args.max_line_chars.unwrap_or(400),
        });
        let tail = match args.tail.unwrap_or(300) {
            0 => "all".to_owned(),
            n => n.to_string(),
        };
        let mut jobs = tokio::task::JoinSet::new();
        for (i, name) in names.into_iter().enumerate() {
            let mut cmd = docker(["logs", &format!("--tail={tail}")]);
            if let Some(since) = &args.since {
                cmd.arg(format!("--since={since}"));
            }
            if let Some(until) = &args.until {
                cmd.arg(format!("--until={until}"));
            }
            cmd.arg("--").arg(&name);
            let filter = Arc::clone(&filter);
            jobs.spawn(async move {
                let out = run::run_merged(cmd, LOGS)
                    .await
                    .and_then(run::Output::checked);
                (
                    i,
                    out.map(|raw| filter.apply(name.clone(), &raw))
                        .map_err(|e| format!("{name}: {e}")),
                )
            });
        }
        let mut done: Vec<_> = jobs.join_all().await;
        done.sort_by_key(|(i, _)| *i);
        let mut window = Window::new(args.page, 0);
        for (_, result) in done {
            match result {
                Ok(logs) => window.push(logs),
                Err(e) => window.error(e),
            }
        }
        Ok(window.finish())
    }

    /// Containers that do not exist are reported in `errors` next to the ones that do.
    ///
    /// # Errors
    /// No container named, or docker fails for every one.
    pub async fn inspect_containers(&self, args: InspectArgs) -> Result<Page<Inspected>, String> {
        let names = names(args.containers)?;
        let mut cmd = docker(["inspect", "--type=container", "--"]);
        cmd.args(&names);
        let out = run::run(cmd, QUICK).await?;
        let found: Vec<Value> = serde_json::from_str(&out.stdout).unwrap_or_default();
        if !out.status.success() && found.is_empty() {
            return Err(out.failure());
        }
        let mode = args.env.unwrap_or_default();
        let mut window = Window::new(args.page, 50);
        if !out.status.success() {
            out.stderr
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .for_each(|l| window.error(l));
        }
        window.extend(
            found
                .iter()
                .map(|c| Inspected::from_inspect(c, &self.masker, mode)),
        );
        Ok(window.finish())
    }

    /// # Errors
    /// docker fails.
    pub async fn snapshot(&self, args: StatsArgs) -> Result<Page<Stat>, String> {
        let mut cmd = docker(["stats", "--no-stream", "--format", "{{json .}}", "--"]);
        cmd.args(args.containers.map(OneOrMany::into_vec).unwrap_or_default());
        let rows = json_lines(&run::run(cmd, SLOW).await?.checked()?)?;
        let mut window = Window::new(args.page, 200);
        window.extend(rows.iter().map(Stat::from_stats));
        Ok(window.finish())
    }

    /// # Errors
    /// See [`files::plan`]; docker compose fails.
    pub async fn compose_config(&self, args: ComposeArgs) -> Result<Compose, String> {
        let plan = files::plan(&self.root, &self.root.resolve(args.path.as_deref()))?;
        let mut cmd = ot_core::sys::command("docker");
        cmd.args(plan.args()).current_dir(&plan.dir);
        let cfg: Value = serde_json::from_str(&run::run(cmd, SLOW).await?.checked()?)
            .map_err(|e| format!("unexpected docker compose output: {e}"))?;
        let want = args.services.map(OneOrMany::into_vec).unwrap_or_default();
        let mut summary =
            Compose::from_config(&cfg, &want, &self.masker, args.env.unwrap_or_default());
        summary.errors = (!plan.errors.is_empty()).then_some(plan.errors);
        Ok(summary)
    }
}

fn docker<'a>(args: impl IntoIterator<Item = &'a str>) -> Command {
    let mut cmd = ot_core::sys::command("docker");
    cmd.args(args);
    cmd
}

fn regex(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .map_err(|e| format!("invalid regex: {e}"))
}

fn names(containers: OneOrMany) -> Result<Vec<String>, String> {
    let names: Vec<String> = containers
        .into_vec()
        .into_iter()
        .filter(|n| !n.is_empty())
        .collect();
    if names.is_empty() {
        return Err("pass at least one container (name or id); see ps".into());
    }
    Ok(names)
}

#[cfg(test)]
mod tests;
