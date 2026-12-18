use super::*;

/// One matching line with its file, as the tests below were written (grep groups by file).
#[derive(Debug, PartialEq, Eq)]
struct Flat {
    file: String,
    line: u64,
    text: String,
    before: Option<Vec<String>>,
    after: Option<Vec<String>>,
}

fn flat(page: Page<FileHits>) -> Page<Flat> {
    let items = page
        .items
        .into_iter()
        .flat_map(|g| {
            let file = g.file;
            g.lines.into_iter().map(move |l| Flat {
                file: file.clone(),
                line: l.line,
                text: l.text,
                before: l.before,
                after: l.after,
            })
        })
        .collect();
    Page {
        total: page.total,
        items,
        next: page.next,
        errors: page.errors,
    }
}

fn search_in(root: &Root) -> Search {
    Search::new(root.clone())
}

fn fixture() -> (tempfile::TempDir, Root) {
    let tmp = tempfile::tempdir().unwrap();
    let files = [
        (".gitignore", "target/\n*.log\n"),
        (
            "src/main.rs",
            "fn main() {\n    let todo = 1; // TODO first\n}\n",
        ),
        ("src/lib.rs", "// TODO lib\npub fn x() {}\n// todo lower\n"),
        ("src/deep/mod.rs", "pub mod a; // TODO deep\n"),
        ("README.md", "# TODO readme\n"),
        ("run.log", "TODO log\n"),
        ("target/out.rs", "// TODO ignored\n"),
        (".hidden/h.rs", "// TODO hidden\n"),
    ];
    for (rel, text) in files {
        let p = tmp.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    // `.gitignore` only applies inside a git repository, as in ripgrep.
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    let root = Root::new(tmp.path()).unwrap();
    (tmp, root)
}

fn scope(f: impl FnOnce(&mut Scope)) -> Scope {
    let mut s = Scope::default();
    f(&mut s);
    s
}

fn many(items: &[&str]) -> OneOrMany {
    OneOrMany::Many(items.iter().map(|s| (*s).to_owned()).collect())
}

fn one(s: &str) -> OneOrMany {
    OneOrMany::One(s.to_owned())
}

fn found(s: Scope) -> Vec<String> {
    let (_t, root) = fixture();
    search_in(&root)
        .find_paths(&FindArgs {
            scope: s,
            ..FindArgs::default()
        })
        .unwrap()
        .items
}

fn grep_with(pattern: &str, f: impl FnOnce(&mut GrepArgs)) -> Page<Flat> {
    let (_t, root) = fixture();
    let mut args = GrepArgs {
        pattern: Pattern {
            pattern: pattern.into(),
            ..Pattern::default()
        },
        ..GrepArgs::default()
    };
    f(&mut args);
    flat(search_in(&root).grep_lines(&args).unwrap())
}

#[test]
fn default_walk_honors_gitignore_and_skips_hidden() {
    assert_eq!(
        found(Scope::default()),
        ["README.md", "src/deep/mod.rs", "src/lib.rs", "src/main.rs"]
    );
}

#[test]
fn no_ignore_and_hidden_bypass_but_never_enter_git() {
    let all = found(scope(|s| {
        s.no_ignore = Some(true);
        s.hidden = Some(true);
    }));
    for expected in [".gitignore", ".hidden/h.rs", "run.log", "target/out.rs"] {
        assert!(
            all.iter().any(|p| p == expected),
            "{expected} missing from {all:?}"
        );
    }
    assert!(all.iter().all(|p| !p.starts_with(".git/")));
}

#[test]
fn globs_follow_ripgrep_semantics() {
    assert_eq!(
        found(scope(|s| s.glob = Some(one("*.rs")))),
        ["src/deep/mod.rs", "src/lib.rs", "src/main.rs"]
    );
    assert_eq!(
        found(scope(|s| s.glob = Some(one("deep/*.rs")))),
        Vec::<String>::new(),
        "a glob with `/` is anchored"
    );
    assert_eq!(
        found(scope(|s| s.glob = Some(one("src/deep/*.rs")))),
        ["src/deep/mod.rs"]
    );
    assert_eq!(
        found(scope(|s| s.glob = Some(many(&["*.rs", "!lib.rs"])))),
        ["src/deep/mod.rs", "src/main.rs"]
    );
}

#[test]
fn types_select_and_negate() {
    assert_eq!(
        found(scope(|s| s.file_type = Some(one("markdown")))),
        ["README.md"]
    );
    assert_eq!(
        found(scope(|s| s.file_type = Some(one("!rust")))),
        ["README.md"]
    );
    let (_t, root) = fixture();
    let bad = FindArgs {
        scope: scope(|s| s.file_type = Some(one("nope"))),
        ..FindArgs::default()
    };
    assert!(search_in(&root).find_paths(&bad).is_err());
}

#[test]
fn depth_path_and_dirs() {
    assert_eq!(found(scope(|s| s.max_depth = Some(1))), ["README.md"]);
    assert_eq!(
        found(scope(|s| s.path = Some("src/deep".into()))),
        ["src/deep/mod.rs"]
    );
    let (_t, root) = fixture();
    let dirs = search_in(&root)
        .find_paths(&FindArgs {
            dirs: Some(true),
            ..FindArgs::default()
        })
        .unwrap();
    assert_eq!(dirs.items, ["src", "src/deep"]);
    let missing = FindArgs {
        scope: scope(|s| s.path = Some("nope".into())),
        ..FindArgs::default()
    };
    assert_eq!(
        search_in(&root).find_paths(&missing).unwrap_err(),
        "no such path: nope"
    );
}

#[test]
fn grep_is_sorted_and_paged() {
    let page = grep_with("TODO", |_| {});
    assert_eq!(page.total, 4);
    assert_eq!(
        page.items[0],
        Flat {
            file: "README.md".into(),
            line: 1,
            text: "# TODO readme".into(),
            before: None,
            after: None
        }
    );
    let page = grep_with("TODO", |a| {
        a.page = PageArgs {
            offset: Some(1),
            limit: Some(2),
        }
    });
    let files: Vec<_> = page.items.iter().map(|h| h.file.as_str()).collect();
    assert_eq!(
        (files, page.next),
        (vec!["src/deep/mod.rs", "src/lib.rs"], Some(3))
    );
}

#[test]
fn grep_flags() {
    assert_eq!(
        grep_with("todo", |a| a.pattern.ignore_case = Some(true)).total,
        5,
        "lines, not matches"
    );
    assert_eq!(
        grep_with("todo", |a| a.pattern.smart_case = Some(true)).total,
        5
    );
    assert_eq!(
        grep_with("Todo", |a| a.pattern.smart_case = Some(true)).total,
        0
    );
    assert_eq!(
        grep_with("a;", |a| a.pattern.fixed_strings = Some(true)).total,
        1
    );
    assert_eq!(grep_with("mod", |a| a.pattern.word = Some(true)).total, 1);
    assert_eq!(
        grep_with(r"x\(\) \{\}\n// todo", |a| a.pattern.multiline = Some(true)).total,
        2,
        "a match spanning two lines is two matching lines"
    );
    let (_t, root) = fixture();
    let bad = GrepArgs {
        pattern: Pattern {
            pattern: "(".into(),
            ..Pattern::default()
        },
        ..GrepArgs::default()
    };
    assert!(search_in(&root).grep_lines(&bad).is_err());
}

#[test]
fn grep_context_attaches_lines() {
    let page = grep_with("x\\(\\)", |a| a.context = Some(1));
    let hit = &page.items[0];
    assert_eq!(hit.before.as_deref(), Some(&["// TODO lib".to_owned()][..]));
    assert_eq!(
        hit.after.as_deref(),
        Some(&["// todo lower".to_owned()][..])
    );
    let (_t, root) = fixture();
    let readme = GrepArgs {
        pattern: Pattern {
            pattern: "readme".into(),
            ..Pattern::default()
        },
        ..GrepArgs::default()
    };
    let json = serde_json::to_string(&search_in(&root).grep_lines(&readme).unwrap()).unwrap();
    assert!(
        !json.contains("before"),
        "no context keys without `context`: {json}"
    );
}

#[test]
fn grep_count_per_file() {
    let (_t, root) = fixture();
    let args = GrepArgs {
        pattern: Pattern {
            pattern: "todo".into(),
            ignore_case: Some(true),
            ..Pattern::default()
        },
        ..GrepArgs::default()
    };
    let page = search_in(&root).count_lines(&args).unwrap();
    let got: Vec<_> = page
        .items
        .iter()
        .map(|c| (c.file.as_str(), c.count))
        .collect();
    assert_eq!(
        got,
        [
            ("README.md", 1),
            ("src/deep/mod.rs", 1),
            ("src/lib.rs", 2),
            ("src/main.rs", 1)
        ]
    );
}

#[test]
fn clip_cuts_on_char_boundary() {
    let clipped = clip(&"é".repeat(TEXT_MAX + 5));
    assert_eq!(clipped.chars().count(), TEXT_MAX + 1);
    assert!(clipped.ends_with('…'));
    assert_eq!(clip("  short \n"), "short");
}

// --- regressions from the review ---------------------------------------------------------------

fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, Root) {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("proj/.git")).unwrap();
    for (rel, text) in files {
        let p = tmp.path().join("proj").join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    let root = Root::new(tmp.path().join("proj")).unwrap();
    (tmp, root)
}

