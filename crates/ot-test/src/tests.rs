use std::path::Path;

use super::*;

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

fn ids(p: &Parsed) -> Vec<&str> {
    p.failures.iter().map(|f| f.id.as_str()).collect()
}

fn saved(id: &str) -> SavedFailure {
    SavedFailure {
        failure: Failure {
            id: id.into(),
            kind: Kind::Fail,
            file: None,
            line: None,
            message: String::new(),
        },
        detail: String::new(),
    }
}

#[test]
fn django_text_output() {
    let p = parse::django::parse(&fixture("django.txt")).unwrap();
    assert_eq!(
        p.counts,
        Counts {
            passed: 1,
            failed: 1,
            errors: 2,
            skipped: 1,
            total: 5
        }
    );
    assert_eq!(
        ids(&p),
        [
            "test_broken",
            "orders.tests.test_sample.SampleTests.test_errors",
            "orders.tests.test_sample.SampleTests.test_fails"
        ]
    );
    let [broken, errors, fails] = &p.failures[..] else {
        panic!()
    };
    assert!(broken.module && broken.kind == Kind::Error);
    assert_eq!(
        broken.message,
        "ModuleNotFoundError: No module named 'no_such_module_here'"
    );
    assert_eq!(
        broken.frames.last().unwrap(),
        &("/home/dev/shop/orders/tests/test_broken.py".to_owned(), 1)
    );
    assert_eq!(errors.kind, Kind::Error);
    assert_eq!(errors.message, "KeyError: 'missing'");
    assert_eq!(
        errors.frames.last().unwrap().1,
        5,
        "innermost frame: the helper"
    );
    assert_eq!(fails.kind, Kind::Fail);
    assert_eq!(fails.message, "AssertionError: {'a': 1} != {'a': 2}");
    assert!(fails.detail.starts_with("FAIL: test_fails"));
    assert!(fails.detail.contains("+ {'a': 2}"));
}

#[test]
fn django_parallel_output_with_log_noise() {
    let p = parse::django::parse(&fixture("django_parallel.txt")).unwrap();
    assert_eq!(
        p.counts,
        Counts {
            passed: 29,
            failed: 1,
            errors: 1,
            skipped: 1,
            total: 32
        }
    );
    assert_eq!(p.failures.len(), 2);
    assert_eq!(
        p.failures[1].message,
        "AssertionError: {'a': 1} != {'a': 2}"
    );
    let (file, line) = p.failures[1].frames.last().unwrap();
    assert!(
        file.ends_with("unittest/case.py") && *line == 732,
        "outer frames are kept"
    );
}

#[test]
fn django_variants() {
    let text = "\
======================================================================
ERROR: setUpClass (app.tests.Things)
----------------------------------------------------------------------
Traceback (most recent call last):
  File \"/p/app/tests.py\", line 9, in setUpClass
    raise RuntimeError('db down')
RuntimeError: db down

======================================================================
FAIL: test_old (app.tests.Things)
----------------------------------------------------------------------
AssertionError: 1 != 2

----------------------------------------------------------------------
Ran 0 tests in 0.002s

FAILED (errors=1, failures=1)
";
    let p = parse::django::parse(text).unwrap();
    assert_eq!(ids(&p), ["app.tests.Things", "app.tests.Things.test_old"]);
    assert_eq!(p.failures[0].message, "RuntimeError: db down");
    assert_eq!(p.failures[1].message, "AssertionError: 1 != 2");
    let ok = parse::django::parse("Found 3 test(s).\n...\nRan 3 tests in 0.1s\n\nOK (skipped=1)\n");
    assert_eq!(
        ok.unwrap().counts,
        Counts {
            passed: 2,
            skipped: 1,
            total: 3,
            ..Counts::default()
        }
    );
    assert!(parse::django::parse("django.db.utils.OperationalError: no db\n").is_none());
}

