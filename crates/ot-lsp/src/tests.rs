use std::io::Cursor;
use std::path::Path;
use std::time::{Duration, Instant};

use lsp_types::SymbolKind;
use serde_json::json;

use super::*;
use crate::rpc::{frame, read_message};
use crate::text::{col_to_utf16, hover_text, path_to_uri, uri_to_path, utf16_to_col};

fn options(text: &str) -> Options {
    text.parse().unwrap()
}

// ---- framing ------------------------------------------------------------------------------

#[test]
fn frames_round_trip_back_to_back() {
    let mut bytes = frame(br#"{"id":1}"#);
    bytes.extend(b"content-length: 10\r\nContent-Type: application/vscode-jsonrpc\r\n\r\n{\"a\":\"\xc3\xa9\"}");
    let mut reader = Cursor::new(bytes);
    assert_eq!(read_message(&mut reader).unwrap(), Some(json!({"id": 1})));
    assert_eq!(read_message(&mut reader).unwrap(), Some(json!({"a": "é"})));
    assert_eq!(read_message(&mut reader).unwrap(), None);
}

#[test]
fn frame_header_counts_bytes() {
    let framed = frame("é".as_bytes());
    assert!(framed.starts_with(b"Content-Length: 2\r\n\r\n"));
}

#[test]
fn truncated_or_headerless_messages_fail() {
    let mut cut = Cursor::new(b"Content-Length: 10\r\n\r\n{}".to_vec());
    assert!(read_message(&mut cut).is_err());
    let mut eof_in_headers = Cursor::new(b"Content-Length: 2\r\n".to_vec());
    assert!(read_message(&mut eof_in_headers).is_err());
    let mut no_length = Cursor::new(b"X: 1\r\n\r\n{}".to_vec());
    assert!(read_message(&mut no_length).is_err());
}

// ---- conversions --------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn uris_round_trip_with_escapes() {
    let path = Path::new("/tmp/a dir/çà#?%/x.rs");
    let uri = path_to_uri(path);
    assert_eq!(uri, "file:///tmp/a%20dir/%C3%A7%C3%A0%23%3F%25/x.rs");
    assert_eq!(uri_to_path(&uri).unwrap(), path);
    assert_eq!(uri_to_path("file:///a/b%2"), Some("/a/b%2".into()));
    assert_eq!(uri_to_path("untitled:x"), None);
}

#[cfg(windows)]
#[test]
fn windows_server_paths_in_another_case_stay_relative() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("Src")).unwrap();
    std::fs::write(tmp.path().join("Src").join("A.rs"), "").unwrap();
    std::fs::write(tmp.path().join(".env"), "S=1").unwrap();
    let root = Root::new(tmp.path()).unwrap();
    let lower = ot_core::sys::slash(root.path()).to_lowercase();
    let p = crate::text::server_path(&format!("file:///{lower}/src/a.rs")).unwrap();
    assert_eq!(root.display(&p), "Src/A.rs");
    let env = crate::text::server_path(&format!("file:///{lower}/.ENV")).unwrap();
    assert!(!root.may_show(&env));
}

#[cfg(windows)]
#[test]
fn windows_uris_have_a_drive() {
    let path = Path::new(r"C:\a dir\x.rs");
    let uri = path_to_uri(path);
    assert_eq!(uri, "file:///C:/a%20dir/x.rs");
    assert_eq!(uri_to_path(&uri).unwrap(), path);
    assert_eq!(
        uri_to_path("file:///c%3A/a/x.rs").unwrap(),
        Path::new(r"C:\a\x.rs")
    );
}

#[test]
fn columns_count_characters_not_utf16_units() {
    let line = "let 🦀é = x;"; // 🦀 is 2 UTF-16 units, é is 1
    assert_eq!(col_to_utf16(line, 1), 0);
    assert_eq!(col_to_utf16(line, 6), 6); // 'é' starts after "let " + 🦀
    assert_eq!(col_to_utf16(line, 7), 7);
    assert_eq!(col_to_utf16(line, 100), 12); // clamps at the end
    assert_eq!(col_to_utf16(line, 0), 0);
    for col in 1..=12 {
        assert_eq!(utf16_to_col(line, col_to_utf16(line, col)), col);
    }
}

#[test]
fn clip_folds_and_cuts() {
    assert_eq!(clip("  a   b\tc ", 10), "a b c");
    assert_eq!(clip("abcdef", 4), "abc…");
    assert_eq!(clip("ééééé", 5), "ééééé");
}

