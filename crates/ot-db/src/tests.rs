//! Tool-level tests: a throwaway SQLite file (the Python suite's `SqliteTests`), and read-only
//! checks against a local Postgres when `OT_DB_TEST_PG` names a connection TOML (skipped else).

use std::path::Path;

use rmcp::handler::server::wrapper::Parameters;
use serde_json::{Value, json};

use super::*;

trait ErrMsg {
    fn err_msg(self) -> String;
}

impl<T> ErrMsg for Result<T, String> {
    fn err_msg(self) -> String {
        match self {
            Ok(_) => panic!("expected an error"),
            Err(e) => e,
        }
    }
}

fn db_from(text: &str, dir: &Path) -> Db {
    let opts: toml::Table = text.parse().unwrap();
    let layer = ot_core::config::Layer {
        path: dir.join("config.toml"),
        trusted: true,
        extensions: std::collections::BTreeMap::new(),
    };
    let (settings, conns) = conn::load(&[(&layer, &opts)]).unwrap();
    let mut db = Db::new(settings, conns);
    db.audit_log = dir.join("state/db-audit.jsonl");
    db
}

fn shop(tier: &str) -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = rusqlite::Connection::open(dir.path().join("shop.db")).unwrap();
    db.execute_batch(
        "create table customer (id integer primary key, name text not null, tax_id text);
         create table orders (id integer primary key, customer_id integer references customer(id) on delete cascade,
                              total numeric, note text);
         create index orders_customer on orders(customer_id);
         insert into customer values (1, 'ACME', '00.000.000/0001-00'), (2, 'Beta', null);
         insert into orders values (1, 1, 10.5, 'a'), (2, 1, 20, 'b'), (3, 2, 7, null);",
    )
    .unwrap();
    drop(db);
    let cfg = format!(
        r#"tier = "{tier}"
        max_rows = 2
        [connections.shop]
        engine = "sqlite"
        path = "shop.db"
        description = "test shop"
        local = true
        [connections.shop-prod]
        engine = "sqlite"
        path = "shop.db"
        prod = true"#
    );
    let db = db_from(&cfg, dir.path());
    (dir, db)
}

fn q(conn: &str, sql: &str, params: Option<Vec<Value>>) -> Parameters<QueryArgs> {
    Parameters(QueryArgs {
        conn: conn.into(),
        sql: sql.into(),
        params,
        database: None,
        max_rows: None,
        timeout_sec: None,
    })
}

fn exec(conn: &str, sql: &str, params: Option<Vec<Value>>, dry_run: bool) -> Parameters<ExecArgs> {
    Parameters(ExecArgs {
        conn: conn.into(),
        sql: sql.into(),
        params,
        database: None,
        dry_run: Some(dry_run),
        allow_full_table: None,
        max_rows: None,
    })
}

fn list() -> Parameters<ListArgs> {
    Parameters(ListArgs {
        page: PageArgs::default(),
    })
}

fn tool_names(config_tier: &str) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, format!("[ext.db]\ntier = \"{config_tier}\"\n")).unwrap();
    let cfg = Config::load_from(Some(path), dir.path()).unwrap().unwrap();
    let ext = extension(&cfg).unwrap();
    let mut names: Vec<String> = ext.tools().iter().map(|t| t.name.to_string()).collect();
    names.sort();
    names
}

