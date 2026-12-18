//! Runs `ast_grep` (and its `count` mode) outside MCP, for benchmarks and comparisons with `sg`:
//! `cargo run --release -p ot-ast --example ast_grep -- <root> [count] '<json args>'`.

use std::time::Instant;

use ot_ast::{Ast, GrepArgs};
use ot_core::Root;

fn main() -> Result<(), String> {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.len() < 2 {
        return Err("usage: ast_grep <root> [count] '<json args>'".into());
    }
    let json = argv.pop().unwrap_or_default();
    let count = argv.get(1).is_some_and(|a| a == "count");
    let root = Root::new(&argv[0]).map_err(|e| e.to_string())?;
    let query: GrepArgs = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    let ast = Ast::new(root);
    let start = Instant::now();
    let out = if count {
        serde_json::to_string(&ast.count_matches(&query)?)
    } else {
        serde_json::to_string(&ast.grep_matches(&query)?)
    }
    .map_err(|e| e.to_string())?;
    eprintln!("{:.2?}", start.elapsed());
    println!("{out}");
    Ok(())
}
