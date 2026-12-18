//! Serves only the `django` extension over MCP stdio, rooted at the working directory, the way
//! `ot` mounts it. For manual runs before the extension is wired into `ot`.
//!
//! ```text
//! cd some/project && cargo run -p ot-django --example serve            # MCP on stdio
//! cd some/project && cargo run -p ot-django --example serve -- tools   # print the published tools
//! ```
//!
//! `OT_DJANGO_OPTIONS` may hold the `[ext.django]` table body as TOML.

use rmcp::ServiceExt;
use rmcp::transport::stdio;

fn main() -> Result<(), String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(run())
}

async fn run() -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let root = ot_core::Root::new(&cwd).map_err(|e| e.to_string())?;
    let options: ot_core::config::Options = std::env::var("OT_DJANGO_OPTIONS")
        .unwrap_or_default()
        .parse()
        .map_err(|e| format!("OT_DJANGO_OPTIONS: {e}"))?;
    let ext = ot_django::extension(root, &options)?;
    let gateway = ot_core::Gateway::new([("django".to_owned(), ext)]).map_err(|e| e.to_string())?;
    if std::env::args().nth(1).as_deref() == Some("tools") {
        let json = serde_json::to_string_pretty(gateway.tools()).map_err(|e| e.to_string())?;
        println!("{json}");
        return Ok(());
    }
    let running = gateway.serve(stdio()).await.map_err(|e| e.to_string())?;
    running.waiting().await.map_err(|e| e.to_string())?;
    Ok(())
}