#[test]
fn write_tools_exist_from_unsafe_up_and_are_not_read_only() {
    let safe = tool_names("safe");
    assert!(!safe.contains(&"exec".to_owned()) && !safe.contains(&"batch".to_owned()));
    assert!(safe.contains(&"tunnel_close".to_owned()));
    let unsafe_ = tool_names("unsafe");
    assert!(unsafe_.contains(&"exec".to_owned()) && unsafe_.contains(&"batch".to_owned()));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[ext.db]\ntier = \"unsafe\"\n").unwrap();
    let cfg = Config::load_from(Some(path), dir.path()).unwrap().unwrap();
    for t in extension(&cfg).unwrap().tools() {
        let write = matches!(t.name.as_ref(), "exec" | "batch" | "tunnel_close");
        assert_eq!(!ot_core::is_read_only(&t), write, "{}", t.name);
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn catalog_and_query() {
    let (_dir, db) = shop("safe");
    let conns = db.connections(list()).await.unwrap().0.items;
    let tiers: Vec<_> = conns
        .iter()
        .map(|c| (c.name.as_str(), c.tier.as_deref().unwrap()))
        .collect();
    assert_eq!(tiers, [("shop", "safe"), ("shop-prod", "safe")]);

    let tables = db
        .tables(Parameters(TablesArgs {
            conn: "shop".into(),
            database: None,
            schema: None,
            like: None,
            page: PageArgs::default(),
        }))
        .await
        .unwrap()
        .0
        .items;
    let names: Vec<_> = tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["customer", "orders"]);

    let describe = |tables: OneOrMany, as_: Option<&str>| {
        db.describe(Parameters(DescribeArgs {
            conn: "shop".into(),
            tables,
            database: None,
            as_: as_.map(str::to_owned),
            comments: None,
            page: PageArgs::default(),
        }))
    };
    let desc = describe(
        OneOrMany::Many(vec!["orders".into(), "customer".into(), "nope".into()]),
        None,
    )
    .await
    .unwrap()
    .0
    .items;
    assert_eq!(
        desc[0].foreign_keys.as_ref().unwrap()[0].references,
        "customer(id)"
    );
    assert_eq!(
        desc[1].referenced_by.as_ref().unwrap()[0]
            .from_table
            .as_deref(),
        Some("orders")
    );
    assert_eq!(desc[2].missing, Some(true));
    let ts = describe(OneOrMany::One("orders".into()), Some("ts"))
        .await
        .unwrap()
        .0
        .items[0]
        .ts
        .clone()
        .unwrap();
    let lines: Vec<&str> = ts.lines().collect();
    assert_eq!(
        lines[1..4],
        [
            "  id?: number; // pk",
            "  customer_id?: number; // → customer(id)",
            "  total?: number; // numeric"
        ]
    );

    let found = db
        .find_columns(Parameters(FindArgs {
            conn: "shop".into(),
            pattern: "%tax%".into(),
            database: None,
            page: PageArgs::default(),
        }))
        .await
        .unwrap()
        .0
        .items;
    assert_eq!(found[0].column, "tax_id");

    let r = db
        .query(q(
            "shop",
            "select id, total from orders where total > ? order by id",
            Some(vec![json!(5)]),
        ))
        .await
        .unwrap()
        .0;
    assert_eq!(r.columns, ["id", "total"]);
    assert_eq!(
        r.rows,
        [vec![json!(1), json!(10.5)], vec![json!(2), json!(20)]]
    );
    assert_eq!(r.truncated, Some(true));

    assert!(
        db.query(q("shop", "delete from orders where id = 1", None))
            .await
            .is_err()
    );
    let err = db
        .query(q("shop", "select 1; select 2", None))
        .await
        .err_msg();
    assert!(err.contains("one statement per call"), "{err}");

    let plan = db
        .explain(Parameters(ExplainArgs {
            conn: "shop".into(),
            sql: "select * from orders where customer_id = 1".into(),
            database: None,
            analyze: None,
            params: None,
        }))
        .await
        .unwrap()
        .0;
    assert!(
        plan.plan.iter().any(|l| l.contains("orders_customer")),
        "{plan:?}"
    );
    let audit = std::fs::read_to_string(&db.audit_log).unwrap();
    assert!(
        audit.lines().count() == 2 && audit.contains("\"op\":\"explain\""),
        "{audit}"
    );
}

#[tokio::test]
async fn sqlite_reads_open_the_file_read_only() {
    let (_dir, db) = shop("safe");
    let c = db.conn("shop").unwrap().clone();
    let st = Stmt {
        sql: "delete from orders".into(),
        params: vec![],
    };
    let limits = db.limits(None, None);
    let err = db
        .transaction(&c, None, true, &[st], true, limits)
        .await
        .err_msg();
    assert!(err.contains("readonly"), "{err}");
}

#[tokio::test]
async fn unsafe_writes() {
    let (_dir, db) = shop("unsafe");
    let dry = db
        .exec(exec(
            "shop",
            "update orders set note = ? where customer_id = ?",
            Some(vec![json!("x"), json!(1)]),
            true,
        ))
        .await
        .unwrap()
        .0;
    assert_eq!((dry.result.rows_affected, dry.committed), (Some(2), false));
    let n = db
        .query(q(
            "shop",
            "select count(*) n from orders where note = 'x'",
            None,
        ))
        .await
        .unwrap()
        .0;
    assert_eq!(n.rows[0][0], json!(0));

    let err = db
        .exec(exec("shop", "delete from orders", None, false))
        .await
        .err_msg();
    assert!(err.contains("allow_full_table"), "{err}");
    let err = db
        .exec(exec("shop", "drop table orders", None, false))
        .await
        .err_msg();
    assert!(err.contains("needs tier = \"dangerously-unsafe\""), "{err}");
    let err = db
        .exec(exec(
            "shop-prod",
            "update orders set note='y' where id=1",
            None,
            false,
        ))
        .await
        .err_msg();
    assert!(err.contains("capped at safe"), "{err}");

    let batch = |stmts: Vec<StatementArg>| {
        db.batch(Parameters(BatchArgs {
            conn: "shop".into(),
            statements: stmts,
            database: None,
            dry_run: None,
            allow_full_table: None,
        }))
    };
    let res = batch(vec![
        StatementArg::Sql("insert into customer values (3, 'Gama', null)".into()),
        StatementArg::WithParams {
            sql: "insert into orders values (4, ?, 1, 'g')".into(),
            params: Some(vec![json!(3)]),
        },
    ])
    .await
    .unwrap()
    .0;
    assert!(res.committed);
    assert_eq!(res.results[1].last_insert_id, Some(json!(4)));
    let err = batch(vec![
        StatementArg::Sql("insert into customer values (9, 'X', null)".into()),
        StatementArg::Sql("insert into customer values (1, 'dup', null)".into()),
    ])
    .await
    .err_msg();
    assert!(err.starts_with("statement 2:"), "{err}");
    let n = db
        .query(q("shop", "select count(*) n from customer", None))
        .await
        .unwrap()
        .0;
    assert_eq!(n.rows[0][0], json!(3), "the failed batch rolled back");
}