#[test]
fn hover_drops_fences_and_rules() {
    let md = "```rust\nopensc_dbpf::refpack\n```\n\n```rust\npub fn f(x: u8) -> u8\n```\n\n---\n\nDocs  \nmore";
    assert_eq!(
        hover_text(md),
        "opensc_dbpf::refpack\npub fn f(x: u8) -> u8\nDocs\nmore"
    );
}

#[test]
fn owners_lose_impl_and_generics() {
    assert_eq!(owner("impl<R: Read> Package<R>"), "Package");
    assert_eq!(owner("impl<R> Display for Package<R>"), "Package");
    assert_eq!(owner("impl Foo"), "Foo");
    assert_eq!(owner("a::b::tests"), "tests");
    assert_eq!(owner("Class"), "Class");
}

#[test]
fn kinds_use_rust_words_only_for_rust() {
    assert_eq!(kind_name(SymbolKind::FUNCTION, true), "fn");
    assert_eq!(kind_name(SymbolKind::INTERFACE, true), "trait");
    assert_eq!(kind_name(SymbolKind::OBJECT, true), "impl");
    assert_eq!(kind_name(SymbolKind::FUNCTION, false), "function");
    assert_eq!(kind_name(SymbolKind::ENUM_MEMBER, false), "enum_member");
}

#[test]
fn outline_qualifies_children_by_direct_owner() {
    let symbols: Vec<DocumentSymbol> = serde_json::from_value(json!([
        {"name": "impl<R> Package<R>", "kind": 19,
         "range": {"start": {"line": 0, "character": 0}, "end": {"line": 5, "character": 1}},
         "selectionRange": {"start": {"line": 0, "character": 8}, "end": {"line": 0, "character": 15}},
         "children": [{"name": "read", "kind": 6, "detail": "fn(&self) -> u8",
            "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 9}},
            "selectionRange": {"start": {"line": 1, "character": 8}, "end": {"line": 1, "character": 12}}}]},
        {"name": "tests", "kind": 2,
         "range": {"start": {"line": 7, "character": 0}, "end": {"line": 9, "character": 1}},
         "selectionRange": {"start": {"line": 7, "character": 4}, "end": {"line": 7, "character": 9}},
         "children": [{"name": "t", "kind": 12, "detail": "",
            "range": {"start": {"line": 8, "character": 0}, "end": {"line": 8, "character": 9}},
            "selectionRange": {"start": {"line": 8, "character": 7}, "end": {"line": 8, "character": 8}}}]}
    ]))
    .unwrap();
    let style = Style {
        rust: true,
        separator: "::",
    };
    let lines = ["impl<R> Package<R> {", "🦀🦀 fn read(&self) -> u8"];
    let mut out = Vec::new();
    outline_ranges(&symbols, None, None, style, &lines, &mut out);
    let paths: Vec<_> = out.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        ["impl<R> Package<R>", "Package::read", "tests", "tests::t"]
    );
    let got: Vec<_> = out
        .iter()
        .map(|r| &r.symbol)
        .map(|s| {
            (
                s.line,
                s.col,
                s.kind.as_str(),
                s.name.as_str(),
                s.detail.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (1, 9, "impl", "impl<R> Package<R>", None),
            (2, 7, "fn", "Package::read", Some("fn(&self) -> u8")), // UTF-16 8 → char col 7
            (8, 5, "mod", "tests", None),
            (9, 8, "fn", "tests::t", None),
        ]
    );
}

// ---- grouping ---------------------------------------------------------------------------

fn located(items: &[(&str, u32)]) -> Vec<InFile<Loc>> {
    items
        .iter()
        .map(|&(file, line)| InFile {
            file: file.into(),
            item: Loc {
                line,
                col: 1,
                text: String::new(),
            },
        })
        .collect()
}

fn lines_by_file(page: &Page<FileLocs>) -> Vec<(&str, Vec<u32>)> {
    page.items
        .iter()
        .map(|f| (f.file.as_str(), f.locs.iter().map(|l| l.line).collect()))
        .collect()
}

#[test]
fn group_merges_consecutive_runs_only() {
    let groups = group(located(&[("a", 1), ("a", 2), ("b", 1), ("a", 3)]));
    let files: Vec<_> = groups
        .iter()
        .map(|(f, items)| (f.as_str(), items.len()))
        .collect();
    assert_eq!(files, [("a", 2), ("b", 1), ("a", 1)]);
}