fn grep_in(root: &Root, f: impl FnOnce(&mut GrepArgs)) -> Result<Page<Flat>, String> {
    let mut args = GrepArgs::default();
    f(&mut args);
    search_in(root).grep_lines(&args).map(flat)
}

#[test]
fn explicit_file_path_is_searched() {
    let (_t, root) = fixture();
    let page = grep_in(&root, |a| {
        a.pattern.pattern = "TODO".into();
        a.scope.path = Some("src/lib.rs".into());
    })
    .unwrap();
    assert_eq!(page.total, 1);
    let found = search_in(&root).find_paths(&FindArgs {
        scope: scope(|s| s.path = Some("src/lib.rs".into())),
        ..FindArgs::default()
    });
    assert_eq!(found.unwrap().items, ["src/lib.rs"]);
}

#[cfg(unix)]
#[test]
fn never_leaves_the_project() {
    let (tmp, root) = tree(&[("a.rs", "x\n")]);
    std::fs::write(tmp.path().join("secret.txt"), "x\n").unwrap();
    std::fs::create_dir(tmp.path().join("outside")).unwrap();
    std::fs::write(tmp.path().join("outside/s.txt"), "x\n").unwrap();
    std::os::unix::fs::symlink(tmp.path(), root.path().join("up")).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("outside"), root.path().join("out")).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("secret.txt"), root.path().join("s.txt")).unwrap();
    for path in ["..", "../secret.txt", "up", "/etc"] {
        let err = grep_in(&root, |a| {
            a.pattern.pattern = "x".into();
            a.scope.path = Some(path.into());
        })
        .unwrap_err();
        assert!(err.starts_with("path outside the project"), "{path}: {err}");
    }
    let page = grep_in(&root, |a| {
        a.pattern.pattern = "x".into();
        a.scope.follow = Some(true);
    })
    .unwrap();
    assert_eq!(
        page.items
            .iter()
            .map(|h| h.file.as_str())
            .collect::<Vec<_>>(),
        ["a.rs"]
    );
    assert!(
        page.errors
            .unwrap()
            .iter()
            .any(|e| e.contains("leaves the project"))
    );
}