#[test]
fn pytest_text_output() {
    let p = parse::pytest::parse(&fixture("pytest.txt")).unwrap();
    assert_eq!(
        p.counts,
        Counts {
            passed: 2,
            failed: 2,
            errors: 1,
            skipped: 1,
            total: 6
        }
    );
    assert_eq!(
        ids(&p),
        [
            "tests/test_a.py::test_fails",
            "tests/test_a.py::TestGroup::test_param[2]",
            "tests/test_a.py::test_fixture_error"
        ]
    );
    let msgs: Vec<&str> = p.failures.iter().map(|f| f.message.as_str()).collect();
    assert_eq!(
        msgs,
        [
            "AssertionError: assert {'a': 1} == {'a': 2}",
            "AssertionError: n should be one",
            "RuntimeError: fixture exploded"
        ]
    );
    assert_eq!(p.failures[1].frames, [("tests/test_a.py".to_owned(), 26)]);
    assert_eq!(p.failures[2].kind, Kind::Error);
    assert!(p.failures[0].detail.contains("Differing items"));
}

#[test]
fn pytest_collection_error_and_quiet_summary() {
    let p = parse::pytest::parse(&fixture("pytest_collect.txt")).unwrap();
    assert_eq!(p.counts.errors, 1);
    assert_eq!(ids(&p), ["tests/test_broken.py"]);
    assert_eq!(p.failures[0].kind, Kind::Error);
    assert_eq!(
        p.failures[0].message,
        "ModuleNotFoundError: No module named 'nope_module'"
    );
    assert_eq!(p.failures[0].frames.last().unwrap().1, 1);
    let quiet = parse::pytest::parse("..s\n2 passed, 1 skipped in 0.01s\n").unwrap();
    assert_eq!((quiet.counts.passed, quiet.counts.total), (2, 3));
    let none = parse::pytest::parse("=== no tests ran in 0.01s ===\n").unwrap();
    assert_eq!(none.counts.total, 0);
    assert!(parse::pytest::parse("ImportError while loading conftest\n").is_none());
}

#[test]
fn cargo_text_output() {
    let p = parse::cargo::parse(&fixture("cargo.txt")).unwrap();
    assert_eq!(
        p.counts,
        Counts {
            passed: 2,
            failed: 3,
            errors: 0,
            skipped: 1,
            total: 6
        }
    );
    assert_eq!(
        ids(&p),
        ["tests::panics", "tests::wrong", "integration_bad"]
    );
    assert_eq!(
        p.failures[1].message,
        "assertion `left == right` failed: math is off"
    );
    assert_eq!(p.failures[1].frames, [("src/lib.rs".to_owned(), 6)]);
    assert!(p.failures[1].detail.contains("some stdout"));
    assert_eq!(p.failures[2].frames, [("tests/it.rs".to_owned(), 2)]);
    assert!(parse::cargo::parse("error[E0308]: mismatched types\n").is_none());
    // `-q` prints no `... FAILED` lines; names come from the list after the blocks.
    let quiet = "running 2 tests\n.F\nfailures:\n\n---- b stdout ----\n\nthread 'b' panicked at \
                 src/x.rs:3:5:\nnope\n\n\nfailures:\n    b\n\ntest result: FAILED. 1 passed; 1 \
                 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
    let q = parse::cargo::parse(quiet).unwrap();
    assert_eq!(ids(&q), ["b"]);
    assert_eq!(q.failures[0].message, "nope");
}

#[test]
fn vitest_json_report() {
    let p = parse::vitest::parse(&fixture("vitest.json"), Path::new("/home/dev/web")).unwrap();
    assert_eq!(
        p.counts,
        Counts {
            passed: 2,
            failed: 2,
            errors: 1,
            skipped: 1,
            total: 6
        }
    );
    assert_eq!(
        ids(&p),
        [
            "src/a.test.js > math > fails",
            "src/a.test.js > math > throws",
            "src/broken.test.js"
        ]
    );
    let throws = &p.failures[1];
    assert_eq!(
        throws.message,
        "TypeError: Cannot read properties of undefined (reading 'deep')"
    );
    assert_eq!(
        throws.frames.last().unwrap(),
        &("/home/dev/web/src/a.test.js".to_owned(), 2),
        "innermost last"
    );
    assert!(!throws.detail.contains("node_modules"));
    assert_eq!(p.failures[2].kind, Kind::Error);
    assert!(
        p.failures[2]
            .message
            .starts_with("Cannot find module './nope.js'")
    );
    let noisy = format!("some console line\n{}", fixture("vitest.json"));
    assert!(parse::vitest::parse(&noisy, Path::new("/home/dev/web")).is_some());
}