#[test]
fn pages_count_items_and_a_split_file_starts_the_next_page_again() {
    let items = || located(&[("a", 1), ("a", 2), ("a", 3), ("b", 4), ("b", 5)]);
    let paged = |offset, limit| {
        grouped(
            Shown {
                items: items(),
                omitted: 0,
            },
            PageArgs {
                offset: Some(offset),
                limit: Some(limit),
            },
            50,
            file_locs,
        )
    };
    let first = paged(0, 2);
    assert_eq!((first.total, first.next), (5, Some(2)));
    assert_eq!(lines_by_file(&first), [("a", vec![1, 2])]);
    let second = paged(2, 2);
    assert_eq!(second.next, Some(4));
    assert_eq!(lines_by_file(&second), [("a", vec![3]), ("b", vec![4])]);
    let last = paged(4, 2);
    assert_eq!((last.total, last.next), (5, None));
    assert_eq!(lines_by_file(&last), [("b", vec![5])]);
}

#[test]
fn omitted_results_are_counted_once_in_errors() {
    let shown = Shown {
        items: located(&[("a", 1)]),
        omitted: 2,
    };
    let page = grouped(shown, PageArgs::default(), 50, file_locs);
    assert_eq!(page.total, 1);
    assert_eq!(
        page.errors,
        Some(vec!["2 results in withheld files omitted".to_owned()])
    );
}

// ---- options ------------------------------------------------------------------------------

#[test]
fn default_languages_by_extension() {
    let langs = Languages::from_options(&Options::new()).unwrap();
    let server = |f: &str| {
        let (l, id) = langs.for_file(Path::new(f)).unwrap();
        (l.name.clone(), l.command[0].clone(), id.to_owned())
    };
    assert_eq!(
        server("a/b.rs"),
        ("rust".into(), "rust-analyzer".into(), "rust".into())
    );
    assert_eq!(
        server("x.hpp"),
        ("cpp".into(), "clangd".into(), "cpp".into())
    );
    assert_eq!(server("x.h"), ("cpp".into(), "clangd".into(), "c".into()));
    assert_eq!(server("x.py").1, "pyright-langserver");
    assert_eq!(server("x.tsx").2, "typescriptreact");
    assert!(langs.for_file(Path::new("README.md")).is_err());
    assert_eq!(langs.named(None).unwrap().name, "rust");
}

#[test]
fn servers_override_and_add_languages() {
    let langs = Languages::from_options(&options(
        r#"
        servers = { python = ["pylsp"], vue = "vue-language-server" }
        extensions = { vue = "vue", ".pyw" = "python" }
        default = "python"
        ready_timeout = 5
        init.rust = { files = { excludeDirs = ["recomp"] } }
        "#,
    ))
    .unwrap();
    assert_eq!(
        langs.for_file(Path::new("a.py")).unwrap().0.command,
        ["pylsp"]
    );
    assert_eq!(langs.for_file(Path::new("a.pyw")).unwrap().0.name, "python");
    assert_eq!(langs.for_file(Path::new("a.vue")).unwrap().1, "vue");
    assert_eq!(langs.named(None).unwrap().name, "python");
    assert_eq!(langs.ready_timeout.as_secs(), 5);
    let rust = langs.named(Some("rust")).unwrap();
    assert_eq!(rust.settings["files"]["excludeDirs"], json!(["recomp"]));
    assert_eq!(rust.settings["files"]["watcher"], "server"); // merged, not replaced
    assert_eq!(rust.configuration(Some("rust-analyzer")), rust.settings);
    assert_eq!(rust.configuration(Some("files.watcher")), "server");
    assert_eq!(rust.configuration(Some("nope")), serde_json::Value::Null);
}

#[test]
fn bad_options_are_reported() {
    for (text, needle) in [
        ("servers = 1", "`servers`"),
        ("servers = { rust = [] }", "servers.rust"),
        ("extensions = { x = \"cobol\" }", "extensions.x"),
        ("init = { cobol = {} }", "init.cobol"),
        ("default = \"cobol\"", "default"),
        ("ready_timeout = 0", "ready_timeout"),
    ] {
        let err = Languages::from_options(&options(text)).unwrap_err();
        assert!(err.contains(needle), "{text}: {err}");
    }
}

#[test]
fn building_the_extension_starts_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = Root::new(tmp.path()).unwrap();
    let ext = extension(root, &options("servers = { rust = [\"/no/such/server\"] }")).unwrap();
    let names: Vec<_> = ext
        .tools()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    assert_eq!(names.len(), 7, "{names:?}");
    for t in ext.tools() {
        assert!(t.output_schema.is_some(), "{} has no outputSchema", t.name);
        assert_eq!(t.annotations.and_then(|a| a.read_only_hint), Some(true));
    }
}

