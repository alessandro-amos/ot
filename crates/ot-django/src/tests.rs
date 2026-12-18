use std::path::Path;

use super::*;

fn fixture() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dump.txt");
    std::fs::read_to_string(path).unwrap()
}

fn write(dir: &Path, rel: &str, text: &str) -> PathBuf {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, text).unwrap();
    p
}

const MANAGE: &str =
    "import os\nos.environ.setdefault(\"DJANGO_SETTINGS_MODULE\", \"config.settings\")\n";

#[test]
fn parses_a_real_dump() {
    let doc = dump::parse(&fixture()).unwrap();
    assert_eq!(doc.settings_module.as_deref(), Some("config.settings"));
    let models = doc.models.get("models").unwrap();
    let perm = &models["auth.Permission"];
    assert_eq!(perm.table, "auth_permission");
    let ct = perm
        .fields
        .iter()
        .find(|f| f.name == "content_type")
        .unwrap();
    assert_eq!(ct.to.as_deref(), Some("contenttypes.ContentType"));
    assert_eq!(ct.on_delete.as_deref(), Some("CASCADE"));
    assert!(ct.index);
    assert!(models.values().any(|m| m.constraints.is_some()));
    assert!(models.values().any(|m| m.reverse.is_some()));
    let settings = doc.settings.get("settings").unwrap();
    assert_eq!(settings["SECRET_KEY"], "***");
    assert_eq!(settings["DATABASES"]["default"]["OPTIONS"], "…");
    let mig = doc.migrations.get("migrations").unwrap();
    assert_eq!(mig.unapplied.as_deref(), Some(&[][..]));
    assert!(!mig.leaf.is_empty());
    assert!(!doc.urls.get("urls").unwrap().is_empty());
    assert!(!doc.commands.get("commands").unwrap().is_empty());
}

#[test]
fn failed_sections_and_setup() {
    let doc = format!(
        "{}{}",
        dump::MARK,
        r#"{"django":"5","python":"3","settings_module":null,"installed_apps":[],
        "models":{"error":"E: x","trace":"t"},"urls":{"pattern":1},"migrations":{"skipped":true},
        "settings":{},"commands":{"error":"app","trace":"other"}}"#
    );
    let doc = dump::parse(&doc).unwrap();
    assert_eq!(doc.models.get("models").unwrap_err(), "models: E: x");
    assert!(
        doc.urls
            .get("urls")
            .unwrap_err()
            .contains("unexpected shape")
    );
    assert!(doc.migrations.get("migrations").is_ok());
    assert!(doc.commands.get("commands").is_err());
    let setup = format!(
        "{}{}",
        dump::MARK,
        r#"{"error":"ImproperlyConfigured: x","trace":"T"}"#
    );
    assert_eq!(
        dump::parse(&setup).unwrap_err(),
        "django.setup failed: ImproperlyConfigured: x\nT"
    );
    assert!(dump::parse("no marker").is_err());
}

#[test]
fn brief_models_keep_name_type_to() {
    let doc = dump::parse(&fixture()).unwrap();
    let group = &doc.models.get("models").unwrap()["auth.Group"];
    let brief = group.brief();
    assert_eq!(brief.class, None);
    let json = serde_json::to_value(&brief.fields[2]).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"name": "permissions", "type": "ManyToManyField", "to": "auth.Permission"})
    );
}

#[test]
fn globs_like_fnmatchcase() {
    let g = glob::compile("AUTH*").unwrap();
    assert!(g.is_match("AUTH_USER_MODEL"));
    assert!(!g.is_match("auth_user_model"));
    assert!(!g.is_match("X_AUTH"));
    assert!(glob::compile("a?c").unwrap().is_match("abc"));
    assert!(glob::compile("[!x]b").unwrap().is_match("ab"));
    assert!(!glob::compile("[!x]b").unwrap().is_match("xb"));
    assert!(glob::compile("[ab]").unwrap().is_match("b"));
    assert!(glob::compile("a[").unwrap().is_match("a["));
    assert!(glob::compile("a.b").unwrap().is_match("a.b"));
    assert!(!glob::compile("a.b").unwrap().is_match("axb"));
}

#[test]
fn model_names_match_like_the_python_server() {
    let doc = dump::parse(&fixture()).unwrap();
    let models = doc.models.get("models").unwrap();
    let perm = &models["auth.Permission"];
    let hit = |p: &str| {
        NameMatcher::new(p)
            .unwrap()
            .matches("auth.Permission", perm)
    };
    assert!(hit("Permission"));
    assert!(hit("permission"));
    assert!(hit("AUTH.permission"));
    assert!(hit("auth_permission"));
    assert!(hit("django.contrib.auth.models.Permission"));
    assert!(hit("auth.*"));
    assert!(hit("Perm*"));
    assert!(hit("auth_*"));
    assert!(!hit("perm*"));
    assert!(!hit("Group"));
}

