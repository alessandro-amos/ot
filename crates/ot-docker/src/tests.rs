use std::path::{Path, PathBuf};

use super::*;

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn masker() -> Masker {
    Masker::new::<&str>(&[]).unwrap()
}

#[test]
fn secret_keys_and_url_passwords_are_masked() {
    let env = [
        "POSTGRES_PASSWORD=hunter2",
        "DATABASE_URL=postgres://u:s3cret@db:5432/x",
        "LANG=C",
        "API_TOKEN=",
        "PATH=/bin",
        "BARE",
    ];
    let m = masker();
    let Some(Env::Values(v)) = m.env(env.iter().map(|e| mask::split_pair(e)), EnvMode::Masked)
    else {
        panic!("values expected");
    };
    assert_eq!(v["POSTGRES_PASSWORD"], "***");
    assert_eq!(v["DATABASE_URL"], "postgres://u:***@db:5432/x");
    assert_eq!(v["LANG"], "C");
    assert_eq!(v["API_TOKEN"], "");
    assert_eq!(v["BARE"], "");
    let Some(Env::Keys(k)) = m.env(env.iter().map(|e| mask::split_pair(e)), EnvMode::Keys) else {
        panic!("keys expected");
    };
    assert_eq!(
        k,
        [
            "API_TOKEN",
            "BARE",
            "DATABASE_URL",
            "LANG",
            "PATH",
            "POSTGRES_PASSWORD"
        ]
    );
    assert_eq!(
        m.env(env.iter().map(|e| mask::split_pair(e)), EnvMode::None),
        None
    );
}

#[test]
fn portuguese_and_glob_secret_names() {
    let m = Masker::new(&["*_HOOK"]).unwrap();
    for key in [
        "CONVERSAS_HELPDESK_SEGREDO",
        "SENHA_BANCO",
        "CHAVE_API",
        "DB_PWD",
        "SLACK_HOOK",
        "SESSION_ID",
    ] {
        assert_eq!(m.value(key, "v"), "***", "{key}");
    }
    assert_eq!(m.value("SLACK_HOOK_NAME", "v"), "v");
    assert_eq!(m.value("TIME_ZONE", "v"), "v");
}

#[test]
fn extra_secret_patterns() {
    let m = Masker::new(&["^STRIPE_"]).unwrap();
    assert_eq!(m.value("stripe_live", "sk"), "***");
    assert_eq!(
        m.value("OTHER", "a://x:y@h b://p:q@r"),
        "a://x:***@h b://p:***@r"
    );
    assert!(Masker::new(&["("]).is_err());
}

#[test]
fn ps_rows() {
    let rows = json_lines(&fixture("ps.jsonl")).unwrap();
    let ps: Vec<Container> = rows.iter().map(Container::from_ps).collect();
    assert_eq!(ps.len(), 3);
    let db = ps.iter().find(|c| c.name == "shop-db").unwrap();
    assert_eq!(db.image, "postgres:17-alpine");
    assert_eq!(db.state, "running");
    assert_eq!(db.health.as_deref(), Some("healthy"));
    assert_eq!(db.project.as_deref(), Some("shop"));
    assert_eq!(db.service.as_deref(), Some("db"));
    assert_eq!(
        db.ports.as_deref(),
        Some("0.0.0.0:5433->5432/tcp, [::]:5433->5432/tcp")
    );
    let copy = ps.iter().find(|c| c.name == "shop-prodcopy").unwrap();
    assert_eq!(copy.health, None);
    assert_eq!(copy.project, None);
}

#[test]
fn ps_health_from_status_when_docker_has_no_field() {
    let row: Value = serde_json::json!({"Names": "a", "Status": "Up 2 minutes (health: starting)"});
    assert_eq!(Container::from_ps(&row).health, None);
    let row: Value = serde_json::json!({"Names": "a", "Status": "Up 2 minutes (unhealthy)"});
    assert_eq!(
        Container::from_ps(&row).health.as_deref(),
        Some("unhealthy")
    );
}

