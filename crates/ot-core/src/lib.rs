//! Shared plumbing for `ot`, one MCP server whose tools come from extensions.
//!
//! - [`Gateway`]: the MCP server. Publishes every [`Extension`]'s tools as `<ext>_<tool>`.
//! - [`Routed`]: turns an rmcp `#[tool_router]` service into an [`Extension`].
//! - [`Page`] / [`PageArgs`] / [`Window`]: one paged result shape for every list tool, cut by item
//!   count and by a byte budget, always advancing at least one item per page.
//! - [`compact_schema`]: strips schema noise so the TypeScript signatures Code Mode shows stay short.
//! - [`Config`]: global `~/.config/ot/config.toml` merged with the project's `.ot.toml`.
//! - [`Root`]: resolves tool paths against the server's working directory.
//! - [`run`]: subprocesses with a timeout and a fail-fast output cap, for CLI-backed extensions.

mod args;
pub mod config;
mod deny;
mod ext;
mod gateway;
mod page;
mod root;
pub mod run;
mod schema;
mod secret;
pub mod sys;

pub use args::OneOrMany;
pub use config::Config;

/// Conventions shared by every tool, sent once as the MCP server instructions (clients show them
/// in the system prompt) instead of being repeated in each tool's schema. Keep it short: every
/// agent in the project pays for it.
pub const INSTRUCTIONS: &str = "Paging: pass offset: next until next is absent; limit: 0 = no \
limit (a byte cap still applies); counts are of items, not files. Paths are root-relative; line and \
col are 1-based.";
pub use deny::{DEFAULT_DENY, Deny};
pub use ext::{BoxFuture, Extension, Routed};
pub use gateway::{DuplicateTool, Gateway, WRITE_SUFFIX, is_read_only};
pub use page::{Page, PageArgs, Window, max_bytes};
pub use root::Root;
pub use schema::{compact_object_schema, compact_schema};
pub use secret::{SECRET_WORDS, SecretNames};
