use super::*;
use ot_search::OneOrMany;
use serde_json::json;

fn fixture() -> (tempfile::TempDir, Ast) {
    let tmp = tempfile::tempdir().unwrap();
    let files = [
        (".gitignore", "target/\n"),
        (
            "src/lib.rs",
            "#[recomp(0x10, name = \"a\")]\n\
             pub fn parse(b: &[u8]) -> Result<u32, Error> {\n    \
                 if b.len() >= 4 { Ok(1) } else { Err(Error) }\n\
             }\n\
             fn helper(x: u32, y: u32) -> u32 { x + y }\n",
        ),
        (
            "src/io.rs",
            "impl Reader {\n    \
                 #[recomp(0x20)]\n    \
                 pub fn read(\n        &self,\n        at: usize,\n    ) -> Result<Vec<u8>, Error> {\n        \
                     todo!()\n    }\n\
             }\n",
        ),
        (
            "tools/gen.py",
            "def load(path):\n    return open(path).read()\n\n\
             def size(a, b):\n    return a >= b\n",
        ),
        (
            "native/shape.h",
            "class Circle : public Shape {\npublic:\n    float Area() const;\n};\n\
             struct Point { int x; };\n",
        ),
        (
            "native/shape.cpp",
            "#include \"shape.h\"\nvoid Scan(Map* map) {\n    \
                 auto* a = map->Find(1, 2);\n    map->Insert(a);\n    map->Find(3);\n}\n",
        ),
        (
            "native/legacy.c",
            "struct Node { int v; };\nint get(struct Node* n) { return n->v; }\n",
        ),
        ("README.md", "# fn readme() -> Result<A, B>\n"),
        ("target/out.rs", "fn ignored() -> Result<A, B> { x }\n"),
        (".env", "fn secret() -> Result<A, B> { x }\n"),
        ("conf/.env.rs", "fn secret() -> Result<A, B> { x }\n"),
    ];
    for (rel, text) in files {
        let p = tmp.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    let root = Root::new(tmp.path()).unwrap();
    let ast = Ast::new(root);
    (tmp, ast)
}

fn args(pattern: &str, f: impl FnOnce(&mut GrepArgs)) -> GrepArgs {
    let mut a = GrepArgs {
        query: Query {
            pattern: Some(pattern.into()),
            ..Query::default()
        },
        ..GrepArgs::default()
    };
    f(&mut a);
    a
}

fn grep(pattern: &str, f: impl FnOnce(&mut GrepArgs)) -> Page<FileMatches> {
    let (_t, ast) = fixture();
    ast.grep_matches(&args(pattern, f)).unwrap()
}

fn grep_err(pattern: &str, f: impl FnOnce(&mut GrepArgs)) -> String {
    let (_t, ast) = fixture();
    ast.grep_matches(&args(pattern, f)).unwrap_err()
}

fn at(page: &Page<FileMatches>) -> Vec<String> {
    page.items
        .iter()
        .flat_map(|g| {
            g.matches
                .iter()
                .map(|m| format!("{}:{}:{}", g.file, m.line, m.col))
        })
        .collect()
}

/// Matches of a page, flattened in order.
fn flat(page: &Page<FileMatches>) -> Vec<&Match> {
    page.items.iter().flat_map(|g| &g.matches).collect()
}

fn obj(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    value.as_object().unwrap().clone()
}

#[test]
fn captures_single_and_multi_vars_across_lines() {
    let p = grep("pub fn $F($$$ARGS) -> Result<$T, $E> { $$$ }", |a| {
        a.query.lang = Some("rust".into());
    });
    assert_eq!(at(&p), ["src/io.rs:3:5", "src/lib.rs:2:1"]);
    let read = flat(&p)[0];
    assert_eq!((read.end_line, read.end_col), (Some(8), 6));
    assert_eq!(
        read.text,
        "pub fn read( &self, at: usize, ) -> Result<Vec<u8>, Error> { todo!() }"
    );
    let vars: Vec<_> = read.vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
    assert_eq!(
        vars,
        ["ARGS=&self, at: usize,", "E=Error", "F=read", "T=Vec<u8>"]
    );
    assert_eq!(flat(&p)[1].end_line, Some(4));
}

#[test]
fn attribute_pattern_and_uncaptured_vars() {
    let p = grep("#[recomp($$$)]", |_| {});
    assert_eq!(at(&p), ["src/io.rs:2:5", "src/lib.rs:1:1"]);
    assert_eq!(flat(&p)[1].text, "#[recomp(0x10, name = \"a\")]");
    assert!(
        flat(&p)
            .iter()
            .all(|m| m.vars.is_empty() && m.end_line.is_none())
    );
}

#[test]
fn language_comes_from_extension_and_bad_languages_are_reported() {
    // `$A >= $B` parses in Rust and Python (and markdown, without matches).
    let p = grep("$A >= $B", |_| {});
    assert_eq!(at(&p), ["src/lib.rs:3:8", "tools/gen.py:5:12"]);
    assert_eq!(flat(&p)[1].vars["A"], "a");
    // A Rust-only pattern: Python files are skipped and the skip is reported.
    let p = grep("fn $F($$$) -> u32 { $$$ }", |_| {});
    assert_eq!(at(&p), ["src/lib.rs:5:1"]);
    // Python cannot parse it (skipped); C parses it with an error node (warned).
    let errors = p.errors.unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e.starts_with("query skipped for Python: ")),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|e| e.contains("not parse cleanly as C ")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("`fn $F($$$) -> u32 { $$$ }`")),
        "{errors:?}"
    );
}