#[test]
fn inspect_compact() {
    let data: Vec<Value> = serde_json::from_str(&fixture("inspect.json")).unwrap();
    let all: Vec<Inspected> = data
        .iter()
        .map(|c| Inspected::from_inspect(c, &masker(), EnvMode::Masked))
        .collect();
    let db = &all[0];
    assert_eq!(db.name, "shop-db");
    assert_eq!(db.image, "postgres:17-alpine");
    assert_eq!(db.state, "running");
    assert_eq!(db.exit_code, None);
    assert_eq!(db.oom_killed, None);
    assert_eq!(db.restart_policy.as_deref(), Some("no"));
    let health = db.health.as_ref().unwrap();
    assert_eq!(health.status, "healthy");
    assert_eq!(
        health.last_output.as_deref(),
        Some("/run/postgresql:5432 - accepting connections")
    );
    assert_eq!(
        db.command.as_deref(),
        Some("docker-entrypoint.sh postgres -c max_connections=300")
    );
    assert_eq!(
        db.ports.as_ref().unwrap()["5432/tcp"],
        ["0.0.0.0:5433", ":::5433"]
    );
    assert_eq!(
        db.mounts.as_deref().unwrap(),
        ["/var/lib/docker/volumes/shop_shop-db-data/_data:/var/lib/postgresql/data"]
    );
    assert_eq!(db.networks.as_deref().unwrap(), ["shop_default"]);
    let compose = db.compose.as_ref().unwrap();
    assert_eq!(compose.service.as_deref(), Some("db"));
    let Some(Env::Values(env)) = &db.env else {
        panic!()
    };
    assert_eq!(env["POSTGRES_PASSWORD"], "***");
    assert_eq!(env["POSTGRES_USER"], "shop");
}

#[test]
fn inspect_stopped_container_keeps_exit_code() {
    let c = serde_json::json!({
        "Name": "/x",
        "State": {"Status": "exited", "ExitCode": 137, "OOMKilled": true, "Error": ""},
        "Mounts": [{"Name": "vol", "Destination": "/data", "RW": false}],
        "Config": {"Image": "i", "Cmd": "sleep 1"}
    });
    let x = Inspected::from_inspect(&c, &masker(), EnvMode::Keys);
    assert_eq!(x.exit_code, Some(137));
    assert_eq!(x.oom_killed, Some(true));
    assert_eq!(x.error, None);
    assert_eq!(x.mounts.unwrap(), ["vol:/data:ro"]);
    assert_eq!(x.command.as_deref(), Some("sleep 1"));
    assert_eq!(x.env, None);
}

#[test]
fn stats_rows() {
    let rows = json_lines(&fixture("stats.jsonl")).unwrap();
    let stats: Vec<Stat> = rows.iter().map(Stat::from_stats).collect();
    let db = stats.iter().find(|s| s.name == "shop-db").unwrap();
    assert!(db.cpu.is_some_and(|c| c >= 0.0));
    assert!(db.mem.contains(" / "));
    assert_eq!(db.pids, Some(11));
    let missing =
        Stat::from_stats(&serde_json::json!({"Name": "x", "CPUPerc": "--", "PIDs": "--"}));
    assert_eq!((missing.cpu, missing.pids), (None, None));
}

#[test]
fn compose_summary() {
    let cfg: Value = serde_json::from_str(&fixture("compose.json")).unwrap();
    let c = Compose::from_config(&cfg, &[], &masker(), EnvMode::Masked);
    assert_eq!(c.name.as_deref(), Some("shop"));
    assert_eq!(c.volumes.as_deref().unwrap(), ["shop-db-data"]);
    assert_eq!(c.networks.as_deref().unwrap(), ["default"]);
    let db = &c.services[0];
    assert_eq!(db.name, "db");
    assert_eq!(db.ports.as_deref().unwrap(), ["5433:5432"]);
    assert_eq!(
        db.volumes.as_deref().unwrap(),
        ["shop-db-data:/var/lib/postgresql/data"]
    );
    assert_eq!(
        db.healthcheck.as_deref(),
        Some("CMD-SHELL pg_isready -U shop -d shop")
    );
    assert_eq!(
        db.command.as_deref().unwrap(),
        ["postgres", "-c", "max_connections=300"]
    );
    let Some(Env::Values(env)) = &db.env else {
        panic!()
    };
    assert_eq!(env["POSTGRES_PASSWORD"], "***");
    let only = Compose::from_config(&cfg, &["web".into(), "db".into()], &masker(), EnvMode::None);
    assert_eq!(only.services.len(), 1);
    assert_eq!(only.missing.as_deref().unwrap(), ["web"]);
    assert_eq!(only.services[0].env, None);
}

#[test]
fn compose_build_and_null_env() {
    let cfg = serde_json::json!({"services": {"web": {
        "build": {"context": "/src"}, "environment": {"UNSET": null, "N": "1"},
        "depends_on": {"db": {"condition": "service_healthy"}},
        "ports": [{"target": 80}], "profiles": ["dev"], "command": "serve"
    }}});
    let c = Compose::from_config(&cfg, &[], &masker(), EnvMode::Masked);
    let web = &c.services[0];
    assert_eq!(web.build.as_deref(), Some("/src"));
    assert_eq!(web.depends_on.as_deref().unwrap(), ["db"]);
    assert_eq!(web.ports.as_deref().unwrap(), [":80"]);
    assert_eq!(web.command.as_deref().unwrap(), ["serve"]);
    let Some(Env::Values(env)) = &web.env else {
        panic!()
    };
    assert_eq!(env["UNSET"], "null");
}