#[test]
fn git_dir_is_refused_as_path() {
    let (_t, root) = tree(&[(".git/config", "x\n")]);
    let args = FindArgs {
        scope: scope(|s| {
            s.path = Some(".git".into());
            s.hidden = Some(true);
        }),
        ..FindArgs::default()
    };
    assert_eq!(
        search_in(&root).find_paths(&args).unwrap_err(),
        "path inside .git: .git"
    );
}

#[test]
fn overlapping_context_and_matching_neighbors() {
    let (_t, root) = tree(&[("f.txt", "head\nhit\ngap\nhit\ntail\nhit\nhit\n")]);
    let page = grep_in(&root, |a| {
        a.pattern.pattern = "hit".into();
        a.context = Some(1);
    })
    .unwrap();
    let got: Vec<_> = page
        .items
        .iter()
        .map(|h| (h.line, h.before.clone().unwrap(), h.after.clone().unwrap()))
        .collect();
    let v = |s: &[&str]| s.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        got,
        [
            (2, v(&["head"]), v(&["gap"])),
            (4, v(&["gap"]), v(&["tail"])),
            (6, v(&["tail"]), v(&["hit"])),
            (7, v(&["hit"]), v(&[])),
        ]
    );
}

#[test]
fn multiline_counts_lines_like_rg() {
    let (_t, root) = tree(&[("f.txt", "head\nhit\ngap\nhit\ntail\nhit\nhit\n")]);
    let multi = Pattern {
        pattern: "hit\\n".into(),
        multiline: Some(true),
        ..Pattern::default()
    };
    let counts = search_in(&root)
        .count_lines(&GrepArgs {
            pattern: multi,
            ..GrepArgs::default()
        })
        .unwrap();
    assert_eq!(counts.items[0].count, 4);
    let page = grep_in(&root, |a| {
        a.pattern = Pattern {
            pattern: "hit\\nhit".into(),
            multiline: Some(true),
            ..Pattern::default()
        };
    })
    .unwrap();
    assert_eq!(
        page.items
            .iter()
            .map(|h| (h.line, h.text.as_str()))
            .collect::<Vec<_>>(),
        [(6, "hit"), (7, "hit")]
    );
}