#[test]
fn lang_restricts_files() {
    let p = grep("def $F($$$): $$$", |a| a.query.lang = Some("py".into()));
    assert_eq!(at(&p), ["tools/gen.py:1:1", "tools/gen.py:4:1"]);
    assert_eq!(flat(&p)[0].vars["F"], "load");
    let p = grep("$A >= $B", |a| a.query.lang = Some("python".into()));
    assert_eq!(at(&p), ["tools/gen.py:5:12"]);
}

#[test]
fn rule_kind_inside_and_constraints() {
    // Every function inside an impl block.
    let p = grep("", |a| {
        a.query.pattern = None;
        a.query.lang = Some("rust".into());
        a.query.rule = Some(obj(json!({
            "kind": "function_item",
            "inside": {"kind": "impl_item", "stopBy": "end"}
        })));
    });
    assert_eq!(at(&p), ["src/io.rs:3:5"]);
    // Pattern ANDed with constraints on a capture.
    let p = grep("fn $F($$$) -> $R { $$$ }", |a| {
        a.query.constraints = Some(obj(json!({"F": {"regex": "^h"}})));
    });
    assert_eq!(at(&p), ["src/lib.rs:5:1"]);
}

#[test]
fn selector_and_strictness() {
    // `a >= b` as a binary_expression picked out of a context.
    let p = grep("x = $A >= $B", |a| {
        a.query.lang = Some("python".into());
        a.query.selector = Some("comparison_operator".into());
    });
    assert_eq!(at(&p), ["tools/gen.py:5:12"]);
    let p = grep("fn helper(x: u32, y: u32) -> u32 { y + x }", |a| {
        a.query.strictness = Some(Strictness::Signature);
    });
    assert_eq!(at(&p), ["src/lib.rs:5:1"]);
}

#[test]
fn query_errors() {
    assert!(grep_err("", |a| a.query.pattern = None).contains("give `pattern` or `rule`"));
    assert!(grep_err("$A", |a| a.query.lang = Some("cobol".into())).contains("unknown lang"));
    let e = grep_err("$A", |a| a.query.rule = Some(obj(json!({"pattern": "$B"}))));
    assert!(e.contains("both"), "{e}");
    let e = grep_err("$A", |a| {
        a.query.lang = Some("rust".into());
        a.query.rule = Some(obj(json!({"kind": "no_such_kind"})));
    });
    assert!(e.contains("no_such_kind"), "{e}");
}

#[test]
fn honors_gitignore_and_deny_list() {
    let p = grep("fn $F() -> Result<A, B> { $$$ }", |_| {});
    assert_eq!(p.total, 0, "{:?}", at(&p));
    let p = grep("fn $F() -> Result<A, B> { $$$ }", |a| {
        a.scope.no_ignore = Some(true);
        a.scope.hidden = Some(true);
    });
    assert_eq!(at(&p), ["target/out.rs:1:1"]);
    let e = grep_err("$A", |a| {
        a.query.lang = Some("rust".into());
        a.scope.path = Some(".env".into());
    });
    assert!(e.contains("deny list"), "{e}");
}

#[test]
fn single_file_path_uses_lang_whatever_the_extension() {
    let p = grep("fn $F() -> Result<$A, $B>", |a| {
        a.query.lang = Some("rust".into());
        a.query.selector = Some("function_signature_item".into());
        a.scope.path = Some("README.md".into());
    });
    // Markdown text parsed as Rust is not a function signature: no match, no error.
    assert_eq!(p.errors, None);
    let e = grep_err("$A", |a| {
        let (_t, _) = fixture();
        a.scope.path = Some(".gitignore".into());
    });
    assert!(e.contains("unknown language"), "{e}");
}