#[tokio::test]
async fn errors_before_any_server_starts() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("a.txt"), "x").unwrap();
    std::fs::write(tmp.path().join("a.rs"), "fn main() {}\n").unwrap();
    std::fs::create_dir(tmp.path().join("p")).unwrap();
    std::fs::write(tmp.path().join("p/secret.rs"), "fn s() {}\n").unwrap();
    std::fs::write(tmp.path().join("p/a.txt"), "x").unwrap();
    std::fs::write(tmp.path().join("p/a.rs"), "fn main() {}\n").unwrap();
    let root = Root::new(tmp.path().join("p"))
        .unwrap()
        .with_deny(&["secret.rs"])
        .unwrap();
    let lsp = Lsp::new(root, &options("servers = { rust = [\"/no/such/server\"] }")).unwrap();
    let at = |file: &str| At {
        file: file.into(),
        line: 1,
        col: 1,
    };
    let err = lsp.hover_text(at("secret.rs")).await.unwrap_err();
    assert_eq!(err, "contents withheld by the deny list: secret.rs");
    let err = lsp.hover_text(at("../a.rs")).await.unwrap_err();
    assert_eq!(err, "outside the project: ../a.rs");
    assert!(
        lsp.hover_text(at("missing.rs"))
            .await
            .unwrap_err()
            .to_lowercase()
            .contains(if cfg!(windows) {
                "cannot find"
            } else {
                "no such file"
            })
    );
    assert!(
        lsp.hover_text(at("a.txt"))
            .await
            .unwrap_err()
            .contains("`.txt`")
    );
    let err = lsp.hover_text(at("a.rs")).await.unwrap_err();
    assert!(err.contains("/no/such/server"), "{err}");
    let err = lsp
        .workspace_symbols_page(WorkspaceSymbolsArgs {
            query: "x".into(),
            lang: Some("cobol".into()),
            page: PageArgs::default(),
        })
        .await
        .unwrap_err();
    assert!(err.contains("unknown language `cobol`"), "{err}");
}

// ---- real servers (skipped when not installed) ----------------------------------------------