#[test]
fn deep_offsets_match_full_listing() {
    let body = (0..50)
        .map(|i| format!("hit {i}\n"))
        .collect::<Vec<_>>()
        .concat();
    let (_t, root) = tree(&[("a.txt", &body), ("b.txt", &body), ("c.txt", &body)]);
    let all = grep_in(&root, |a| {
        a.pattern.pattern = "hit".into();
        a.page.limit = Some(0);
    })
    .unwrap();
    assert_eq!(all.total, 150);
    for offset in [0, 49, 50, 99, 120, 149] {
        let page = grep_in(&root, |a| {
            a.pattern.pattern = "hit".into();
            a.page = PageArgs {
                offset: Some(offset),
                limit: Some(3),
            };
        })
        .unwrap();
        assert_eq!(page.total, 150);
        let want: Vec<_> = all.items[offset..(offset + 3).min(150)]
            .iter()
            .map(|h| (&h.file, h.line))
            .collect();
        assert_eq!(
            page.items
                .iter()
                .map(|h| (&h.file, h.line))
                .collect::<Vec<_>>(),
            want,
            "offset {offset}"
        );
    }
}

#[test]
fn dir_globs_filter_directories() {
    let (_t, root) = tree(&[("src/a.rs", ""), ("abc/b.rs", ""), ("a/c.rs", "")]);
    let args = FindArgs {
        dirs: Some(true),
        scope: scope(|s| s.glob = Some(one("src"))),
        ..FindArgs::default()
    };
    assert_eq!(search_in(&root).find_paths(&args).unwrap().items, ["src"]);
}

#[test]
fn rgignore_is_honored() {
    let (_t, root) = tree(&[(".rgignore", "a.rs\n"), ("a.rs", ""), ("b.rs", "")]);
    assert_eq!(
        search_in(&root)
            .find_paths(&FindArgs::default())
            .unwrap()
            .items,
        ["b.rs"]
    );
}

#[cfg(unix)]
#[test]
fn unreadable_files_are_reported() {
    use std::os::unix::fs::PermissionsExt;
    let (_t, root) = tree(&[("a.txt", "x\n"), ("b.txt", "x\n")]);
    let locked = root.path().join("b.txt");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let page = grep_in(&root, |a| a.pattern.pattern = "x".into()).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(page.total, 1);
    let errors = page.errors.unwrap();
    assert!(errors[0].starts_with("b.txt: "), "{errors:?}");
}

#[test]
fn grep_never_reads_denied_files() {
    let (_t, root) = tree(&[
        (".env", "TOKEN=x\n"),
        (".env.local", "TOKEN=y\n"),
        (".env.example", "TOKEN=\n"),
        ("a.rs", "TOKEN\n"),
    ]);
    let page = grep_in(&root, |a| {
        a.pattern.pattern = "TOKEN".into();
        a.scope.hidden = Some(true);
        a.scope.no_ignore = Some(true);
    })
    .unwrap();
    let files: Vec<_> = page.items.iter().map(|h| h.file.as_str()).collect();
    assert_eq!(files, [".env.example", "a.rs"]);
    let err = grep_in(&root, |a| {
        a.pattern.pattern = "TOKEN".into();
        a.scope.path = Some(".env".into());
        a.scope.hidden = Some(true);
    })
    .unwrap_err();
    assert_eq!(err, "contents withheld by the deny list: .env");
    // Names stay visible to `find`.
    let all = FindArgs {
        scope: scope(|s| s.hidden = Some(true)),
        ..FindArgs::default()
    };
    assert!(
        search_in(&root)
            .find_paths(&all)
            .unwrap()
            .items
            .contains(&".env".to_owned())
    );
}

#[test]
fn deny_list_is_configurable() {
    let (_t, root) = tree(&[(".env", "k\n"), ("secrets/a.txt", "k\n"), ("b.txt", "k\n")]);
    let search = Search::new(root.clone().with_deny(&["secrets/"]).unwrap());
    let args = GrepArgs {
        pattern: Pattern {
            pattern: "k".into(),
            ..Pattern::default()
        },
        scope: scope(|s| s.hidden = Some(true)),
        ..GrepArgs::default()
    };
    let files: Vec<_> = search
        .grep_lines(&args)
        .unwrap()
        .items
        .into_iter()
        .map(|h| h.file)
        .collect();
    assert_eq!(
        files,
        [".env", "b.txt"],
        "a configured list replaces the default"
    );
    assert!(
        root.with_deny(&["{a,b"]).is_err(),
        "an invalid glob is rejected"
    );
}