const LOG: &str = "\x1b[32mINFO\x1b[0m started\n\
DEBUG noise\n\
ERROR boom\n\
Traceback (most recent call last):\n  File \"x.py\", line 1\n\
ValueError: bad\n\
plain line\n\
INFO again\n\
INFO again\n\
INFO again\n\
\n\
WARNING disk 91%\n";

#[test]
fn logs_strip_ansi_and_collapse() {
    let f = Filter {
        max_lines: 80,
        max_line_chars: 400,
        ..Filter::default()
    };
    let out = f.apply("c".into(), LOG);
    assert_eq!(out.read, 12);
    assert_eq!(out.matched, 11);
    assert_eq!(out.lines[0], "INFO started");
    assert_eq!(out.lines[7], "INFO again  [×3]");
    assert_eq!(out.lines.len(), 9);
}

#[test]
fn logs_level_keeps_continuations() {
    let f = Filter {
        level: Some(Level::Warn),
        ..Filter::default()
    };
    let out = f.apply("c".into(), LOG);
    assert_eq!(
        out.lines,
        [
            "ERROR boom",
            "Traceback (most recent call last):",
            "  File \"x.py\", line 1",
            "WARNING disk 91%"
        ]
    );
}

#[test]
fn logs_grep_max_lines_and_cut() {
    let f = Filter {
        grep: Some(regex("again|STARTED").unwrap()),
        max_lines: 1,
        max_line_chars: 4,
        ..Filter::default()
    };
    let out = f.apply("c".into(), LOG);
    assert_eq!(out.matched, 4);
    assert_eq!(out.lines, ["INFO…(+12)"]);
}

#[test]
fn level_names() {
    let l: Level = serde_json::from_str("\"warning\"").unwrap();
    assert_eq!(l, Level::Warn);
    let l: Level = serde_json::from_str("\"fatal\"").unwrap();
    assert_eq!(l, Level::Critical);
}

#[test]
fn options() {
    let root = Root::new(env!("CARGO_MANIFEST_DIR")).unwrap();
    let opts: Options = "secret_patterns = [\"^X_\"]".parse().unwrap();
    assert!(Docker::new(root.clone(), &opts).is_ok());
    let opts: Options = "secrets = 1".parse().unwrap();
    assert!(Docker::new(root.clone(), &opts).is_err());
    let opts: Options = "secret_patterns = \"x\"".parse().unwrap();
    assert!(Docker::new(root, &opts).is_err());
}

#[test]
fn names_are_required() {
    assert!(names(OneOrMany::Many(vec![])).is_err());
    assert!(names(OneOrMany::One(String::new())).is_err());
}

#[test]
fn url_credentials_any_shape() {
    let m = masker();
    let cases = [
        (
            "redis://:FAKE@localhost:6379/0",
            "redis://:***@localhost:6379/0",
        ),
        ("postgres://u:p/w#x@db/app", "postgres://u:***@db/app"),
        ("amqp://u:p@ss@mq", "amqp://u:***@mq"),
        ("https://ghp_token@github.com/x", "https://***@github.com/x"),
        (
            "see redis://:a@h and mysql://r:b@h2",
            "see redis://:***@h and mysql://r:***@h2",
        ),
        ("http://host:8080/path", "http://host:8080/path"),
        ("mailto:a@b", "mailto:a@b"),
    ];
    for (input, want) in cases {
        assert_eq!(m.value("CACHE_URL", input), want, "{input}");
    }
}

#[test]
fn inspect_and_compose_mask_urls_outside_env_too() {
    let c = serde_json::json!({
        "Name": "/x", "State": {"Status": "running"},
        "Config": {"Image": "i", "Cmd": ["--db", "redis://:FAKE@h"],
                   "Env": ["CACHE_URL=redis://:FAKE@localhost", "PASSWORD=FAKE"]}
    });
    let x = Inspected::from_inspect(&c, &masker(), EnvMode::Masked);
    let json = serde_json::to_string(&x).unwrap();
    assert!(!json.contains("FAKE"), "{json}");
    let cfg = serde_json::json!({"services": {"x": {
        "environment": {"CACHE_URL": "redis://:FAKE@localhost"},
        "command": ["--db", "redis://:FAKE@h"],
        "healthcheck": {"test": ["CMD", "check", "redis://:FAKE@h"]}
    }}});
    let c = Compose::from_config(&cfg, &[], &masker(), EnvMode::Masked);
    let json = serde_json::to_string(&c).unwrap();
    assert!(!json.contains("FAKE"), "{json}");
}

fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let base = ot_core::sys::canonicalize(tmp.path()).unwrap();
    for (rel, text) in files {
        let p = base.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    (tmp, base)
}

#[test]
fn compose_never_searches_above_the_given_dir() {
    let (_tmp, base) = tree(&[
        ("compose.yaml", "services:\n  outside:\n    image: x\n"),
        ("nested/app.py", ""),
    ]);
    let root = Root::new(base.join("nested")).unwrap();
    let err = files::plan(&root, root.path()).unwrap_err();
    assert!(
        err.starts_with("no compose file in . (compose.yaml"),
        "{err}"
    );
    let err = files::plan(&root, &root.resolve(Some("../compose.yaml"))).unwrap_err();
    assert!(err.contains("outside the project"), "{err}");
}

#[test]
fn compose_files_are_explicit() {
    let (_tmp, base) = tree(&[
        ("docker-compose.yml", "services:\n  a:\n    image: x\n"),
        (
            "docker-compose.override.yaml",
            "services:\n  a:\n    image: y\n",
        ),
    ]);
    let root = Root::new(&base).unwrap();
    let plan = files::plan(&root, root.path()).unwrap();
    assert_eq!(
        plan.files,
        [
            base.join("docker-compose.yml"),
            base.join("docker-compose.override.yaml")
        ]
    );
    let args: Vec<String> = plan
        .args()
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args[..3],
        ["compose", "--project-directory", &*base.to_string_lossy()]
    );
    assert!(!args.contains(&"--no-env-resolution".to_owned()));
    assert_eq!(plan.errors, Vec::<String>::new());
}

#[test]
fn compose_refuses_includes_and_extends_outside_or_withheld() {
    let (_tmp, base) = tree(&[
        ("other/c.yaml", "services:\n  o:\n    image: x\n"),
        (
            "p/compose.yaml",
            "include:\n  - ../other/c.yaml\nservices: {}\n",
        ),
        (
            "q/compose.yaml",
            "services:\n  a:\n    extends:\n      file: ../other/c.yaml\n      service: o\n",
        ),
        (
            "r/compose.yaml",
            "include:\n  - path: [inner.yaml]\n    env_file: .env\n",
        ),
        ("r/inner.yaml", "services: {}\n"),
        ("r/.env", "S=1\n"),
        ("s/compose.yaml", "include: [inner.yaml]\n"),
        (
            "s/inner.yaml",
            "services:\n  a:\n    extends: {file: ../../x.yaml, service: b}\n",
        ),
    ]);
    for dir in ["p", "q"] {
        let root = Root::new(base.join(dir)).unwrap();
        let err = files::plan(&root, root.path()).unwrap_err();
        assert!(err.contains("outside the project"), "{dir}: {err}");
    }
    let root = Root::new(base.join("r")).unwrap();
    let err = files::plan(&root, root.path()).unwrap_err();
    assert!(err.contains("withheld"), "{err}");
    let root = Root::new(base.join("s")).unwrap();
    let err = files::plan(&root, root.path()).unwrap_err();
    assert!(err.starts_with("extends refused"), "{err}");
}

#[test]
fn compose_withheld_env_files_are_left_out() {
    let (_tmp, base) = tree(&[
        (
            "compose.yaml",
            "services:\n  a:\n    image: x\n    env_file: [.env, ok.env, {path: missing.env, required: false}]\n",
        ),
        (".env", "SECRET=FAKE\n"),
        ("ok.env", "A=1\n"),
    ]);
    let root = Root::new(&base).unwrap();
    let plan = files::plan(&root, root.path()).unwrap();
    assert!(plan.skip_dotenv && plan.skip_env_files);
    let args: Vec<String> = plan
        .args()
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(args.windows(2).any(|w| w == ["--env-file", "/dev/null"]));
    assert_eq!(args.last().unwrap(), "--no-env-resolution");
    assert_eq!(plan.errors.len(), 3, "{:?}", plan.errors);
    assert!(
        plan.errors[1].starts_with("service a: env_file contents withheld"),
        "{:?}",
        plan.errors
    );
    let open = root.clone().with_deny(&[] as &[&str]).unwrap();
    let plan = files::plan(&open, open.path()).unwrap();
    assert!(!plan.skip_dotenv && !plan.skip_env_files && plan.errors.is_empty());
}