#[test]
fn labels_are_checked() {
    for good in [
        "app.tests.T.test_a",
        "tests/test_a.py::test_x[1-2]",
        "src/a.test.ts",
    ] {
        assert!(check_label(good).is_ok(), "{good}");
    }
    for bad in ["", "-k", "--settings=x", "a b", "a\nb", "a\u{0}"] {
        assert!(check_label(bad).is_err(), "{bad:?}");
    }
    for good in ["t::name", "a..b/c", "tests/t.py::test[..]"] {
        assert!(check_label(good).is_ok(), "{good}");
    }
    for bad in [
        "/etc/passwd",
        "\\server\\x",
        "C:",
        "C:x",
        "c:\\x",
        "..",
        "../x",
        "a/../b",
        "a\\..\\b",
        "a/..",
        "..::test",
        "../x::t",
        "a\\..::t",
    ] {
        assert!(check_label(bad).is_err(), "{bad:?}");
    }
}

const PYTEST_SAME_NAME: &str = "\
=================================== FAILURES ===================================
____________________________________ test_x ____________________________________

    def test_x():
>       assert 0
E       assert 0

tests/b/test_m.py:2: AssertionError
____________________________________ test_x ____________________________________

    def test_x():
>       assert 1 == 2
E       assert 1 == 2

tests/a/test_m.py:5: AssertionError
________________________________ test_p[a - b] _________________________________

>   raise ValueError('bad')
E   ValueError: bad

tests/a/test_m.py:9: ValueError
=========================== short test summary info ============================
FAILED tests/a/test_m.py::test_x - assert 1 == 2
FAILED tests/b/test_m.py::test_x - assert 0
FAILED tests/a/test_m.py::test_p[a - b] - ValueError: bad
============================== 3 failed in 0.05s ===============================
";

#[test]
fn pytest_same_name_in_two_files_and_dashes_in_params() {
    let text = PYTEST_SAME_NAME;
    let p = parse::pytest::parse(text).unwrap();
    assert_eq!(
        ids(&p),
        [
            "tests/a/test_m.py::test_x",
            "tests/b/test_m.py::test_x",
            "tests/a/test_m.py::test_p[a - b]"
        ]
    );
    let msgs: Vec<&str> = p.failures.iter().map(|f| f.message.as_str()).collect();
    assert_eq!(msgs, ["assert 1 == 2", "assert 0", "ValueError: bad"]);
    assert_eq!(p.failures[0].frames, [("tests/a/test_m.py".to_owned(), 5)]);
    assert_eq!(p.failures[1].frames, [("tests/b/test_m.py".to_owned(), 2)]);
    assert_eq!(p.failures[2].frames, [("tests/a/test_m.py".to_owned(), 9)]);
}

#[test]
fn cargo_same_name_in_two_binaries() {
    let one = |file: &str, line: u32| {
        format!(
            "running 1 test\ntest tests::same ... FAILED\n\nfailures:\n\n---- tests::same stdout \
             ----\n\nthread 'tests::same' panicked at {file}:{line}:5:\nboom in {file}\n\n\n\
             failures:\n    tests::same\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 \
             measured; 0 filtered out; finished in 0.00s\n\n"
        )
    };
    let text = format!("{}{}", one("src/lib.rs", 3), one("tests/it.rs", 7));
    let p = parse::cargo::parse(&text).unwrap();
    assert_eq!(p.counts.failed, 2);
    assert_eq!(ids(&p), ["tests::same", "tests::same"]);
    assert_eq!(p.failures[0].frames, [("src/lib.rs".to_owned(), 3)]);
    assert_eq!(p.failures[1].frames, [("tests/it.rs".to_owned(), 7)]);
    assert_eq!(p.failures[1].message, "boom in tests/it.rs");
}

#[cfg(unix)]
#[test]
fn vitest_text_after_the_report_and_symlinked_dir() {
    let noisy = format!("before\n{}\nafter {{ not json }}\n", fixture("vitest.json"));
    let p = parse::vitest::parse(&noisy, Path::new("/home/dev/web")).unwrap();
    assert_eq!(p.failures[0].id, "src/a.test.js > math > fails");

    let tmp = tempfile::tempdir().unwrap();
    let real = ot_core::sys::canonicalize(tmp.path()).unwrap().join("real");
    std::fs::create_dir_all(&real).unwrap();
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let report = fixture("vitest.json").replace("/home/dev/web", &real.display().to_string());
    let p = parse::vitest::parse(&report, &link).unwrap();
    assert_eq!(p.failures[0].id, "src/a.test.js > math > fails");
}