#[test]
fn every_tool_is_read_only() {
    for tool in Search::tool_router().list_all() {
        assert!(
            ot_core::is_read_only(&tool),
            "{} must declare read_only_hint",
            tool.name
        );
    }
}

#[test]
fn grep_groups_lines_by_file_and_pages_by_line() {
    let (_t, root) = tree(&[("a.txt", "x1\nx2\nx3\n"), ("b.txt", "x4\n")]);
    let args = |offset, limit| GrepArgs {
        pattern: Pattern {
            pattern: "x".into(),
            ..Pattern::default()
        },
        page: PageArgs {
            offset: Some(offset),
            limit: Some(limit),
        },
        ..GrepArgs::default()
    };
    let page = search_in(&root).grep_lines(&args(0, 0)).unwrap();
    let shape: Vec<_> = page
        .items
        .iter()
        .map(|g| (g.file.as_str(), g.lines.len()))
        .collect();
    assert_eq!((page.total, shape), (4, vec![("a.txt", 3), ("b.txt", 1)]));
    // A file split across pages starts the next page again.
    let first = search_in(&root).grep_lines(&args(0, 2)).unwrap();
    let second = search_in(&root).grep_lines(&args(2, 2)).unwrap();
    let files = |p: &Page<FileHits>| {
        p.items
            .iter()
            .map(|g| (g.file.clone(), g.lines.len()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (files(&first), first.next),
        (vec![("a.txt".into(), 2)], Some(2))
    );
    assert_eq!(
        (files(&second), second.next),
        (vec![("a.txt".into(), 1), ("b.txt".into(), 1)], None)
    );
    assert_eq!(
        (first.items[0].count, second.items[0].count),
        (3, 3),
        "count covers the whole file, not the page"
    );
    let json = serde_json::to_string(&first).unwrap();
    assert_eq!(
        json.matches("a.txt").count(),
        1,
        "the path is written once per file: {json}"
    );
}

#[cfg(unix)]
#[test]
fn deny_list_follows_symlinks() {
    let (_t, root) = tree(&[(".env", "TOKEN\n"), ("a.rs", "TOKEN\n")]);
    std::os::unix::fs::symlink(root.path().join(".env"), root.path().join("alias.rs")).unwrap();
    let page = grep_in(&root, |a| {
        a.pattern.pattern = "TOKEN".into();
        a.scope.hidden = Some(true);
        a.scope.follow = Some(true);
    })
    .unwrap();
    let files: Vec<_> = page.items.iter().map(|h| h.file.as_str()).collect();
    assert_eq!(files, ["a.rs"], "a symlink to a denied file is denied");
    let err = grep_in(&root, |a| {
        a.pattern.pattern = "TOKEN".into();
        a.scope.path = Some("alias.rs".into());
    })
    .unwrap_err();
    assert_eq!(err, "contents withheld by the deny list: .env");
}

#[test]
fn count_mode_pages_by_file_with_empty_lines() {
    let (_t, root) = tree(&[("a.txt", "x\nx\n"), ("b.txt", "x\n"), ("c.txt", "y\n")]);
    let mut args = GrepArgs {
        count: Some(true),
        ..GrepArgs::default()
    };
    args.pattern.pattern = "x".into();
    args.page.limit = Some(1);
    let page = search_in(&root).grep_lines(&args).unwrap();
    assert_eq!(
        (page.total, page.next),
        (2, Some(1)),
        "total and next count files"
    );
    assert_eq!(
        (page.items[0].file.as_str(), page.items[0].count),
        ("a.txt", 2)
    );
    assert_eq!(page.items[0].lines, []);
}

#[cfg(unix)]
#[test]
fn a_denied_name_does_not_open_its_target() {
    let (_t, root) = tree(&[("public.rs", "TOKEN\n"), ("pub/a.rs", "TOKEN\n")]);
    let p = root.path();
    std::os::unix::fs::symlink(p.join("public.rs"), p.join("blocked.rs")).unwrap();
    std::os::unix::fs::symlink(p.join("pub"), p.join("private")).unwrap();
    let root = root.with_deny(&["blocked.rs", "private/"]).unwrap();
    for path in ["blocked.rs", "private", "private/a.rs"] {
        let err = grep_in(&root, |a| {
            a.pattern.pattern = "TOKEN".into();
            a.scope.path = Some(path.into());
        })
        .unwrap_err();
        assert_eq!(err, format!("contents withheld by the deny list: {path}"));
    }
}