#[tokio::test]
async fn dangerous_ddl() {
    let (_dir, db) = shop("dangerously-unsafe");
    db.exec(exec("shop", "create table t (a int)", None, false))
        .await
        .unwrap();
    let tables = db
        .tables(Parameters(TablesArgs {
            conn: "shop".into(),
            database: None,
            schema: None,
            like: Some("t".into()),
            page: PageArgs::default(),
        }))
        .await
        .unwrap()
        .0
        .items;
    assert_eq!(tables.len(), 1);
}

/// `OT_DB_TEST_PG` = a `[connections.pg]` TOML table body for a local Postgres (read-only
/// checks only), e.g. `host = "127.0.0.1"\nport = 5433\nuser = "u"\npassword = "keychain:x/y"`.
#[tokio::test]
async fn postgres_read_only() {
    let Ok(body) = std::env::var("OT_DB_TEST_PG") else {
        eprintln!("OT_DB_TEST_PG unset: skipped");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let db = db_from(
        &format!("[connections.pg]\nengine = \"postgres\"\n{body}"),
        dir.path(),
    );
    let info = db
        .server(Parameters(ConnArgs {
            conn: "pg".into(),
            database: None,
        }))
        .await
        .unwrap()
        .0;
    assert!(info.version.starts_with("PostgreSQL"), "{info:?}");

    let r = db
        .query(q(
            "pg",
            "select ?::int + 1 as n, 'x'::text as s, 10.50::numeric as d, null::int as z, \
             array[1,2] as a, '{\"k\": 1}'::jsonb as j, interval '1 day 2 hours' as i, \
             date '2024-01-02' as dt, timestamp '2024-01-02 03:04:05.5' as ts, \
             '00000000-0000-0000-0000-000000000001'::uuid as u, '\\xdead'::bytea as b, true as t",
            Some(vec![json!(41)]),
        ))
        .await
        .unwrap()
        .0;
    assert_eq!(
        r.rows[0],
        [
            json!(42),
            json!("x"),
            json!(10.5),
            Value::Null,
            json!([1, 2]),
            json!({"k": 1}),
            json!("1 day, 2:00:00"),
            json!("2024-01-02"),
            json!("2024-01-02T03:04:05.500000"),
            json!("00000000-0000-0000-0000-000000000001"),
            json!("0xdead"),
            json!(true)
        ]
    );
    let r = db
        .query(q("pg", "select generate_series(1, 1000) as n", None))
        .await
        .unwrap()
        .0;
    assert_eq!((r.rows.len(), r.truncated), (200, Some(true)));

    // The classifier is the first fence; the READ ONLY transaction is the second.
    let c = db.conn("pg").unwrap().clone();
    let st = Stmt {
        sql: "create temp table ot_probe (a int)".into(),
        params: vec![],
    };
    let err = db
        .transaction(&c, None, true, &[st], false, db.limits(None, None))
        .await
        .err_msg();
    assert!(err.contains("read-only transaction"), "{err}");

    let tables = db
        .tables(Parameters(TablesArgs {
            conn: "pg".into(),
            database: None,
            schema: None,
            like: None,
            page: PageArgs::default(),
        }))
        .await
        .unwrap()
        .0;
    if let Some(t) = tables.items.first() {
        let name = format!("{}.{}", t.schema.as_deref().unwrap_or("public"), t.name);
        let d = db
            .describe(Parameters(DescribeArgs {
                conn: "pg".into(),
                tables: OneOrMany::One(name),
                database: None,
                as_: Some("ts".into()),
                comments: None,
                page: PageArgs::default(),
            }))
            .await
            .unwrap()
            .0;
        assert!(
            d.items[0]
                .ts
                .as_deref()
                .unwrap_or("")
                .starts_with("interface "),
            "{d:?}"
        );
    }
}