#[test]
fn runner_flags_and_rerun_labels() {
    let report = Path::new("/c/report.json");
    assert_eq!(
        Runner::Vitest.report_args(report),
        ["--reporter=json", "--outputFile=/c/report.json"]
    );
    let mut argv = vec!["cargo".into(), "test".into(), "--no-fail-fast".into()];
    Runner::Cargo.failfast(&mut argv);
    Runner::Cargo.push_labels(&mut argv, &["a::b".into()], true);
    assert_eq!(argv, ["cargo", "test", "--", "a::b", "--exact"]);
    let mut argv = vec![
        "cargo".into(),
        "test".into(),
        "--".into(),
        "--nocapture".into(),
    ];
    Runner::Cargo.push_labels(&mut argv, &["x".into()], false);
    assert_eq!(argv, ["cargo", "test", "--", "--nocapture", "x"]);
    let mut argv = vec!["manage.py".into()];
    Runner::Django.failfast(&mut argv);
    assert_eq!(argv, ["manage.py", "--failfast"]);

    let failed = [
        saved("src/a.test.ts > math > adds (1+1)"),
        saved("src/a.test.ts > top"),
        saved("src/broken.test.ts"),
    ];
    assert_eq!(
        Runner::Vitest.rerun_labels(&failed),
        [
            "src/a.test.ts",
            "src/broken.test.ts",
            "-t",
            r"^(?:math adds \(1\+1\)|top)$"
        ]
    );
    let failed = [saved("t.py::a"), saved("t.py::a"), saved("t.py::b")];
    assert_eq!(Runner::Pytest.rerun_labels(&failed), ["t.py::a", "t.py::b"]);
}

struct Project {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    cache: PathBuf,
}

fn project() -> Project {
    let tmp = tempfile::tempdir().unwrap();
    let root = ot_core::sys::canonicalize(tmp.path()).unwrap().join("proj");
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::write(root.join("app/tests.py"), "").unwrap();
    let cache = tmp.path().join("cache");
    Project {
        _tmp: tmp,
        root,
        cache,
    }
}

fn tests(p: &Project, options: &str) -> Result<Tests, String> {
    let options: toml::Table = toml::from_str(options).unwrap();
    Ok(Tests::new(Root::new(&p.root).unwrap(), &options)?.with_cache(p.cache.clone()))
}

#[cfg(unix)] // runs `sh` fixtures and Unix paths
#[test]
fn config_is_checked() {
    let p = project();
    let err = |o: &str| tests(&p, o).err().unwrap();
    assert!(
        err("[suites.a]\nrunner = \"django\"\ncommand = [\"x\"]\ndir = \"..\"\n")
            .contains("inside the project")
    );
    assert!(err("[suites.a]\ncommand = [\"x\"]\n").contains("`runner` is required"));
    assert!(err("[suites.a]\nrunner = \"jest\"\ncommand = [\"x\"]\n").contains("unknown runner"));
    assert!(err("[suites.a]\nrunner = \"cargo\"\ncommand = \"cargo test\"\n").contains("no shell"));
    assert!(
        err("[suites.a]\nrunner = \"cargo\"\ncommand = [\"x\"]\nshell = true\n")
            .contains("unknown option `shell`")
    );
    assert!(err("other = 1\n").contains("unknown option `other`"));
    let t = tests(
        &p,
        "[suites.api]\nrunner = \"django\"\ndir = \"app\"\ncommand = [\"python3\", \"manage.py\", \
         \"test\"]\ndescription = \"backend\"\nchanged = [\"x\"]\n",
    )
    .unwrap();
    let page = t.list_suites(SuitesArgs::default());
    let s = &page.items[0];
    assert_eq!(
        (
            s.name.as_str(),
            s.dir.as_str(),
            s.command.as_str(),
            s.changed
        ),
        ("api", "app", "python3 manage.py test", true)
    );
}