fn project_tree() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = ot_core::sys::canonicalize(tmp.path()).unwrap();
    write(&root, "api/manage.py", MANAGE);
    write(&root, "web/api/manage.py", "");
    write(&root, ".hidden/x/manage.py", "");
    write(&root, "node_modules/y/manage.py", "");
    write(&root, "a/b/c/d/e/manage.py", "");
    write(&root, "a/b/c/d/manage.py", "");
    (tmp, root)
}

#[test]
fn discovery_names_and_depth() {
    let (_tmp, root) = project_tree();
    let mut found = BTreeMap::new();
    project::discover(&root, &BTreeSet::new(), &mut found);
    let names: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(names, ["api", "d", "web-api"]);
    assert_eq!(found["api"].settings.as_deref(), Some("config.settings"));
    assert_eq!(found["web-api"].settings, None);
    let skip = BTreeSet::from(["web".to_owned()]);
    let mut found = BTreeMap::new();
    project::discover(&root, &skip, &mut found);
    assert!(!found.contains_key("web-api"));
}

#[cfg(unix)] // runs `sh` fixtures and Unix paths
#[test]
fn interpreter_choice() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = ot_core::sys::canonicalize(tmp.path()).unwrap();
    let mut p = Project::new("p".into(), dir.clone());
    assert_eq!(p.interpreter(Some("3.13")), ["python3"]);
    write(&dir, "pyproject.toml", "");
    let d = dir.to_string_lossy().into_owned();
    assert_eq!(
        p.interpreter(Some("3.13")),
        [
            "uv",
            "run",
            "--quiet",
            "--project",
            &d,
            "--python",
            "3.13",
            "python"
        ]
    );
    assert_eq!(p.interpreter(None).len(), 6);
    write(&dir, ".venv/bin/python", "");
    assert_eq!(p.interpreter(None), [format!("{d}/.venv/bin/python")]);
    p.python = Some(vec!["bin/py".into(), "-X".into()]);
    assert_eq!(p.interpreter(None), [format!("{d}/bin/py"), "-X".into()]);
    p.python = Some(vec!["python3.12".into()]);
    assert_eq!(p.interpreter(None), ["python3.12"]);
}

#[test]
fn fingerprint_follows_py_and_env_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = ot_core::sys::canonicalize(tmp.path()).unwrap();
    write(&dir, "app/models.py", "");
    write(&dir, "node_modules/x.py", "");
    write(&dir, ".git/hooks/x.py", "");
    write(&dir, "README.md", "");
    let none = BTreeSet::new();
    let a = project::fingerprint(&dir, &none);
    assert_eq!(a.1, 1);
    write(&dir, "app/views.py", "");
    write(&dir, "app/.env", "");
    assert_eq!(project::fingerprint(&dir, &none).1, 3);
    let skip = BTreeSet::from(["app".to_owned()]);
    assert_eq!(project::fingerprint(&dir, &skip).1, 0);
}

