//! `ot`: one MCP server whose tools come from extensions enabled in `.ot.toml`.
//!
//! ```text
//! ot [serve]    serve MCP on stdio (what the agent client runs)
//! ot tools      print the published tools with their compacted schemas, then exit
//! ot --version
//! ```
//!
//! An `[ext.<name>]` table with `command` mounts an external MCP server; any other name must be an
//! extension built into this binary.

use std::process::ExitCode;
use std::sync::Arc;

use ot_core::config::Options;
use ot_core::{Config, Extension, Gateway, Root};
use rmcp::ServiceExt;
use rmcp::transport::stdio;

/// Extensions enabled when no config file exists anywhere.
const DEFAULT_EXTENSIONS: &[&str] = &["search", "ast", "lsp", "git"];

fn main() -> ExitCode {
    let cmd = std::env::args().nth(1);
    let result = match cmd.as_deref() {
        None | Some("serve") => run(serve()),
        Some("tools") => run(print_tools()),
        Some("--version" | "-V") => {
            println!("ot {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(other) => Err(format!(
            "unknown command `{other}`; usage: ot [serve|tools|--version]"
        )),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ot: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(work: impl Future<Output = Result<(), String>>) -> Result<(), String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(work)
}

async fn serve() -> Result<(), String> {
    let running = gateway()
        .await?
        .serve(stdio())
        .await
        .map_err(|e| e.to_string())?;
    running.waiting().await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn print_tools() -> Result<(), String> {
    let gateway = gateway().await?;
    let json = serde_json::to_string_pretty(gateway.tools()).map_err(|e| e.to_string())?;
    println!("{json}");
    Ok(())
}

/// Builds the gateway for the working directory. An extension that fails to load is reported on
/// stderr and skipped, so one bad entry never takes the other tools down.
async fn gateway() -> Result<Gateway, String> {
    // The client sets the working directory to the project; `$PWD` is not reliable (OpenCode
    // passes the service's `/`).
    let cwd = std::env::current_dir().map_err(|e| format!("working directory: {e}"))?;
    let mut root = Root::new(&cwd).map_err(|e| format!("{}: {e}", cwd.display()))?;
    let config = match Config::load(&cwd).map_err(|e| e.to_string())? {
        Some(config) => {
            if let Some(deny) = &config.deny {
                root = root.with_deny(deny)?;
            }
            config
        }
        None => Config {
            extensions: DEFAULT_EXTENSIONS
                .iter()
                .map(|n| ((*n).to_owned(), Options::new()))
                .collect(),
            ..Config::default()
        },
    };
    let mut extensions = Vec::new();
    for (name, options) in &config.extensions {
        match load(name, &root, options, &config).await {
            Ok(ext) => extensions.push((name.clone(), ext)),
            Err(e) => eprintln!("ot: extension `{name}` skipped: {e}"),
        }
    }
    Gateway::new(extensions).map_err(|e| e.to_string())
}

/// Options that run programs (an external `command`, `lsp` `servers`) and extensions that run the
/// project's own code (`django`, `test`) must come from a trusted config file, not from a `.ot.toml` that
/// arrived with the repository.
fn refuse_untrusted(name: &str, config: &Config) -> Result<(), String> {
    let found = config
        .untrusted(name, Some("command"))
        .map(|p| (p, "`command`"))
        .or_else(|| {
            (name == "lsp")
                .then(|| config.untrusted(name, Some("servers")))
                .flatten()
                .map(|p| (p, "`servers`"))
        })
        .or_else(|| {
            matches!(name, "django" | "test")
                .then(|| config.untrusted(name, None))
                .flatten()
                .map(|p| (p, "this extension"))
        });
    match found {
        Some((path, what)) => Err(format!(
            "{what} in {} runs programs; trust that project by adding its directory to `trust = [...]` in the global config (~/.config/ot/config.toml)",
            path.display()
        )),
        None => Ok(()),
    }
}

#[allow(unused_variables)] // which arguments are used depends on the enabled features
async fn load(
    name: &str,
    root: &Root,
    options: &Options,
    config: &Config,
) -> Result<Arc<dyn Extension>, String> {
    refuse_untrusted(name, config)?;
    if options.contains_key("command") {
        return ot_external::extension(name, root, options).await;
    }
    match name {
        #[cfg(feature = "search")]
        "search" => ot_search::extension(root.clone(), options),
        #[cfg(feature = "ast")]
        "ast" => ot_ast::extension(root.clone(), options),
        #[cfg(feature = "lsp")]
        "lsp" => ot_lsp::extension(root.clone(), options),
        #[cfg(feature = "git")]
        "git" => ot_git::extension(root.clone(), options),
        // Connections merge across config files with a trust rule, so `db` reads every layer.
        #[cfg(feature = "db")]
        "db" => ot_db::extension(config),
        #[cfg(feature = "docker")]
        "docker" => ot_docker::extension(root.clone(), options),
        #[cfg(feature = "django")]
        "django" => ot_django::extension(root.clone(), options),
        #[cfg(feature = "test")]
        "test" => ot_test::extension(root.clone(), options),
        #[cfg(feature = "vue")]
        "vue" => ot_vue::extension(root.clone(), options),
        _ => Err("not built into this binary (external extensions need `command`)".into()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ot_core::config::Layer;

    use super::*;

    fn config(trusted: bool, ext: &str) -> Config {
        Config {
            layers: vec![Layer {
                path: PathBuf::from("/repo/.ot.toml"),
                trusted,
                extensions: [(ext.to_owned(), Options::new())].into_iter().collect(),
            }],
            ..Config::default()
        }
    }

    #[test]
    fn extensions_that_run_project_code_need_a_trusted_file() {
        for ext in ["django", "test"] {
            let err = refuse_untrusted(ext, &config(false, ext)).unwrap_err();
            assert!(
                err.contains("/repo/.ot.toml") && err.contains("trust = [...]"),
                "{err}"
            );
            assert!(refuse_untrusted(ext, &config(true, ext)).is_ok());
        }
        assert!(refuse_untrusted("search", &config(false, "search")).is_ok());
    }
}