#[test]
fn scope_glob_and_paging() {
    let p = grep("$A", |a| {
        a.query.lang = Some("rust".into());
        a.query.selector = None;
        a.query.pattern = Some("pub fn $F($$$) -> $R { $$$ }".into());
        a.scope.glob = Some(OneOrMany::One("lib.rs".into()));
    });
    assert_eq!(at(&p), ["src/lib.rs:2:1"]);
    let all = grep("$X", |a| a.query.lang = Some("rust".into()));
    let page = grep("$X", |a| {
        a.query.lang = Some("rust".into());
        a.page = PageArgs {
            offset: Some(3),
            limit: Some(2),
        };
    });
    assert_eq!(page.total, all.total);
    assert_eq!(at(&page), at(&all)[3..5]);
    assert_eq!(page.next, Some(5));
    // Pages split inside a file: each page that touches a file opens its own group.
    let first = all.items[0].matches.len();
    let split = grep("$X", |a| {
        a.query.lang = Some("rust".into());
        a.page = PageArgs {
            offset: Some(first - 1),
            limit: Some(2),
        };
    });
    assert_eq!(split.items.len(), 2);
    assert_eq!(split.items[0].file, all.items[0].file);
    assert_eq!(split.items[0].matches.len(), 1);
}

#[test]
fn count_per_file() {
    let (_t, ast) = fixture();
    let p = ast
        .grep_matches(&args("$A >= $B", |a| a.count = Some(true)))
        .unwrap();
    let counts: Vec<_> = p
        .items
        .iter()
        .map(|c| (c.file.as_str(), c.count, c.matches.len()))
        .collect();
    assert_eq!(counts, [("src/lib.rs", 1, 0), ("tools/gen.py", 1, 0)]);
    assert_eq!(p.total, 2, "count mode pages by file");
    let full = ast.grep_matches(&args("$A >= $B", |_| {})).unwrap();
    let counts: Vec<_> = full
        .items
        .iter()
        .map(|c| (c.file.as_str(), c.count, c.matches.len()))
        .collect();
    assert_eq!(counts, [("src/lib.rs", 1, 1), ("tools/gen.py", 1, 1)]);
}

#[test]
fn snippet_collapses_and_cuts() {
    assert_eq!(snippet("  a\n\t  b  "), "a b");
    let long = "x ".repeat(150);
    let cut = snippet(&long);
    assert!(cut.ends_with('…') && !cut.ends_with(" …"));
    assert_eq!(cut.chars().count(), ot_search::TEXT_MAX);
}

#[test]
fn tools_are_published_read_only_with_output_schema() {
    let (_t, ast) = fixture();
    let router = Ast::tool_router();
    let tools = router.list_all();
    let names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    assert_eq!(names, ["grep"]);
    for t in &tools {
        assert!(t.output_schema.is_some(), "{}", t.name);
        assert_eq!(t.annotations.as_ref().unwrap().read_only_hint, Some(true));
    }
    drop(ast);
}

#[test]
fn cpp_headers_parse_as_cpp_unless_lang_is_c() {
    // As in `sg`, this pattern only parses as a class with its `;` and a selector.
    let p = grep("class $C : public $B { $$$ }", |a| {
        a.query.lang = Some("cpp".into());
    });
    assert_eq!(p.total, 0);
    assert!(p.errors.unwrap()[0].contains("does not parse cleanly as Cpp"));
    let p = grep("class $C : public $B { $$$ };", |a| {
        a.query.selector = Some("class_specifier".into());
    });
    assert_eq!(at(&p), ["native/shape.h:1:1"]);
    assert_eq!(flat(&p)[0].vars["C"], "Circle");
    assert_eq!(flat(&p)[0].vars["B"], "Shape");
    let p = grep("$OBJ->Find($$$ARGS)", |a| a.query.lang = Some("cpp".into()));
    assert_eq!(at(&p), ["native/shape.cpp:3:15", "native/shape.cpp:5:5"]);
    assert_eq!(flat(&p)[0].vars["ARGS"], "1, 2");
    assert_eq!(p.items.len(), 1, "one group per file");
    // As C, `.h` files belong to C and `.cpp` files do not.
    let p = grep("struct $S { $$$ };", |a| {
        a.query.lang = Some("c".into());
        a.query.selector = Some("struct_specifier".into());
    });
    assert_eq!(at(&p), ["native/legacy.c:1:1", "native/shape.h:5:1"]);
}