fn installed(program: &str) -> bool {
    std::process::Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn write_tree(dir: &Path, files: &[(&str, &str)]) {
    for (rel, text) in files {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
}

fn at(file: &str, line: u32, col: u32) -> AtArgs {
    AtArgs {
        at: At {
            file: file.into(),
            line,
            col,
        },
        page: PageArgs::default(),
    }
}

fn refs_at(file: &str, line: u32, col: u32) -> ReferencesArgs {
    ReferencesArgs {
        at: at(file, line, col).at,
        include_decl: None,
        page: PageArgs::default(),
    }
}

const CARGO_TOML: &str =
    "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n";

const RUST_LIB: &str = "pub struct Package {
    pub n: u32,
}

impl Package {
    pub fn decode(&self) -> u32 {
        helper(self.n)
    }
}

/// Adds one.
pub fn helper(x: u32) -> u32 {
    x + 1
}

pub fn caller_a() -> u32 {
    helper(1) + helper(2)
}
";

#[tokio::test(flavor = "current_thread")]
async fn rust_analyzer_end_to_end() {
    if !installed("rust-analyzer") {
        eprintln!("skipped: rust-analyzer not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    write_tree(
        tmp.path(),
        &[("Cargo.toml", CARGO_TOML), ("src/lib.rs", RUST_LIB)],
    );
    let lsp = Lsp::new(Root::new(tmp.path()).unwrap(), &Options::new()).unwrap();
    let t0 = Instant::now();
    let outline = lsp
        .symbols_page(SymbolsArgs {
            file: "src/lib.rs".into(),
            page: PageArgs::default(),
        })
        .await
        .unwrap();
    eprintln!("first call {:?}", t0.elapsed());
    let names: Vec<_> = outline
        .items
        .iter()
        .map(|s| (s.line, s.col, s.kind.as_str(), s.name.as_str()))
        .collect();
    assert!(names.contains(&(1, 12, "struct", "Package")), "{names:?}");
    assert!(names.contains(&(2, 9, "field", "Package::n")), "{names:?}");
    assert!(
        names.contains(&(6, 12, "fn", "Package::decode")),
        "{names:?}"
    );
    assert!(names.contains(&(12, 8, "fn", "helper")), "{names:?}");

    let def = lsp.definition_page(at("src/lib.rs", 7, 9)).await.unwrap();
    assert_eq!(
        def.items,
        [FileLocs {
            file: "src/lib.rs".into(),
            locs: vec![Loc {
                line: 12,
                col: 8,
                text: "pub fn helper(x: u32) -> u32 {".into()
            }]
        }]
    );

    let refs = lsp
        .references_page(refs_at("src/lib.rs", 12, 8))
        .await
        .unwrap();
    assert_eq!((refs.total, refs.items.len()), (3, 1));
    assert_eq!(refs.items[0].file, "src/lib.rs");
    let lines: Vec<_> = refs.items[0].locs.iter().map(|l| (l.line, l.col)).collect();
    assert_eq!(lines, [(7, 9), (17, 5), (17, 17)]);

    let hover = lsp.hover_text(at("src/lib.rs", 12, 8).at).await.unwrap();
    assert!(
        hover.text.contains("pub fn helper(x: u32) -> u32"),
        "{}",
        hover.text
    );
    assert!(hover.text.contains("Adds one."), "{}", hover.text);

    let callers = lsp.callers_page(at("src/lib.rs", 12, 8)).await.unwrap();
    assert_eq!(callers.items[0].file, "src/lib.rs");
    let got: Vec<_> = callers.items[0]
        .callers
        .iter()
        .map(|c| (c.caller.as_str(), c.line, c.sites))
        .collect();
    assert_eq!(got, [("decode", 7, None), ("caller_a", 17, Some(2))]);

    let found = lsp
        .workspace_symbols_page(WorkspaceSymbolsArgs {
            query: "helper".into(),
            lang: None,
            page: PageArgs::default(),
        })
        .await
        .unwrap();
    assert!(
        found
            .items
            .iter()
            .any(|f| f.file == "src/lib.rs" && f.symbols.iter().any(|s| s.name == "helper")),
        "{:?}",
        found.items
    );

    // Edits on disk are picked up without restarting.
    std::fs::write(tmp.path().join("src/lib.rs"), format!("\n{RUST_LIB}")).unwrap();
    let def = lsp.definition_page(at("src/lib.rs", 8, 9)).await.unwrap();
    assert_eq!(def.items[0].locs[0].line, 13);
    assert!(
        lsp.hover_text(At {
            file: "src/lib.rs".into(),
            line: 99,
            col: 1
        })
        .await
        .unwrap_err()
        .contains("out of range")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn clangd_end_to_end() {
    if !installed("clangd") {
        eprintln!("skipped: clangd not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    write_tree(
        tmp.path(),
        &[
            (
                "src/util.h",
                "#pragma once\nnamespace geo {\nint twice(int x);\nstruct Box {\n  int w;\n  int area() const;\n};\n}\n",
            ),
            (
                "src/util.cpp",
                "#include \"util.h\"\nnamespace geo {\nint twice(int x) { return 2 * x; }\nint Box::area() const { return twice(w) * twice(w); }\n}\n",
            ),
            (
                "src/main.cpp",
                "#include \"util.h\"\nint main() {\n  geo::Box b{3};\n  return geo::twice(b.area());\n}\n",
            ),
        ],
    );
    let lsp = Lsp::new(Root::new(tmp.path()).unwrap(), &Options::new()).unwrap();
    let outline = lsp
        .symbols_page(SymbolsArgs {
            file: "src/util.h".into(),
            page: PageArgs::default(),
        })
        .await
        .unwrap();
    let names: Vec<_> = outline
        .items
        .iter()
        .map(|s| (s.line, s.kind.as_str(), s.name.as_str()))
        .collect();
    assert!(names.contains(&(3, "function", "geo::twice")), "{names:?}");
    assert!(names.contains(&(6, "method", "Box::area")), "{names:?}");

    let def = lsp
        .definition_page(at("src/main.cpp", 4, 15))
        .await
        .unwrap();
    assert!(
        def.items.iter().all(|f| f.file.starts_with("src/util.")),
        "{:?}",
        def.items
    );

    let hover = lsp.hover_text(at("src/main.cpp", 4, 15).at).await.unwrap();
    assert!(hover.text.contains("twice"), "{}", hover.text);

    // Cross-file results need clangd's index of the other files (no compile_commands.json here):
    // within one translation unit they always work.
    let refs = lsp
        .references_page(refs_at("src/util.cpp", 3, 5))
        .await
        .unwrap();
    assert!(
        refs.items
            .iter()
            .any(|f| f.file == "src/util.cpp" && f.locs.iter().any(|l| l.line == 4)),
        "{:?}",
        refs.items
    );

    let callers = lsp.callers_page(at("src/util.cpp", 3, 5)).await.unwrap();
    assert!(
        callers
            .items
            .iter()
            .any(|f| f.callers.iter().any(|c| c.caller == "area")),
        "{:?}",
        callers.items
    );
}

// ---- read policy, stalls, stale documents (regressions) -------------------------------------

/// `p/` is the root: `.env.h` is denied, `alias.h` links to it, `external.h` leaves the root.
#[cfg(unix)]
fn privacy_fixture() -> (tempfile::TempDir, Root) {
    let tmp = tempfile::tempdir().unwrap();
    write_tree(
        tmp.path(),
        &[
            ("outer.h", "/// OUTSIDE_DOC\nconstexpr int OUTER = 514;\n"),
            ("p/.env.h", "/// PRIVATE_DOC\nconstexpr int TOKEN = 1729;\n"),
            ("p/safe.h", "constexpr int SAFE = 1;\n"),
            (
                "p/main.cpp",
                "#include \"alias.h\"\n#include \"external.h\"\n#include \"safe.h\"\nint x = TOKEN;\nint y = OUTER;\nint z = SAFE;\n",
            ),
        ],
    );
    let p = tmp.path().join("p");
    std::os::unix::fs::symlink(".env.h", p.join("alias.h")).unwrap();
    std::os::unix::fs::symlink("../outer.h", p.join("external.h")).unwrap();
    let root = Root::new(&p).unwrap();
    (tmp, root)
}

#[cfg(unix)]
#[test]
fn lines_never_read_withheld_files() {
    let (tmp, root) = privacy_fixture();
    let mut lines = Lines::new(&root);
    let p = root.path().to_owned();
    for denied in [".env.h", "alias.h", "external.h"] {
        assert!(!lines.shown(&p.join(denied)), "{denied}");
        assert_eq!(lines.get(&p.join(denied), 1), None, "{denied}");
    }
    assert_eq!(
        lines.get(&p.join("safe.h"), 0),
        Some("constexpr int SAFE = 1;")
    );
    // Outside the root (std, dependencies) a real, non-denied file may be shown.
    let outer = ot_core::sys::canonicalize(tmp.path())
        .unwrap()
        .join("outer.h");
    assert_eq!(lines.get(&outer, 1), Some("constexpr int OUTER = 514;"));
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn clangd_withholds_denied_and_escaping_files() {
    if !installed("clangd") {
        eprintln!("skipped: clangd not installed");
        return;
    }
    let (_tmp, root) = privacy_fixture();
    let lsp = Lsp::new(root, &Options::new()).unwrap();
    for line in [4, 5] {
        let def = lsp.definition_page(at("main.cpp", line, 9)).await.unwrap();
        assert!(def.items.is_empty(), "line {line}: {:?}", def.items);
        assert_eq!(
            def.errors,
            Some(vec!["1 results in withheld files omitted".to_owned()])
        );
        let err = lsp
            .hover_text(at("main.cpp", line, 9).at)
            .await
            .unwrap_err();
        assert_eq!(err, "contents withheld by the deny list");
    }
    let def = lsp.definition_page(at("main.cpp", 6, 9)).await.unwrap();
    assert_eq!(def.items[0].file, "safe.h");
    let hover = lsp.hover_text(at("main.cpp", 6, 9).at).await.unwrap();
    assert!(hover.text.contains("SAFE"), "{}", hover.text);

    let found = lsp
        .workspace_symbols_page(WorkspaceSymbolsArgs {
            query: "TOKEN".into(),
            lang: Some("cpp".into()),
            page: PageArgs::default(),
        })
        .await
        .unwrap();
    assert!(found.items.is_empty(), "{:?}", found.items);
    let err = lsp
        .symbols_page(SymbolsArgs {
            file: "alias.h".into(),
            page: PageArgs::default(),
        })
        .await
        .unwrap_err();
    assert!(err.contains("withheld"), "{err}");
}

#[tokio::test(flavor = "current_thread")]
async fn std_symbols_stay_visible() {
    if !installed("rust-analyzer") {
        eprintln!("skipped: rust-analyzer not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let lib = "pub fn make() -> Vec<u32> {\n    Vec::new()\n}\n";
    write_tree(
        tmp.path(),
        &[("Cargo.toml", CARGO_TOML), ("src/lib.rs", lib)],
    );
    let lsp = Lsp::new(Root::new(tmp.path()).unwrap(), &Options::new()).unwrap();
    let hover = lsp.hover_text(at("src/lib.rs", 1, 18).at).await.unwrap();
    assert!(hover.text.contains("pub struct Vec"), "{}", hover.text);
    let def = lsp.definition_page(at("src/lib.rs", 2, 10)).await.unwrap();
    assert_eq!(def.errors, None);
    let file = &def.items[0].file;
    assert!(
        Path::new(file).is_absolute() && Path::new(file).extension().is_some_and(|e| e == "rs"),
        "{file}"
    );
    assert!(
        def.items[0].locs[0].text.contains("fn new"),
        "{:?}",
        def.items
    );
}

/// Answers `initialize`, then never reads stdin again.
/// Answers `initialize`, then never reads again. Binary stdio: on Windows text mode would turn
/// `\r\n` into `\r\r\n` and break the framing.
const STALLED_SERVER: &str = r"
import json, sys, threading
inp, out = sys.stdin.buffer, sys.stdout.buffer
n = int(inp.readline().split(b':')[1]); inp.readline()
q = json.loads(inp.read(n))
b = json.dumps({'jsonrpc': '2.0', 'id': q['id'], 'result': {'capabilities': {}}}).encode()
out.write(b'Content-Length: %d\r\n\r\n' % len(b) + b); out.flush()
threading.Event().wait()
";

#[test]
fn a_server_that_stops_reading_is_killed_without_blocking_the_runtime() {
    if !installed("python3") {
        eprintln!("skipped: python3 not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("big.cpp"), "int x;\n".repeat(100_000)).unwrap();
    let root = Root::new(tmp.path()).unwrap();
    let mut opts = options("request_timeout = 1");
    let argv = toml::Value::from(vec!["python3", "-c", STALLED_SERVER]);
    opts.insert(
        "servers".into(),
        toml::Value::Table(toml::Table::from_iter([("cpp".to_owned(), argv)])),
    );
    let lsp = Lsp::new(root, &opts).unwrap();
    // Run on its own single-thread runtime: a blocking write would freeze the ticker and the
    // timeouts, and the watchdog below would fire.
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(async {
            let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = std::sync::Arc::clone(&ticks);
            let ticker = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            });
            let t0 = Instant::now();
            let symbols = SymbolsArgs {
                file: "big.cpp".into(),
                page: PageArgs::default(),
            };
            let err = lsp.symbols_page(symbols).await.unwrap_err();
            let elapsed = t0.elapsed();
            ticker.abort();
            (
                err,
                elapsed,
                ticks.load(std::sync::atomic::Ordering::Relaxed),
            )
        });
        let _ = done.send(result);
    });
    let (err, elapsed, ticks) = wait
        .recv_timeout(Duration::from_secs(20))
        .expect("the stalled server blocked the runtime");
    assert!(err.contains("stopped reading its input"), "{err}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    assert!(ticks >= 10, "runtime starved: {ticks} ticks in {elapsed:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn open_documents_follow_the_disk() {
    if !installed("clangd") {
        eprintln!("skipped: clangd not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    write_tree(
        tmp.path(),
        &[("stale.cpp", "int old_name() { return 1; }\n")],
    );
    let lsp = Lsp::new(Root::new(tmp.path()).unwrap(), &Options::new()).unwrap();
    let query = |q: &str| WorkspaceSymbolsArgs {
        query: q.into(),
        lang: Some("cpp".into()),
        page: PageArgs::default(),
    };
    let outline = lsp
        .symbols_page(SymbolsArgs {
            file: "stale.cpp".into(),
            page: PageArgs::default(),
        })
        .await
        .unwrap();
    assert_eq!(outline.items[0].name, "old_name");
    std::fs::write(
        tmp.path().join("stale.cpp"),
        "int renamed_fn() { return 22; }\n",
    )
    .unwrap();
    let found = lsp
        .workspace_symbols_page(query("renamed_fn"))
        .await
        .unwrap();
    assert_eq!(found.total, 1, "{:?}", found.items);
    assert_eq!(
        lsp.workspace_symbols_page(query("old_name"))
            .await
            .unwrap()
            .total,
        0
    );
    std::fs::remove_file(tmp.path().join("stale.cpp")).unwrap();
    let gone = lsp
        .workspace_symbols_page(query("renamed_fn"))
        .await
        .unwrap();
    assert_eq!(gone.total, 0, "{:?}", gone.items);
}

#[tokio::test(flavor = "current_thread")]
async fn hover_is_refused_when_the_declaration_is_withheld() {
    if !installed("clangd") {
        eprintln!("skipped: clangd not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    write_tree(
        tmp.path(),
        &[
            ("secret.hpp", "/// SECRET_DOC\nvoid api();\n"),
            (
                "main.cpp",
                "#include \"secret.hpp\"\nvoid api() {}\nvoid use() { api(); }\n",
            ),
        ],
    );
    let root = Root::new(tmp.path())
        .unwrap()
        .with_deny(&["secret.hpp"])
        .unwrap();
    let lsp = Lsp::new(root, &Options::new()).unwrap();
    // The definition is in main.cpp (allowed); the doc comment lives on the denied declaration.
    let err = lsp.hover_text(at("main.cpp", 3, 14).at).await.unwrap_err();
    assert_eq!(err, "contents withheld by the deny list");
    let hover = lsp.hover_text(at("main.cpp", 3, 6).at).await.unwrap();
    assert!(hover.text.contains("use"), "{}", hover.text);
}

// ---- source ---------------------------------------------------------------------------------

fn source_args(file: &str, names: &[&str]) -> SourceArgs {
    SourceArgs {
        file: file.into(),
        names: Some(names.iter().map(|&n| n.to_owned()).collect()),
        ..SourceArgs::default()
    }
}

fn sources(page: &Page<Source>) -> Vec<(&str, u32, u32, &str)> {
    page.items
        .iter()
        .map(|s| (s.name.as_str(), s.line, s.end, s.src.as_str()))
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn rust_analyzer_source() {
    if !installed("rust-analyzer") {
        eprintln!("skipped: rust-analyzer not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    write_tree(
        tmp.path(),
        &[("Cargo.toml", CARGO_TOML), ("src/lib.rs", RUST_LIB)],
    );
    let lsp = Lsp::new(Root::new(tmp.path()).unwrap(), &Options::new()).unwrap();
    let page = lsp
        .source_page(source_args(
            "src/lib.rs",
            &["helper", "Package::decode", "nope"],
        ))
        .await
        .unwrap();
    assert_eq!(
        sources(&page),
        [
            (
                "Package::decode",
                6,
                8,
                "    pub fn decode(&self) -> u32 {\n        helper(self.n)\n    }"
            ),
            (
                "helper",
                11,
                14,
                "/// Adds one.\npub fn helper(x: u32) -> u32 {\n    x + 1\n}"
            ),
        ]
    );
    assert_eq!(
        page.errors.as_deref(),
        Some(&["nope: no such symbol in src/lib.rs".to_owned()][..])
    );
    // By position: inside a body, the enclosing function; windowed.
    let page = lsp
        .source_page(SourceArgs {
            file: "src/lib.rs".into(),
            line: Some(7),
            from_line: Some(2),
            lines: Some(1),
            ..SourceArgs::default()
        })
        .await
        .unwrap();
    assert_eq!(
        sources(&page),
        [("Package::decode", 6, 8, "        helper(self.n)")]
    );
    assert_eq!(page.items[0].next_line, Some(3));
}

const PY_MOD: &str = "import functools


class Invoice:
    \"\"\"An invoice.\"\"\"

    rate = 2

    @functools.cache
    def total(self, x):
        y = x * self.rate
        return y


def total():
    return 0
";

#[tokio::test(flavor = "current_thread")]
async fn pyright_source() {
    if !installed("pyright-langserver") && !installed("pyright") {
        eprintln!("skipped: pyright not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    write_tree(tmp.path(), &[("pkg/billing.py", PY_MOD)]);
    let lsp = Lsp::new(Root::new(tmp.path()).unwrap(), &Options::new()).unwrap();
    let page = lsp
        .source_page(source_args("pkg/billing.py", &["total"]))
        .await
        .unwrap();
    let got = sources(&page);
    assert_eq!(got.len(), 2, "both `total`s: {got:?}");
    assert_eq!(got[0].0, "Invoice.total");
    assert!(
        got[0]
            .3
            .starts_with("    @functools.cache\n    def total(self, x):")
            || got[0].3.starts_with("    def total(self, x):"),
        "{got:?}"
    );
    assert!(got[0].3.ends_with("        return y"), "{got:?}");
    assert_eq!(got[1], ("total", 15, 16, "def total():\n    return 0"));
    // On a local inside the method: the method, not the variable.
    let page = lsp
        .source_page(SourceArgs {
            file: "pkg/billing.py".into(),
            line: Some(12),
            ..SourceArgs::default()
        })
        .await
        .unwrap();
    assert_eq!(page.items[0].name, "Invoice.total");
    // On the variable's name: the variable.
    let page = lsp
        .source_page(SourceArgs {
            file: "pkg/billing.py".into(),
            line: Some(11),
            col: Some(9),
            ..SourceArgs::default()
        })
        .await
        .unwrap();
    assert_eq!(page.items[0].name, "total.y", "{:?}", page.items);
    let page = lsp
        .source_page(source_args("pkg/billing.py", &["Invoice"]))
        .await
        .unwrap();
    assert_eq!((page.items[0].line, page.items[0].end), (4, 12));
    let err = lsp
        .source_page(SourceArgs {
            file: "pkg/billing.py".into(),
            ..SourceArgs::default()
        })
        .await
        .unwrap_err();
    assert!(err.contains("`names` or `line`"), "{err}");
}
