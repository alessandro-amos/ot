use std::collections::HashMap;
use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};

use crate::ext::Extension;
use crate::schema::compact_object_schema;

/// The single MCP server agents talk to. Every extension's tool is published as
/// `<extension>_<tool>` (MCP clients flatten dots, so the prefix is the namespace) with compacted
/// schemas.
pub struct Gateway {
    extensions: Vec<Arc<dyn Extension>>,
    tools: Vec<Tool>,
    /// Published name → its route.
    routes: HashMap<String, Route>,
}

struct Route {
    extension: usize,
    /// Tool name inside the extension.
    inner: String,
    /// Argument names the tool accepts; `None` when its schema allows any.
    known_args: Option<Vec<String>>,
}

impl Route {
    /// Rejects argument names the schema does not declare. Serde cannot (`deny_unknown_fields`
    /// does not work with `#[serde(flatten)]`), and a misspelled filter silently widens results.
    fn check_args(
        &self,
        name: &str,
        args: Option<&rmcp::model::JsonObject>,
    ) -> Result<(), ErrorData> {
        let (Some(known), Some(args)) = (&self.known_args, args) else {
            return Ok(());
        };
        let unknown: Vec<&str> = args
            .keys()
            .filter(|k| !known.contains(k))
            .map(String::as_str)
            .collect();
        if unknown.is_empty() {
            return Ok(());
        }
        Err(ErrorData::invalid_params(
            format!(
                "{name}: unknown argument(s) {}; accepted: {}",
                unknown.join(", "),
                known.join(", ")
            ),
            None,
        ))
    }
}

/// Suffix of every published tool that may change something. MCP permissions in agent clients
/// match the tool name only (the resource is always `*`), so one rule such as
/// `{ action: "ot_*_write", effect: "deny" }` keeps an agent read-only, including for tools added
/// later.
pub const WRITE_SUFFIX: &str = "_write";

/// Whether a tool declares itself read-only (`annotations.readOnlyHint: true`).
#[must_use]
pub fn is_read_only(tool: &Tool) -> bool {
    tool.annotations.as_ref().and_then(|a| a.read_only_hint) == Some(true)
}

/// `<prefix>_<tool>` with every character outside `[A-Za-z0-9_-]` turned into `_` (the set MCP
/// clients accept; an external server may name a tool `db.query`), plus [`WRITE_SUFFIX`] unless
/// the tool declares itself read-only. An external tool without annotations counts as writing.
fn published_name(prefix: &str, tool: &str, read_only: bool) -> String {
    let mut name: String = format!("{prefix}_{tool}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !read_only && !name.ends_with(WRITE_SUFFIX) {
        name.push_str(WRITE_SUFFIX);
    }
    name
}

/// Property names of an input schema, unless it accepts additional properties.
fn known_args(schema: &rmcp::model::JsonObject) -> Option<Vec<String>> {
    if schema
        .get("additionalProperties")
        .is_some_and(|v| v != false)
    {
        return None;
    }
    let props = schema.get("properties")?.as_object()?;
    Some(props.keys().cloned().collect())
}

/// Error from [`Gateway::new`].
#[derive(Debug)]
pub struct DuplicateTool(pub String);

impl std::fmt::Display for DuplicateTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "two extensions publish the tool `{}`", self.0)
    }
}

impl std::error::Error for DuplicateTool {}

impl Gateway {
    /// # Errors
    /// Fails when two extensions end up publishing the same prefixed name.
    pub fn new(
        extensions: impl IntoIterator<Item = (String, Arc<dyn Extension>)>,
    ) -> Result<Self, DuplicateTool> {
        let mut gateway = Self {
            extensions: Vec::new(),
            tools: Vec::new(),
            routes: HashMap::new(),
        };
        for (prefix, ext) in extensions {
            let index = gateway.extensions.len();
            for mut tool in ext.tools() {
                let inner = tool.name.to_string();
                let name = published_name(prefix.as_str(), &inner, is_read_only(&tool));
                let known_args = known_args(&tool.input_schema);
                let route = Route {
                    extension: index,
                    inner,
                    known_args,
                };
                if gateway.routes.insert(name.clone(), route).is_some() {
                    return Err(DuplicateTool(name));
                }
                tool.name = name.into();
                tool.input_schema = Arc::new(compact_object_schema(&tool.input_schema));
                if let Some(out) = &tool.output_schema {
                    tool.output_schema = Some(Arc::new(compact_object_schema(out)));
                }
                gateway.tools.push(tool);
            }
            gateway.extensions.push(ext);
        }
        gateway.tools.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(gateway)
    }

    #[must_use]
    pub fn tools(&self) -> &[Tool] {
        &self.tools
    }
}

impl ServerHandler for Gateway {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ot", env!("CARGO_PKG_VERSION")))
            .with_instructions(crate::INSTRUCTIONS)
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(self.tools.clone())))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|t| t.name == name).cloned()
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let Some(route) = self.routes.get(request.name.as_ref()) else {
            return Err(ErrorData::invalid_params(
                format!("unknown tool `{}`", request.name),
                None,
            ));
        };
        route.check_args(&request.name, request.arguments.as_ref())?;
        request.name = route.inner.clone().into();
        self.extensions[route.extension]
            .call(request, context)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn obj(v: Value) -> rmcp::model::JsonObject {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn unknown_args_are_rejected_with_the_accepted_list() {
        let schema = obj(json!({"type": "object", "properties": {"glob": {}, "path": {}}}));
        let route = Route {
            extension: 0,
            inner: "find".into(),
            known_args: known_args(&schema),
        };
        assert!(
            route
                .check_args("search_find", Some(&obj(json!({"glob": "*.rs"}))))
                .is_ok()
        );
        assert!(route.check_args("search_find", None).is_ok());
        let err = route
            .check_args("search_find", Some(&obj(json!({"globs": "*.rs"}))))
            .unwrap_err();
        assert_eq!(
            err.message,
            "search_find: unknown argument(s) globs; accepted: glob, path"
        );
    }

    #[test]
    fn published_names_are_client_safe() {
        assert_eq!(published_name("spike", "db.query", true), "spike_db_query");
        assert_eq!(published_name("spike", "ast/grep", true), "spike_ast_grep");
        assert_eq!(
            published_name("search", "grep_count", true),
            "search_grep_count"
        );
    }

    #[test]
    fn tools_not_declared_read_only_get_the_write_suffix() {
        assert_eq!(published_name("db", "exec", false), "db_exec_write");
        assert_eq!(published_name("run", "fmt_write", false), "run_fmt_write");
        assert_eq!(published_name("db", "query", true), "db_query");
    }

    #[test]
    fn open_schemas_accept_anything() {
        let schema = obj(json!({"properties": {"a": {}}, "additionalProperties": true}));
        assert_eq!(known_args(&schema), None);
        assert_eq!(known_args(&obj(json!({"type": "object"}))), None);
    }
}