#[test]
fn script_is_installed_once_by_content() {
    let tmp = tempfile::tempdir().unwrap();
    let a = project::install_script(tmp.path()).unwrap();
    let b = project::install_script(tmp.path()).unwrap();
    assert_eq!(a, b);
    assert_eq!(std::fs::read_to_string(&a).unwrap(), DUMP_SCRIPT);
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[test]
fn lexical_join() {
    let base = Path::new("/r/p/q");
    assert_eq!(
        project::join_lexical(base, "../../x/y.py"),
        Path::new("/r/x/y.py")
    );
    assert_eq!(
        project::join_lexical(base, "./a.py"),
        Path::new("/r/p/q/a.py")
    );
    assert_eq!(
        project::join_lexical(base, "/abs/b.py"),
        Path::new("/abs/b.py")
    );
}

#[test]
fn options() {
    let tmp = tempfile::tempdir().unwrap();
    let root = Root::new(tmp.path()).unwrap();
    let ok: Options = r#"
        uv_python = "3.13"
        discover = ["backend"]
        skip_dirs = ["generated"]
        [projects.api]
        path = "backend"
        settings = "config.settings"
        python = ".venv/bin/python -X dev"
    "#
    .parse()
    .unwrap();
    let django = Django::new(root.clone(), &ok).unwrap();
    let spec = &django.config.projects[0].1;
    assert_eq!(
        spec.python.as_deref().unwrap(),
        [".venv/bin/python", "-X", "dev"]
    );
    assert_eq!(spec.path, root.path().join("backend"));
    for bad in [
        "discover = [\"..\"]",
        "[projects.a]\npath = \"../elsewhere\"",
        "[projects.a]\npath = \"/tmp\"",
        "[projects.a]\npython = \"/tmp/py\"",
        "[projects.a]\npath = \"x\"\npython = [\"../../py\"]",
        "uv_python = 3",
        "discover = \"x\"",
        "nope = 1",
        "[projects.a]\npython = 1",
        "[projects.a]\npaht = \"x\"",
    ] {
        let opts: Options = bad.parse().unwrap();
        assert!(Django::new(root.clone(), &opts).is_err(), "{bad}");
    }
}

#[cfg(unix)]
/// A Django tree whose "interpreter" is a shell script printing a canned document, so loading,
/// caching and the tools run end to end without Django.
fn fake_project(doc: &str) -> (tempfile::TempDir, Django) {
    let tmp = tempfile::tempdir().unwrap();
    let root = ot_core::sys::canonicalize(tmp.path()).unwrap();
    write(&root, "shop/manage.py", MANAGE);
    write(&root, "shop/app/models.py", "");
    write(&root, "shop/doc.json", doc);
    let fake = write(
        &root,
        "fake-python",
        "echo run >> runs.log\necho noise\nprintf '%s' '<<<OT-DJANGO>>>'\ncat doc.json\n",
    );
    write(&root, "other/manage.py", "");
    let opts: Options = format!(
        "[projects.shop]\npath = \"shop\"\npython = [\"sh\", \"{}\"]\n[projects.broken]\npath = \"other\"\npython = [\"sh\", \"-c\", \"echo bad >&2; exit 2\"]\n",
        fake.display()
    )
    .parse()
    .unwrap();
    let mut django = Django::new(Root::new(&root).unwrap(), &opts).unwrap();
    django.script_dir = Some(root.join("cache"));
    (tmp, django)
}

#[cfg(unix)]
fn target(project: &str) -> Target {
    Target {
        project: Some(OneOrMany::One(project.into())),
        ..Target::default()
    }
}

#[cfg(unix)] // runs `sh` fixtures and Unix paths
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn tools_end_to_end_with_cache() {
    let json = fixture().rsplit_once(dump::MARK).unwrap().1.to_owned();
    let (tmp, django) = fake_project(&json);
    let runs = || {
        std::fs::read_to_string(tmp.path().join("shop/runs.log"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let projects = django.list_projects(ProjectsArgs::default()).await.unwrap();
    let names: Vec<_> = projects
        .items
        .iter()
        .map(|p| (&*p.name, &*p.path))
        .collect();
    assert_eq!(names, [("broken", "other"), ("shop", "shop")]);
    assert!(!projects.items[1].loaded);

    let models = django
        .list_models(ModelsArgs {
            target: target("shop"),
            names: Some(OneOrMany::Many(vec!["Permission".into(), "Nope".into()])),
            ..ModelsArgs::default()
        })
        .await
        .unwrap();
    assert_eq!(models.items[0].project, "shop");
    let perm = &models.items[0].models[0];
    assert_eq!(perm.label, "auth.Permission");
    assert!(perm.class.is_some(), "names imply full detail");
    assert!(perm.location.as_deref().unwrap().starts_with("shop/"));
    assert_eq!(
        models.errors.as_deref().unwrap(),
        ["shop: no model matches Nope"]
    );
    assert_eq!(runs(), 1);

    let settings = django
        .list_settings(SettingsArgs {
            target: target("shop"),
            keys: Some(OneOrMany::One("SECRET*".into())),
            ..SettingsArgs::default()
        })
        .await
        .unwrap();
    let s = &settings.items[0].settings[0];
    assert_eq!(
        (s.name.as_str(), s.value.clone()),
        ("SECRET_KEY", Some("***".into()))
    );
    assert_eq!(runs(), 1, "cached while no .py changed");

    std::thread::sleep(std::time::Duration::from_millis(20));
    write(tmp.path(), "shop/app/views.py", "");
    let urls = django
        .list_urls(MatchArgs {
            target: target("shop"),
            pattern: Some("ADMIN".into()),
            ..MatchArgs::default()
        })
        .await
        .unwrap();
    assert!(
        urls.items[0]
            .urls
            .iter()
            .any(|u| u.pattern.contains("admin"))
    );
    assert_eq!(runs(), 2, "a new .py invalidates");

    let refreshed = TargetArgs {
        target: Target {
            refresh: Some(true),
            ..target("shop")
        },
        page: PageArgs::default(),
    };
    let overview = django.list_overview(refreshed).await.unwrap();
    assert_eq!(runs(), 3, "refresh re-runs");
    let o = &overview.items[0];
    assert_eq!(o.settings.as_deref(), Some("config.settings"));
    assert!(o.urls.unwrap() > 0);
    assert_eq!(o.unapplied_migrations, Some(0));

    let both = TargetArgs {
        target: target("*"),
        page: PageArgs::default(),
    };
    let migrations = django.list_migrations(both).await.unwrap();
    assert_eq!(migrations.items.len(), 1);
    assert_eq!(migrations.items[0].project, "shop");
    let err = &migrations.errors.as_deref().unwrap()[0];
    assert!(
        err.starts_with("broken: introspection failed (exit status: 2)"),
        "{err}"
    );
    assert!(err.ends_with("bad"), "{err}");

    let only_broken = TargetArgs {
        target: target("broken"),
        page: PageArgs::default(),
    };
    assert!(
        django
            .list_commands(MatchArgs {
                target: only_broken.target,
                ..MatchArgs::default()
            })
            .await
            .is_err()
    );
    let projects = django.list_projects(ProjectsArgs::default()).await.unwrap();
    assert!(projects.items[1].loaded);
}

#[cfg(unix)] // runs `sh` fixtures and Unix paths
#[tokio::test]
async fn project_selection_errors() {
    let (_tmp, django) = fake_project("{}");
    let none = django
        .list_overview(TargetArgs::default())
        .await
        .unwrap_err();
    assert_eq!(none, "pass `project`: one of broken, shop or '*'");
    let unknown = django
        .list_overview(TargetArgs {
            target: target("nope"),
            page: PageArgs::default(),
        })
        .await
        .unwrap_err();
    assert_eq!(unknown, "unknown project(s) nope; known: broken, shop");
    let outside = django
        .list_projects(ProjectsArgs {
            root: Some("..".into()),
            ..ProjectsArgs::default()
        })
        .await
        .unwrap_err();
    assert!(outside.contains("outside the project"), "{outside}");
    let worktree = django
        .list_projects(ProjectsArgs {
            root: Some("other".into()),
            ..ProjectsArgs::default()
        })
        .await
        .unwrap();
    assert_eq!(worktree.items[0].name, "other");
}

#[test]
fn grouping_keeps_item_counts() {
    let page = Page {
        total: 5,
        items: vec![
            ("a".to_owned(), 1),
            ("a".to_owned(), 2),
            ("b".to_owned(), 3),
        ],
        next: Some(3),
        errors: None,
    };
    let grouped = group(page, |p, v| (p, v));
    assert_eq!(
        grouped.items,
        [("a".to_owned(), vec![1, 2]), ("b".to_owned(), vec![3])]
    );
    assert_eq!((grouped.total, grouped.next), (5, Some(3)));
}

#[test]
fn python_option_inside_root_or_bare_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = Root::new(tmp.path()).unwrap();
    for ok in [
        "[projects.a]\npath = \"x\"\npython = \".venv/bin/python\"",
        "[projects.a]\npython = \"python3.12 -X dev\"",
        "[projects.a]\npath = \"x/y\"\npython = [\"../bin/py\"]",
    ] {
        let opts: Options = ok.parse().unwrap();
        assert!(Django::new(root.clone(), &opts).is_ok(), "{ok}");
    }
    let opts: Options = "[projects.a]\npython = \"/usr/bin/python3\""
        .parse()
        .unwrap();
    let err = Django::new(root, &opts).err().unwrap();
    assert_eq!(
        err,
        "`projects.a.python` must be inside the project: /usr/bin/python3"
    );
}

#[cfg(unix)] // runs `sh` fixtures and Unix paths
#[tokio::test]
async fn root_argument_must_stay_inside() {
    let (_tmp, django) = fake_project("{}");
    for root in ["..", "/tmp", "shop/../.."] {
        let err = django
            .list_projects(ProjectsArgs {
                root: Some(root.into()),
                ..ProjectsArgs::default()
            })
            .await
            .unwrap_err();
        assert!(err.contains("outside the project"), "{root}: {err}");
    }
}

/// The embedded script's masking, run in a real `python3` (skipped when there is none).
#[test]
fn script_masks_nested_settings_and_url_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let script = project::install_script(tmp.path()).unwrap();
    let code = r#"
import importlib.util, json, sys
spec = importlib.util.spec_from_file_location("d", sys.argv[1])
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
class Opaque:
    def __repr__(self): return "Opaque(redis://:FAKE@h)"
print(json.dumps({
  "caches": m.safe_repr("CACHES", {"default": {"LOCATION": "redis://:FAKE@h:6379/1",
      "OPTIONS": {"PASSWORD": "FAKE", "list": [{"token": "FAKE"}, "amqp://u:FAKE@q", ("t", "https://FAKE@x")]}}}),
  "databases_like": m.safe_repr("DBS", {"default": {"OPTIONS": {"PASSWORD": "FAKE"}, "HOST": "h"}}),
  "opaque": m.safe_repr("BROKER", Opaque()),
  "long": m.safe_repr("BIG", {"u": "x" * 395 + " redis://:FAKE@h"}),
  "secret": m.safe_repr("SECRET_KEY", "FAKE"),
  "empty": m.safe_repr("API_TOKEN", ""),
  "plain": m.safe_repr("TIME_ZONE", "UTC"),
  "pt": {k: m.safe_repr(k, "FAKE") for k in ("CONVERSAS_HELPDESK_SEGREDO", "SENHA_BANCO", "CHAVE_API", "senha_pwd")},
  "custom": m.safe_repr("SLACK_HOOK", "FAKE"),
  "nested_pt": m.safe_repr("INTEGRACOES", {"erp": {"senha": "FAKE", "usuario": "u"}}),
}))
"#;
    let names = SecretNames::new(&["*_HOOK"]).unwrap();
    let Some(python) = python() else {
        eprintln!("python not found: skipped");
        return;
    };
    let Ok(out) = std::process::Command::new(python)
        .args(["-I", "-c", code])
        .arg(&script)
        .env(
            "OT_SECRET_NAMES",
            serde_json::to_string(names.sources()).unwrap(),
        )
        .output()
    else {
        eprintln!("python3 not found: skipped");
        return;
    };
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains("FAKE"), "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["caches"]["default"]["LOCATION"], "redis://:***@h:6379/1");
    assert_eq!(
        v["caches"]["default"]["OPTIONS"]["list"][2][1],
        "https://***@x"
    );
    assert_eq!(v["databases_like"]["default"]["OPTIONS"]["PASSWORD"], "***");
    assert_eq!(v["opaque"], "Opaque(redis://:***@h)");
    assert_eq!(
        (v["secret"].as_str(), v["empty"].as_str()),
        (Some("***"), Some(""))
    );
    assert_eq!(v["plain"], "UTC");
    assert_eq!(v["nested_pt"]["erp"]["usuario"], "u");
    let fail_closed = std::process::Command::new(python)
        .args(["-I", "-c", code])
        .arg(&script)
        .env_remove("OT_SECRET_NAMES")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&fail_closed.stdout).unwrap();
    assert_eq!(v["plain"], "***", "without ot's list every value is masked");
}

#[test]
fn secret_patterns_option() {
    let tmp = tempfile::tempdir().unwrap();
    let root = Root::new(tmp.path()).unwrap();
    let opts: Options = "secret_patterns = [\"*_HOOK\", \"^ERP_\"]".parse().unwrap();
    let django = Django::new(root.clone(), &opts).unwrap();
    let names: Vec<String> = serde_json::from_str(&django.config.secret_names).unwrap();
    assert_eq!(names[names.len() - 2..], ["^.*_HOOK$", "^ERP_"]);
    assert!(names.iter().any(|n| n == "SEGREDO"));
    for bad in ["secret_patterns = \"x\"", "secret_patterns = [\"(\"]"] {
        let opts: Options = bad.parse().unwrap();
        assert!(Django::new(root.clone(), &opts).is_err(), "{bad}");
    }
}

/// A working Python: `python` on Windows (`python3` there may be the Microsoft Store stub, which
/// exits 9009), `python3` elsewhere; `None` when `--version` fails.
fn python() -> Option<&'static str> {
    let name = if cfg!(windows) { "python" } else { "python3" };
    std::process::Command::new(name)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
        .then_some(name)
}

#[test]
fn introspection_env_and_names() {
    assert!(crate::project::PYTHON_ENV.contains(&("PYTHONUTF8", "1")));
    let script = include_str!("django_dump.py");
    assert!(script.contains("OT_SKIP_MIGRATIONS"));
    assert!(!script.contains("CMT_"));
}