#[test]
fn grouped_json_writes_each_path_once() {
    let p = grep("$OBJ->Find($$$)", |a| a.query.lang = Some("cpp".into()));
    let json = serde_json::to_string(&p).unwrap();
    assert_eq!(json.matches("native/shape.cpp").count(), 1, "{json}");
    assert_eq!(
        json,
        r#"{"total":2,"items":[{"file":"native/shape.cpp","count":2,"matches":[{"line":3,"col":15,"end_col":30,"text":"map->Find(1, 2)","vars":{"OBJ":"map"}},{"line":5,"col":5,"end_col":17,"text":"map->Find(3)","vars":{"OBJ":"map"}}]}]}"#
    );
}

#[test]
fn every_offset_pages_through_all_matches() {
    let (_t, ast) = fixture();
    let all = at(&ast
        .grep_matches(&args("$X", |a| a.page.limit = Some(0)))
        .unwrap());
    for limit in [1, 3, 7] {
        let mut offset = 0;
        let mut seen = Vec::new();
        loop {
            let page = ast
                .grep_matches(&args("$X", |a| {
                    a.page = PageArgs {
                        offset: Some(offset),
                        limit: Some(limit),
                    };
                }))
                .unwrap();
            assert_eq!(page.total, all.len());
            seen.extend(at(&page));
            match page.next {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(seen, all, "limit {limit}");
    }
}

#[test]
fn columns_count_characters_not_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("u.py"), "s = 'ação'; f(s)\n").unwrap();
    let ast = Ast::new(Root::new(tmp.path()).unwrap());
    let p = ast.grep_matches(&args("f($A)", |_| {})).unwrap();
    let m = flat(&p)[0];
    assert_eq!((m.line, m.col, m.end_col), (1, 13, 17));
}

#[cfg(unix)]
#[test]
fn symlink_to_a_denied_file_is_never_read() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(dir.join(".env"), "fn token() {}\n").unwrap();
    std::fs::write(dir.join(".env.h"), "int token();\n").unwrap();
    std::fs::write(dir.join("a.rs"), "fn token() {}\n").unwrap();
    std::os::unix::fs::symlink(dir.join(".env"), dir.join("alias.rs")).unwrap();
    std::os::unix::fs::symlink(dir.join(".env.h"), dir.join("alias.h")).unwrap();
    let ast = Ast::new(Root::new(dir).unwrap());
    let page = ast
        .grep_matches(&args("token", |a| {
            a.scope.hidden = Some(true);
            a.scope.no_ignore = Some(true);
            a.scope.follow = Some(true);
        }))
        .unwrap();
    assert_eq!(at(&page), ["a.rs:1:4"], "{:?}", page.errors);
    let err = ast
        .grep_matches(&args("token", |a| a.scope.path = Some("alias.rs".into())))
        .unwrap_err();
    assert!(err.contains("deny list"), "{err}");
}

#[test]
fn dense_file_pages_by_bytes_and_offset_without_losing_matches() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("big.js"), "f(1);\n".repeat(3000)).unwrap();
    std::fs::write(tmp.path().join("small.js"), "f(2);\n").unwrap();
    let ast = Ast::new(Root::new(tmp.path()).unwrap());
    let mut offset = 0;
    let mut lines = Vec::new();
    let mut pages = 0;
    loop {
        let page = ast
            .grep_matches(&args("f($A)", |a| {
                a.page = PageArgs {
                    offset: Some(offset),
                    limit: Some(0),
                };
            }))
            .unwrap();
        assert_eq!(page.total, 3001);
        lines.extend(at(&page));
        pages += 1;
        match page.next {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert!(pages > 1, "the byte cap splits the file");
    let want: Vec<_> = (1..=3000)
        .map(|l| format!("big.js:{l}:1"))
        .chain(["small.js:1:1".to_owned()])
        .collect();
    assert_eq!(lines, want);
    // An offset deep inside the file builds only the page.
    let page = ast
        .grep_matches(&args("f($A)", |a| {
            a.page = PageArgs {
                offset: Some(2998),
                limit: Some(3),
            };
        }))
        .unwrap();
    assert_eq!(
        at(&page),
        ["big.js:2999:1", "big.js:3000:1", "small.js:1:1"]
    );
    assert_eq!(flat(&page)[2].vars["A"], "2");
}