#[cfg(unix)]
/// A stand-in for `manage.py test`: prints its arguments, then a failure in `app/tests.py`.
const FAKE_DJANGO: &str = r#"
[suites.api]
runner = "django"
command = ["sh", "-c", """
echo "args:$*"
cat <<EOF
======================================================================
FAIL: test_a (app.tests.T.test_a)
----------------------------------------------------------------------
Traceback (most recent call last):
  File "$PWD/app/tests.py", line 7, in test_a
    self.assertTrue(False)
AssertionError: False is not true

----------------------------------------------------------------------
Ran 2 tests in 0.010s

FAILED (failures=1)
EOF
exit 1
""", "sh"]
changed = ["sh", "-c", "echo app.tests.T.test_a app.tests.U"]
env = { EXTRA = "1" }

[suites.slow]
runner = "django"
command = ["sleep", "5"]

[suites.broken]
runner = "cargo"
command = ["sh", "-c", "echo 'error[E0425]: cannot find value'; exit 101"]

[suites.missing]
runner = "pytest"
command = ["ot-no-such-test-runner"]
"#;

#[cfg(unix)]
fn log(p: &Project, suite: &str) -> String {
    std::fs::read_to_string(p.cache.join(suite).join("last.log")).unwrap()
}

#[cfg(unix)] // runs `sh` fixtures and Unix paths
#[test]
fn runs_parses_saves_and_reruns() {
    let p = project();
    let t = tests(&p, FAKE_DJANGO).unwrap();
    let run = |args: RunArgs| block_on(t.run_suite(args));
    let api = || Some("api".to_owned());

    let r = run(RunArgs {
        suite: api(),
        failfast: Some(true),
        ..RunArgs::default()
    })
    .unwrap();
    assert_eq!(r.status, Status::Failed);
    assert_eq!(
        (r.counts.passed, r.counts.failed, r.counts.total),
        (1, 1, 2)
    );
    assert_eq!(r.failures[0].id, "app.tests.T.test_a");
    assert_eq!(r.failures[0].file.as_deref(), Some("app/tests.py"));
    assert_eq!(r.failures[0].line, Some(7));
    assert_eq!(r.failures[0].message, "AssertionError: False is not true");
    assert!(r.tail.is_none() && r.labels.is_empty());
    assert!(log(&p, "api").starts_with("args:--failfast\n"));

    let last = t.last_run(LastArgs::default().with_suite("api")).unwrap();
    assert_eq!(last, r);
    let detail = t
        .failure_detail(FailureArgs {
            suite: api(),
            id: Some("app.tests.T.test_a".into()),
            lines: Some(2),
            ..FailureArgs::default()
        })
        .unwrap();
    assert_eq!(
        detail.text,
        "    self.assertTrue(False)\nAssertionError: False is not true"
    );
    assert_eq!(detail.omitted_lines, Some(3));
    let whole = t
        .failure_detail(FailureArgs {
            suite: api(),
            lines: Some(0),
            ..FailureArgs::default()
        })
        .unwrap();
    assert!(
        whole.text.contains("  File \"app/tests.py\", line 7"),
        "{}",
        whole.text
    );
    assert!(
        t.failure_detail(FailureArgs {
            suite: api(),
            index: Some(4),
            ..FailureArgs::default()
        })
        .is_err()
    );

    let r = run(RunArgs {
        suite: api(),
        only_failed: Some(true),
        ..RunArgs::default()
    })
    .unwrap();
    assert_eq!(r.labels, ["app.tests.T.test_a"]);
    assert!(log(&p, "api").starts_with("args:app.tests.T.test_a\n"));

    let r = run(RunArgs {
        suite: api(),
        changed: Some(true),
        ..RunArgs::default()
    })
    .unwrap();
    assert_eq!(r.labels, ["app.tests.T.test_a", "app.tests.U"]);

    let r = run(RunArgs {
        suite: api(),
        labels: Some(OneOrMany::Many(vec!["app.tests".into(), "other".into()])),
        max_failures: Some(0),
        ..RunArgs::default()
    })
    .unwrap();
    assert!(r.failures.is_empty() && r.more_failures == Some(1));
    assert!(log(&p, "api").starts_with("args:app.tests other\n"));
}

