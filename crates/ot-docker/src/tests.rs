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

#[tokio::test]
async fn merged_run_keeps_stream_order() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "echo 1; echo 2 >&2; echo 3; echo 4 >&2"]);
    let out = run::run_merged(cmd, QUICK).await.unwrap();
    assert_eq!(out.stdout, "1\n2\n3\n4\n");
}

#[tokio::test]
async fn run_fails_fast_on_cap_and_timeout() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "yes"]);
    let cap = Limits {
        timeout: Duration::from_secs(10),
        cap: 1024,
    };
    assert!(
        run::run(cmd, cap)
            .await
            .unwrap_err()
            .contains("output passed")
    );
    let mut cmd = Command::new("sleep");
    cmd.arg("5");
    let quick = Limits {
        timeout: Duration::from_millis(100),
        cap: 1024,
    };
    assert!(
        run::run(cmd, quick)
            .await
            .unwrap_err()
            .contains("timed out")
    );
    let cmd = Command::new("ot-no-such-program");
    assert!(
        run::run(cmd, QUICK)
            .await
            .unwrap_err()
            .contains("not found")
    );
}

#[tokio::test]
async fn non_zero_exit_is_an_error() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "echo nope >&2; exit 3"]);
    assert_eq!(
        checked(run::run(cmd, QUICK).await.unwrap()).unwrap_err(),
        "nope"
    );
}
