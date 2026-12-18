use std::path::Path;
use std::process::Command;

use super::*;

fn sh(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write(dir: &Path, file: &str, text: &str) {
    let p = dir.join(file);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

const PY_OLD: &str = "import os\n\n\nclass Invoice:\n    def total(self):\n        return 1\n\n    def tax(self):\n        return 0\n\n\ndef helper():\n    return 2\n";
const PY_NEW: &str = "import os\nimport sys\n\n\nclass Invoice:\n    def total(self):\n        return 1 + self.tax()\n\n    @property\n    def due(self):\n        return 3\n\n\ndef helper():\n    return 2\n";
const RS_OLD: &str =
    "pub struct P;\n\nimpl P {\n    pub fn a(&self) -> u8 {\n        1\n    }\n}\n";
const RS_NEW: &str = "pub struct P;\n\nimpl P {\n    /// Now two.\n    pub fn a(&self) -> u8 {\n        2\n    }\n}\n\npub fn b() {}\n";

/// A repo on `main` with one commit, then a feature branch with work in progress.
fn repo() -> (tempfile::TempDir, Git) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    sh(dir, &["init", "-q", "-b", "main"]);
    write(dir, "app/billing.py", PY_OLD);
    write(dir, "src/lib.rs", RS_OLD);
    write(dir, "README.md", "# x\n");
    write(dir, ".env", "SECRET=1\n");
    write(dir, "gone.txt", "bye\n");
    sh(dir, &["add", "-A"]);
    sh(dir, &["commit", "-q", "-m", "first"]);
    sh(dir, &["checkout", "-q", "-b", "feature"]);
    write(dir, "app/billing.py", PY_NEW);
    sh(dir, &["commit", "-q", "-am", "billing: due"]);
    write(dir, "src/lib.rs", RS_NEW);
    write(dir, "README.md", "# x\n\nmore\n");
    write(dir, ".env", "SECRET=2\n");
    write(dir, "new.py", "def fresh():\n    pass\n");
    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    let git = Git::new(Root::new(dir).unwrap());
    (tmp, git)
}

fn symbols_of(c: &Changes, file: &str) -> Vec<(String, &'static str, Option<u32>, usize, usize)> {
    c.files
        .items
        .iter()
        .find(|f| f.file == file)
        .unwrap_or_else(|| panic!("{file} not in {:?}", c.files.items))
        .symbols
        .as_ref()
        .unwrap()
        .iter()
        .map(|s| (s.name.clone(), s.change, s.line, s.insertions, s.deletions))
        .collect()
}

#[tokio::test]
async fn changes_map_python_and_rust_to_symbols() {
    let (_tmp, git) = repo();
    let c = git
        .changes_page(ChangesArgs {
            base: Some("main".into()),
            ..ChangesArgs::default()
        })
        .await
        .unwrap();
    assert_eq!((c.base.as_str(), c.head.as_str()), ("main", "WORKTREE"));
    let files: Vec<_> = c
        .files
        .items
        .iter()
        .map(|f| (f.file.as_str(), f.status))
        .collect();
    assert_eq!(
        files,
        [
            ("README.md", "modified"),
            ("app/billing.py", "modified"),
            ("gone.txt", "deleted"),
            ("new.py", "untracked"),
            ("src/lib.rs", "modified"),
        ],
        ".env is withheld"
    );
    assert_eq!(
        c.files.errors.as_deref(),
        Some(&["1 changed files withheld by the deny list".to_owned()][..])
    );
    assert_eq!(
        symbols_of(&c, "app/billing.py"),
        [
            ("<module>".into(), "modified", None, 1, 0),
            ("Invoice.tax".into(), "removed", None, 0, 2),
            ("Invoice.total".into(), "modified", Some(6), 1, 1),
            ("Invoice.due".into(), "added", Some(9), 3, 0),
        ]
    );
    assert_eq!(
        symbols_of(&c, "src/lib.rs"),
        [
            ("<module>".into(), "modified", None, 1, 0),
            ("P::a".into(), "modified", Some(4), 2, 1),
            ("b".into(), "added", Some(10), 1, 0),
        ]
    );
    let readme = c
        .files
        .items
        .iter()
        .find(|f| f.file == "README.md")
        .unwrap();
    assert_eq!(readme.diff.as_deref(), Some(" # x\n+\n+more"));
    let fresh = symbols_of(&c, "new.py");
    assert_eq!(fresh, [("fresh".into(), "added", Some(1), 2, 0)]);
    let python = c
        .files
        .items
        .iter()
        .find(|f| f.file == "app/billing.py")
        .unwrap();
    let due = &python.symbols.as_ref().unwrap()[3];
    assert_eq!(
        due.diff.as_deref(),
        Some("+    @property\n+    def due(self):\n+        return 3")
    );
}

#[tokio::test]
async fn changes_between_commits_and_paths() {
    let (tmp, git) = repo();
    sh(tmp.path(), &["add", "-A"]);
    sh(tmp.path(), &["commit", "-q", "-m", "rest"]);
    let c = git
        .changes_page(ChangesArgs {
            base: Some("main".into()),
            head: Some("feature~1".into()),
            paths: Some(vec!["app".into()]),
            diff: Some(false),
            ..ChangesArgs::default()
        })
        .await
        .unwrap();
    assert_eq!(c.files.total, 1);
    let f = &c.files.items[0];
    assert_eq!(
        (f.file.as_str(), f.insertions, f.deletions),
        ("app/billing.py", 5, 3)
    );
    assert!(f.symbols.as_ref().unwrap().iter().all(|s| s.diff.is_none()));
    assert_eq!(c.head.len(), 12);
}

#[tokio::test]
async fn paths_are_relative_to_a_subdirectory_root() {
    let (tmp, _) = repo();
    let git = Git::new(Root::new(tmp.path().join("app")).unwrap());
    let c = git
        .changes_page(ChangesArgs {
            base: Some("main".into()),
            ..ChangesArgs::default()
        })
        .await
        .unwrap();
    let files: Vec<_> = c.files.items.iter().map(|f| f.file.as_str()).collect();
    assert_eq!(files, ["billing.py"]);
    let s = git.status_page(StatusArgs::default()).await.unwrap();
    assert!(s.files.items.is_empty(), "{:?}", s.files.items);
}

#[tokio::test]
async fn options_never_come_from_the_agent() {
    let (tmp, git) = repo();
    for base in ["--output=/tmp/x", "-p"] {
        let err = git
            .changes_page(ChangesArgs {
                base: Some(base.into()),
                ..ChangesArgs::default()
            })
            .await
            .unwrap_err();
        assert!(err.contains("not a revision"), "{err}");
    }
    let out = tmp.path().join("leak");
    let c = git
        .changes_page(ChangesArgs {
            base: Some("main".into()),
            paths: Some(vec![format!("--output={}", out.display())]),
            ..ChangesArgs::default()
        })
        .await
        .unwrap();
    assert_eq!(c.files.total, 0);
    assert!(!out.exists());
    let err = git
        .changes_page(ChangesArgs {
            base: Some("nope".into()),
            ..ChangesArgs::default()
        })
        .await
        .unwrap_err();
    assert!(err.contains("unknown revision: nope"), "{err}");
}

#[tokio::test]
async fn default_base_is_found_and_status_and_log_read_the_repo() {
    let (_tmp, git) = repo();
    let c = git.changes_page(ChangesArgs::default()).await.unwrap();
    assert_eq!(c.base, "main");

    let s = git.status_page(StatusArgs::default()).await.unwrap();
    assert_eq!(s.branch.as_deref(), Some("feature"));
    let files: Vec<_> = s
        .files
        .items
        .iter()
        .map(|e| (e.file.as_str(), e.xy.as_str()))
        .collect();
    assert_eq!(
        files,
        [
            ("README.md", " M"),
            ("gone.txt", " D"),
            ("src/lib.rs", " M"),
            ("new.py", "??"),
        ]
    );
    assert_eq!(
        s.files.errors.as_ref().map(Vec::len),
        Some(1),
        ".env withheld"
    );

    let log = git
        .log_page(LogArgs {
            page: PageArgs {
                offset: None,
                limit: Some(1),
            },
            ..LogArgs::default()
        })
        .await
        .unwrap();
    assert_eq!((log.total, log.next), (2, Some(1)));
    assert_eq!(log.items[0].subject, "billing: due");
    let rest = git
        .log_page(LogArgs {
            paths: Some(vec!["README.md".into()]),
            ..LogArgs::default()
        })
        .await
        .unwrap();
    assert_eq!((rest.total, rest.next), (1, None));
    assert_eq!(rest.items[0].subject, "first");
}

#[test]
fn branch_headers() {
    let mut s = Status {
        branch: None,
        upstream: None,
        ahead: None,
        behind: None,
        files: Page {
            total: 0,
            items: Vec::new(),
            next: None,
            errors: None,
        },
    };
    branch_header("main...origin/main [ahead 1, behind 2]", &mut s);
    assert_eq!(
        (
            s.branch.as_deref(),
            s.upstream.as_deref(),
            s.ahead,
            s.behind
        ),
        (Some("main"), Some("origin/main"), Some(1), Some(2))
    );
    s.branch = None;
    branch_header("HEAD (no branch)", &mut s);
    assert_eq!(s.branch, None);
    branch_header("No commits yet on dev", &mut s);
    assert_eq!(s.branch.as_deref(), Some("dev"));
}

#[tokio::test]
async fn changes_pages_build_only_their_files() {
    let (_tmp, git) = repo();
    let page = |offset, limit| ChangesArgs {
        base: Some("main".into()),
        page: PageArgs {
            offset: Some(offset),
            limit: Some(limit),
        },
        ..ChangesArgs::default()
    };
    let first = git.changes_page(page(0, 2)).await.unwrap();
    let files: Vec<_> = first.files.items.iter().map(|f| f.file.as_str()).collect();
    assert_eq!((first.files.total, first.files.next), (5, Some(2)));
    assert_eq!(files, ["README.md", "app/billing.py"]);
    let last = git.changes_page(page(4, 2)).await.unwrap();
    assert_eq!((last.files.total, last.files.next), (5, None));
    assert_eq!(last.files.items[0].file, "src/lib.rs");
    assert!(last.files.items[0].symbols.is_some());
}

/// A root that is not a repository, with two repositories below it.
fn two_repos() -> (tempfile::TempDir, Git) {
    let tmp = tempfile::tempdir().unwrap();
    for (name, file) in [("alpha", "a.py"), ("beta", "b.rs")] {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        sh(&dir, &["init", "-q", "-b", "main"]);
        write(&dir, file, "def f():\n    pass\n");
        write(&dir, "sub/x.txt", "x\n");
        sh(&dir, &["add", "-A"]);
        sh(&dir, &["commit", "-q", "-m", &format!("{name} first")]);
        write(&dir, file, "def f():\n    return 1\n");
        write(&dir, "sub/new.txt", "n\n");
    }
    write(tmp.path(), ".env", "S=1\n");
    let git = Git::new(Root::new(tmp.path()).unwrap());
    (tmp, git)
}

#[tokio::test]
async fn repo_selects_a_repository_below_the_root() {
    let (_tmp, git) = two_repos();
    let err = git.status_page(StatusArgs::default()).await.unwrap_err();
    assert!(err.contains("pass `repo`"), "{err}");

    let s = git
        .status_page(StatusArgs {
            repo: Some("beta".into()),
            ..StatusArgs::default()
        })
        .await
        .unwrap();
    let files: Vec<_> = s
        .files
        .items
        .iter()
        .map(|e| (e.file.as_str(), e.xy.as_str()))
        .collect();
    assert_eq!(files, [("beta/b.rs", " M"), ("beta/sub/new.txt", "??")]);

    let c = git
        .changes_page(ChangesArgs {
            repo: Some("alpha/".into()),
            base: Some("HEAD".into()),
            ..ChangesArgs::default()
        })
        .await
        .unwrap();
    let files: Vec<_> = c
        .files
        .items
        .iter()
        .map(|f| (f.file.as_str(), f.status))
        .collect();
    assert_eq!(
        files,
        [
            ("alpha/a.py", "modified"),
            ("alpha/sub/new.txt", "untracked")
        ]
    );
    assert_eq!(symbols_of(&c, "alpha/a.py")[0].0, "f");

    let only = git
        .changes_page(ChangesArgs {
            repo: Some("alpha".into()),
            base: Some("HEAD".into()),
            paths: Some(vec!["alpha/sub".into()]),
            ..ChangesArgs::default()
        })
        .await
        .unwrap();
    assert_eq!(only.files.items[0].file, "alpha/sub/new.txt");
    assert_eq!(only.files.total, 1);

    let log = git
        .log_page(LogArgs {
            repo: Some("alpha".into()),
            paths: Some(vec!["alpha/a.py".into()]),
            ..LogArgs::default()
        })
        .await
        .unwrap();
    assert_eq!(log.items[0].subject, "alpha first");

    for (repo, paths, want) in [
        ("alpha", vec!["beta/b.rs"], "outside repo alpha"),
        ("alpha", vec!["alpha/../beta"], "outside repo alpha"),
        ("../", vec![], "outside the project"),
        ("nope", vec![], "nope"),
        (".env", vec![], "withheld"),
        ("alpha/a.py", vec![], "not a directory"),
    ] {
        let err = git
            .log_page(LogArgs {
                repo: Some(repo.into()),
                paths: Some(paths.into_iter().map(String::from).collect()),
                ..LogArgs::default()
            })
            .await
            .unwrap_err();
        assert!(err.contains(want), "{repo}: {err}");
    }
}