#[cfg(unix)] // runs `sh` fixtures and Unix paths
#[test]
fn default_labels_only_for_a_whole_suite_run() {
    let p = project();
    let options = FAKE_DJANGO.replace(
        "env = { EXTRA = \"1\" }",
        "env = { EXTRA = \"1\" }\ndefault_labels = [\"apps\"]",
    );
    let t = tests(&p, &options).unwrap();
    let run = |args: RunArgs| block_on(t.run_suite(args));
    let api = || Some("api".to_owned());

    let r = run(RunArgs {
        suite: api(),
        ..RunArgs::default()
    })
    .unwrap();
    assert_eq!(r.labels, ["apps"]);
    assert!(log(&p, "api").starts_with("args:apps\n"));

    let r = run(RunArgs {
        suite: api(),
        labels: Some(OneOrMany::One("apps.x.tests".into())),
        ..RunArgs::default()
    })
    .unwrap();
    assert_eq!(r.labels, ["apps.x.tests"]);
    assert!(log(&p, "api").starts_with("args:apps.x.tests\n"));
}

#[cfg(unix)] // runs `sh` fixtures and Unix paths
#[test]
fn bad_run_args_are_refused() {
    let p = project();
    let t = tests(&p, FAKE_DJANGO).unwrap();
    let run = |args: RunArgs| block_on(t.run_suite(args));
    let api = || Some("api".to_owned());
    for bad in [
        RunArgs {
            suite: api(),
            labels: Some(OneOrMany::One("--settings=evil".into())),
            ..RunArgs::default()
        },
        RunArgs {
            suite: api(),
            labels: Some(OneOrMany::One("a; rm -rf /".into())),
            ..RunArgs::default()
        },
        RunArgs {
            suite: api(),
            labels: Some(OneOrMany::One("a".into())),
            changed: Some(true),
            ..RunArgs::default()
        },
        RunArgs::default(),
    ] {
        assert!(run(bad).is_err());
    }
}

#[cfg(unix)] // runs `sh` fixtures and Unix paths
#[test]
fn changed_exit_3_is_not_silent() {
    let p = project();
    let suite = |changed: &str| {
        FAKE_DJANGO.replace(
            r#"changed = ["sh", "-c", "echo app.tests.T.test_a app.tests.U"]"#,
            &format!(r#"changed = ["sh", "-c", "{changed}"]"#),
        )
    };
    let changed = |t: &Tests| {
        block_on(t.run_suite(RunArgs {
            suite: Some("api".into()),
            changed: Some(true),
            ..RunArgs::default()
        }))
    };
    let why = "echo \\\"unmapped file $PWD/lib/x.py\\\" >&2; exit 3";
    let t = tests(&p, &suite(why)).unwrap();
    let err = changed(&t).unwrap_err();
    assert!(
        err.contains("exit 3") && err.contains("unmapped file lib/x.py"),
        "{err}"
    );
    assert!(!err.contains(&p.root.display().to_string()), "{err}");

    let t = tests(&p, &suite(&format!("echo app.tests.T; {why}"))).unwrap();
    let r = changed(&t).unwrap();
    assert_eq!(r.labels, ["app.tests.T"]);
    let warning = r.warning.clone().unwrap();
    assert!(warning.contains("unmapped file lib/x.py"), "{warning}");
    assert_eq!(
        t.last_run(LastArgs::default().with_suite("api")).unwrap(),
        r
    );

    let t = tests(&p, &suite("exit 3")).unwrap();
    assert!(changed(&t).unwrap_err().contains("no reason given"));
    let t = tests(&p, &suite("true")).unwrap();
    let r = changed(&t).unwrap();
    assert_eq!((r.status, r.warning), (Status::NoTests, None));
}

#[cfg(unix)] // runs `sh` fixtures and Unix paths
#[test]
fn cache_errors_hide_the_cache_path() {
    let p = project();
    std::fs::create_dir_all(p.cache.parent().unwrap()).unwrap();
    std::fs::write(&p.cache, "a file, not a directory").unwrap();
    let t = tests(&p, FAKE_DJANGO).unwrap();
    let err = block_on(t.run_suite(RunArgs {
        suite: Some("api".into()),
        ..RunArgs::default()
    }))
    .unwrap_err();
    assert!(err.starts_with("test cache"), "{err}");
    assert!(!err.contains(&p.cache.display().to_string()), "{err}");
}

#[cfg(unix)] // runs `sh` fixtures and Unix paths
#[test]
fn timeouts_errors_and_missing_programs() {
    let p = project();
    let t = tests(&p, FAKE_DJANGO).unwrap();
    let run = |suite: &str, timeout_sec| {
        block_on(t.run_suite(RunArgs {
            suite: Some(suite.into()),
            timeout_sec,
            ..RunArgs::default()
        }))
        .unwrap()
    };
    let slow = run("slow", Some(1));
    assert_eq!(slow.status, Status::Timeout, "{slow:?}");
    let broken = run("broken", None);
    assert_eq!(broken.status, Status::Error);
    assert!(broken.tail.unwrap().contains("error[E0425]"));
    let missing = run("missing", None);
    assert_eq!(missing.status, Status::Error);
    assert!(missing.message.unwrap().contains("not found in PATH"));
    let only = block_on(t.run_suite(RunArgs {
        suite: Some("broken".into()),
        only_failed: Some(true),
        ..RunArgs::default()
    }))
    .unwrap();
    assert_eq!(only.status, Status::NoTests);
}

/// A real `cargo test` on a two-test crate.
#[test]
fn real_cargo_project() {
    let p = project();
    let krate = p.root.join("krate");
    std::fs::create_dir_all(krate.join("src")).unwrap();
    std::fs::write(
        krate.join("Cargo.toml"),
        "[package]\nname = \"krate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        krate.join("src/lib.rs"),
        "#[test] fn good() {}\n#[test] fn bad() { assert_eq!(1, 2, \"one is not two\"); }\n",
    )
    .unwrap();
    let target = p.root.join("target-dir");
    let t = tests(
        &p,
        &format!(
            "[suites.rs]\nrunner = \"cargo\"\ndir = \"krate\"\ncommand = [\"cargo\", \"test\", \
             \"--offline\"]\nenv = {{ CARGO_TARGET_DIR = {target:?} }}\n"
        ),
    )
    .unwrap();
    let r = block_on(t.run_suite(RunArgs::default())).unwrap();
    assert_eq!(r.status, Status::Failed, "{r:?}");
    assert_eq!((r.counts.passed, r.counts.failed), (1, 1));
    assert_eq!(r.failures[0].id, "bad");
    assert_eq!(r.failures[0].file.as_deref(), Some("krate/src/lib.rs"));
    assert_eq!(r.failures[0].line, Some(2));
    assert!(r.failures[0].message.contains("one is not two"));
    let again = block_on(t.run_suite(RunArgs {
        only_failed: Some(true),
        ..RunArgs::default()
    }))
    .unwrap();
    assert_eq!(
        (again.counts.total, again.counts.failed),
        (1, 1),
        "{again:?}"
    );
}

impl LastArgs {
    #[cfg(unix)]
    fn with_suite(mut self, s: &str) -> Self {
        self.suite = Some(s.into());
        self
    }
}

/// Windows runners end lines with `\r\n`: every parser reads such output as it reads `\n`.
#[test]
fn crlf_output_parses_the_same() {
    // Fixtures may already be checked out with CRLF (git on Windows): start from LF.
    let crlf = |t: &str| t.replace("\r\n", "\n").replace('\n', "\r\n");
    for name in ["django.txt", "django_parallel.txt"] {
        let t = fixture(name);
        assert_eq!(
            parse::django::parse(&crlf(&t)),
            parse::django::parse(&t),
            "{name}"
        );
    }
    for name in ["pytest.txt", "pytest_collect.txt"] {
        let t = fixture(name);
        assert_eq!(
            parse::pytest::parse(&crlf(&t)),
            parse::pytest::parse(&t),
            "{name}"
        );
    }
    let t = fixture("cargo.txt");
    assert_eq!(parse::cargo::parse(&crlf(&t)), parse::cargo::parse(&t));
    // `\r\r\n`: text-mode output relayed through another text-mode stream
    let doubled = crlf(&t).replace("\r\n", "\r\r\n");
    assert_eq!(parse::cargo::parse(&doubled), parse::cargo::parse(&t));
    let dir = Path::new("/home/dev/web");
    let t = fixture("vitest.json");
    assert_eq!(
        parse::vitest::parse(&crlf(&t), dir),
        parse::vitest::parse(&t, dir)
    );
    // the report after console lines (the fallback that searches the text)
    let noisy = format!("some console line\n{t}\nmore\n");
    assert_eq!(
        parse::vitest::parse(&crlf(&noisy), dir),
        parse::vitest::parse(&t, dir)
    );
    for parsed in [
        parse::django::parse(&crlf(&fixture("django.txt"))),
        parse::pytest::parse(&crlf(&fixture("pytest.txt"))),
        parse::cargo::parse(&crlf(&fixture("cargo.txt"))),
    ] {
        let p = parsed.unwrap();
        assert_ne!(p.failures.len(), 0);
        for f in &p.failures {
            assert!(!f.id.contains('\r') && !f.message.contains('\r'), "{f:?}");
            assert!(
                f.frames.iter().all(|(file, _)| !file.contains('\r')),
                "{f:?}"
            );
        }
    }
}

/// Windows paths in tracebacks: drive letters, `\` and `file:///C:/`.
#[test]
fn windows_paths_in_frames() {
    // pytest: locations with a drive and `\`, matched to node ids written with `/`
    let mut text = String::new();
    for line in PYTEST_SAME_NAME.lines() {
        if line.starts_with("tests/") {
            text.push_str("C:\\p\\");
            text.push_str(&line.replace('/', "\\"));
        } else {
            text.push_str(line);
        }
        text.push('\n');
    }
    let p = parse::pytest::parse(&text).unwrap();
    let msgs: Vec<&str> = p.failures.iter().map(|f| f.message.as_str()).collect();
    assert_eq!(msgs, ["assert 1 == 2", "assert 0", "ValueError: bad"]);
    assert_eq!(
        p.failures[0].frames,
        [(r"C:\p\tests\a\test_m.py".to_owned(), 5)]
    );
    assert_eq!(
        p.failures[1].frames,
        [(r"C:\p\tests\b\test_m.py".to_owned(), 2)]
    );

    // cargo: `panicked at C:\...`
    let text = "running 1 test\ntest t ... FAILED\n\nfailures:\n\n---- t stdout ----\n\n\
                thread 't' panicked at C:\\w\\src\\lib.rs:3:5:\nboom\n\n\nfailures:\n    t\n\n\
                test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; \
                finished in 0.00s\n";
    let p = parse::cargo::parse(text).unwrap();
    assert_eq!(p.failures[0].frames, [(r"C:\w\src\lib.rs".to_owned(), 3)]);

    // vitest: `C:\`, `C:/`, `file:///C:/`, node_modules with either separator left out
    let stack = [
        "AssertionError: expected 1 to be 2",
        "    at C:\\w\\node_modules\\vitest\\x.js:1:1",
        "    at C:/w/node_modules/chai/y.js:2:2",
        "    at file:///C:/w/src/util.ts:5:1",
        "    at C:/w/src/b.ts:6:2",
        "    at f (C:\\w\\src\\a.test.ts:4:9)",
    ]
    .join("\n");
    let report = serde_json::json!({
        "numTotalTests": 1,
        "testResults": [{
            "name": "C:/w/src/a.test.ts",
            "status": "failed",
            "assertionResults": [{
                "title": "t", "status": "failed", "failureMessages": [stack]
            }]
        }]
    });
    let p = parse::vitest::parse(&report.to_string(), Path::new(r"C:\w")).unwrap();
    let f = &p.failures[0];
    let files: Vec<&str> = f.frames.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        files,
        [
            r"C:\w\src\a.test.ts",
            "C:/w/src/b.ts",
            "C:/w/src/util.ts",
            "C:/w/node_modules/chai/y.js",
            r"C:\w\node_modules\vitest\x.js"
        ]
    );
    assert!(!f.detail.contains("node_modules"), "{}", f.detail);
    assert!(f.detail.contains("a.test.ts:4:9"));
}

#[test]
fn batch_files_refuse_percent_and_quotes() {
    use crate::suite::check_batch_labels;
    let pattern = vec![
        "src/a.test.ts".to_owned(),
        "-t".into(),
        "^(?:100% done)$".into(),
    ];
    let err = check_batch_labels(Path::new(r"C:\n\vitest.CMD"), &pattern).unwrap_err();
    assert!(
        err.contains("vitest.CMD") && err.contains("`labels`"),
        "{err}"
    );
    let quoted = vec![r#"say "hi""#.to_owned()];
    assert!(check_batch_labels(Path::new("x.bat"), &quoted).is_err());
    assert!(check_batch_labels(Path::new("vitest.exe"), &pattern).is_ok());
    assert!(check_batch_labels(Path::new("vitest"), &pattern).is_ok());
    let plain = vec!["-t".to_owned(), "^(?:a b)$".into()];
    assert!(check_batch_labels(Path::new("vitest.cmd"), &plain).is_ok());
}
