//! `db` extension: catalog, batched `describe` and guarded queries/writes on the databases
//! configured in `[ext.db]` (see [`conn`] for the options and the trust rule).
//!
//! Power comes in tiers: `safe` (read only), `unsafe` (+ INSERT/UPDATE/DELETE/MERGE),
//! `dangerously-unsafe` (+ DDL, procedures, anything). `exec`/`batch` exist only from `unsafe` up
//! and, like `tunnel_close`, are published with the `_write` suffix. A connection can lower its own
//! ceiling (`max_tier`); `prod = true` caps it at `safe` unless `max_tier` says otherwise. Reads
//! pass the [`sqlguard`] classifier and run inside a READ ONLY transaction where the engine has one
//! (Postgres, MySQL; SQLite read sessions open the file read-only; SQL Server relies on the
//! classifier). Every statement is appended to `db-audit.jsonl` in the state directory.
//!
//! Nothing connects at startup: tunnels and sessions open on the first call that needs them.
//!
//! What protects the data, strongest first:
//! 1. **A read-only database role** (`GRANT SELECT` only, or a replica). This is the real
//!    guarantee: everything below can be wrong about some dialect corner, a server-side function
//!    with side effects, or a setting such as Postgres `standard_conforming_strings = off`.
//! 2. The READ ONLY transaction `query`/`explain` run in (Postgres, MySQL) and the read-only file
//!    plus `sqlite3_stmt_readonly` (SQLite). SQL Server has neither.
//! 3. The [`sqlguard`] classifier: exactly one statement (on SQL Server also without `;`), the
//!    strongest of everything it does, side-effect functions denied by name.
//! 4. Tiers: writable sessions open only on connections whose ceiling allows writes; `prod`
//!    connections never do.
//!
//! Secrets are read when a connection opens and kept out of messages and the audit log, as are
//! URL passwords.

pub mod catalog;
pub mod conn;
mod engine;
pub mod redact;
pub mod sqlguard;
pub mod tunnel;
pub mod value;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ot_core::{Config, Extension, Page, PageArgs, Routed, Window};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{Json, tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use catalog::{Cat, Row, TableInfo};
use conn::{Conn, Connections, Engine, Settings};
use engine::{Limits, Outcome, Session, Stmt};
use sqlguard::{Tier, Verdict};

/// Builds the extension from every config file's `[ext.db]`. Opens nothing.
///
/// # Errors
/// Invalid server settings.
pub fn extension(config: &Config) -> Result<Arc<dyn Extension>, String> {
    let layers: Vec<_> = config.layers_of("db").collect();
    let (settings, conns) = conn::load(&layers)?;
    let mut router = Db::tool_router();
    if settings.tier < Tier::Unsafe {
        router.remove_route("exec");
        router.remove_route("batch");
    }
    Ok(Arc::new(Routed::new(Db::new(settings, conns), router)))
}

/// Max rows of catalog queries.
const CATALOG_ROWS: usize = 5000;
/// Byte budget of catalog queries (their results are paged afterwards).
const CATALOG_BYTES: usize = 16 << 20;

type Key = (String, Option<String>, bool);

pub struct Db {
    settings: Settings,
    conns: Connections,
    sessions: tokio::sync::Mutex<HashMap<Key, Arc<tokio::sync::Mutex<Session>>>>,
    /// Append-only log of every statement (`db-audit.jsonl` in the state directory).
    audit_log: std::path::PathBuf,
    /// Credentials read so far, kept out of messages and the audit log.
    redactor: redact::Redactor,
}

// ---- arguments -------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ConnArgs {
    pub conn: String,
    // Instead of the connection's default
    pub database: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListArgs {
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DatabasesArgs {
    pub conn: String,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TablesArgs {
    pub conn: String,
    pub database: Option<String>,
    /// postgres/mssql
    pub schema: Option<String>,
    /// SQL LIKE on the name, e.g. '%invoice%'
    pub like: Option<String>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DescribeArgs {
    pub conn: String,
    /// 'table' or 'schema.table'
    pub tables: OneOrMany,
    pub database: Option<String>,
    /// "ts": each table as a TypeScript interface (optional = nullable; comments carry pk, SQL type, FK target)
    #[serde(rename = "as")]
    pub as_: Option<String>,
    /// Full column comments in "ts" (else cut at 120 chars)
    pub comments: Option<bool>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindArgs {
    pub conn: String,
    /// SQL LIKE on column or table names, e.g. '%cnpj%'
    pub pattern: String,
    pub database: Option<String>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueryArgs {
    pub conn: String,
    pub sql: String,
    /// Values for `?` placeholders
    pub params: Option<Vec<Value>>,
    pub database: Option<String>,
    pub max_rows: Option<usize>,
    pub timeout_sec: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExplainArgs {
    pub conn: String,
    pub sql: String,
    pub database: Option<String>,
    /// Actually runs it (then rolled back); needs tier unsafe
    pub analyze: Option<bool>,
    pub params: Option<Vec<Value>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TunnelArgs {
    pub conn: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExecArgs {
    pub conn: String,
    pub sql: String,
    pub params: Option<Vec<Value>>,
    pub database: Option<String>,
    /// Execute, report, roll back
    pub dry_run: Option<bool>,
    /// Allow UPDATE/DELETE without WHERE
    pub allow_full_table: Option<bool>,
    /// Of RETURNING rows
    pub max_rows: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum StatementArg {
    Sql(String),
    WithParams {
        sql: String,
        params: Option<Vec<Value>>,
    },
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BatchArgs {
    pub conn: String,
    pub statements: Vec<StatementArg>,
    pub database: Option<String>,
    pub dry_run: Option<bool>,
    pub allow_full_table: Option<bool>,
}

// ---- results ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct ConnInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    // What the database holds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prod: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    // sqlite
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<tunnel::Status>,
    // max_tier set above safe on a prod connection: prod is never writable
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tier_ignored: Option<String>,
    // Misconfigured: the connection cannot be used
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct ServerInfo {
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    // postgres: a standby
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replica: Option<bool>,
    // mysql: @@read_only
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    // This connection's ceiling
    pub tier: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DatabaseInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mb: Option<f64>,
    // sqlite
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TableRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows_est: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mb: Option<f64>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ColumnMatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub table: String,
    pub column: String,
    #[serde(rename = "type")]
    pub ty: String,
}

/// Rows as arrays in `columns` order (column names may repeat, e.g. `a.id, b.id`).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    // More rows existed than max_rows
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    pub ms: u64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Plan {
    pub plan: Vec<String>,
    pub ms: u64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TunnelInfo {
    pub name: String,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub status: Option<tunnel::Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TunnelClosed {
    pub conn: String,
    pub result: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct StatementResult {
    // First keyword
    pub statement: String,
    // read | write (DML) | DDL/admin
    pub class: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows_affected: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_insert_id: Option<Value>,
    // RETURNING
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<Vec<Value>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ExecResult {
    #[serde(flatten)]
    pub result: StatementResult,
    pub committed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
    pub ms: u64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct BatchResult {
    pub results: Vec<StatementResult>,
    pub committed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
    pub ms: u64,
}

// ---- plumbing --------------------------------------------------------------------------------

fn ms_since(t0: Instant) -> u64 {
    u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn page<T: Serialize>(
    items: impl IntoIterator<Item = T>,
    args: PageArgs,
    default: usize,
) -> Page<T> {
    let mut w = Window::new(args, default);
    for item in items {
        w.push(item);
    }
    w.finish()
}

impl Db {
    #[must_use]
    pub fn new(settings: Settings, conns: Connections) -> Self {
        let redactor = redact::Redactor::default();
        redactor.remember(conns.values().flatten().flat_map(Conn::literal_secrets));
        Self {
            settings,
            conns,
            sessions: tokio::sync::Mutex::default(),
            audit_log: tunnel::state_dir().join("db-audit.jsonl"),
            redactor,
        }
    }

    fn conn(&self, name: &str) -> Result<&Conn, String> {
        match self.conns.get(name) {
            Some(Ok(c)) => Ok(c),
            Some(Err(e)) => Err(e.clone()),
            None => Err(format!(
                "unknown connection {name:?}; known: {:?}",
                self.conns.keys().collect::<Vec<_>>()
            )),
        }
    }

    /// The caller's limits, never above the configured ones.
    fn limits(&self, max_rows: Option<usize>, timeout: Option<u64>) -> Limits {
        let (rows, secs) = (self.settings.max_rows, self.settings.timeout_sec);
        Limits {
            max_rows: max_rows.filter(|&n| n > 0).map_or(rows, |n| n.min(rows)),
            max_cell: self.settings.max_cell,
            timeout: Duration::from_secs(
                timeout
                    .filter(|&n| n > 0)
                    .map_or(secs, |n| n.min(secs))
                    .min(conn::MAX_TIMEOUT_SEC),
            ),
            max_bytes: ot_core::max_bytes(),
        }
    }

    async fn session(
        &self,
        c: &Conn,
        database: Option<&str>,
        write: bool,
    ) -> Result<(Key, Arc<tokio::sync::Mutex<Session>>), String> {
        // the one place a writable session opens
        if write && c.tier(self.settings.tier) < Tier::Unsafe {
            return Err(self.read_only(c));
        }
        let key: Key = (
            c.name.clone(),
            database.map(str::to_owned).or_else(|| c.database.clone()),
            write && c.engine == Engine::Sqlite,
        );
        let mut sessions = self.sessions.lock().await;
        if let Some(s) = sessions.get(&key) {
            return Ok((key, Arc::clone(s)));
        }
        if c.tunnel.is_some() {
            let c2 = c.clone();
            tokio::task::spawn_blocking(move || tunnel::ensure(&c2))
                .await
                .map_err(|e| e.to_string())??;
        }
        let (resolved, secrets) = c.resolved()?;
        self.redactor.remember(secrets);
        let session = Session::connect(&resolved, database, write)
            .await
            .map_err(|e| self.redactor.clean(&e))?;
        let s = Arc::new(tokio::sync::Mutex::new(session));
        sessions.insert(key.clone(), Arc::clone(&s));
        Ok((key, s))
    }

    /// Runs `stmts` in one transaction on a cached session; a broken connection is dropped so
    /// the next call reconnects.
    async fn transaction(
        &self,
        c: &Conn,
        database: Option<&str>,
        readonly: bool,
        stmts: &[Stmt],
        commit: bool,
        limits: Limits,
    ) -> Result<Vec<Outcome>, String> {
        let (key, s) = self.session(c, database, !readonly).await?;
        let mut s = s.lock().await;
        // The server enforces `timeout`; this guards against a dead link (tunnel gone).
        let guard = limits.timeout.saturating_add(Duration::from_secs(15));
        let res = tokio::time::timeout(guard, s.transaction(readonly, stmts, commit, limits)).await;
        let res = res.unwrap_or_else(|_| {
            Err((
                0,
                engine::Failure::broken(format!("no answer within {}s", guard.as_secs())),
            ))
        });
        match res {
            Ok(v) => Ok(v),
            Err((i, f)) => {
                if f.broken {
                    drop(s);
                    self.sessions.lock().await.remove(&key);
                }
                let message = self.redactor.clean(&f.message);
                Err(if stmts.len() > 1 {
                    format!("statement {}: {message}", i + 1)
                } else {
                    message
                })
            }
        }
    }

    /// One catalog statement as row objects.
    async fn cat(
        &self,
        c: &Conn,
        sql: &str,
        params: Vec<Value>,
        database: Option<&str>,
    ) -> Result<Vec<Row>, String> {
        let stmt = Stmt {
            sql: sql.to_owned(),
            params,
        };
        let limits = Limits {
            max_rows: CATALOG_ROWS,
            max_bytes: CATALOG_BYTES,
            ..self.limits(None, None)
        };
        let out = self
            .transaction(c, database, true, &[stmt], false, limits)
            .await?;
        Ok(out.first().map(Outcome::objects).unwrap_or_default())
    }

    fn read_only(&self, c: &Conn) -> String {
        let why = if c.prod {
            "a prod connection".to_owned()
        } else {
            format!("capped at {}", c.tier(self.settings.tier).name())
        };
        format!(
            "{} is read-only here ({why}); exec/batch cannot run on it",
            c.name
        )
    }

    /// Whether `v` may run on `c`.
    fn check(&self, c: &Conn, v: &Verdict, allow_full_table: bool) -> Result<(), String> {
        let server = self.settings.tier;
        let allowed = c.tier(server);
        if v.class > allowed {
            let what = format!("{} is {}", v.statement.to_uppercase(), v.describe());
            if allowed < server {
                return Err(format!(
                    "{what}; connection {} is capped at {}",
                    c.name,
                    allowed.name()
                ));
            }
            return Err(format!(
                "{what} and this server is tier {}; it needs tier = \"{}\" in [ext.db]",
                server.name(),
                v.class.name()
            ));
        }
        if v.full_table && !allow_full_table {
            return Err(format!(
                "{}: an UPDATE or DELETE without WHERE hits the whole table; pass \
                 allow_full_table: true if intended",
                v.statement.to_uppercase()
            ));
        }
        Ok(())
    }

    fn audit(&self, entry: Value) {
        use std::io::Write;
        let mut entry = entry;
        if let Some(o) = entry.as_object_mut() {
            o.insert(
                "ts".into(),
                chrono::Local::now()
                    .format("%Y-%m-%dT%H:%M:%S")
                    .to_string()
                    .into(),
            );
            o.insert("tier".into(), self.settings.tier.name().into());
        }
        let line = self.redactor.clean(&entry.to_string());
        let line: String = line.chars().take(8000).collect();
        let dir = self.audit_log.parent().unwrap_or(std::path::Path::new("."));
        let _ = tunnel::create_private_dir(dir).and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.audit_log)
                .and_then(|mut f| writeln!(f, "{line}"))
        });
    }

    fn conn_info(&self, name: &str, c: &Result<Conn, String>) -> ConnInfo {
        let c = match c {
            Ok(c) => c,
            Err(e) => {
                return ConnInfo {
                    name: name.to_owned(),
                    error: Some(e.clone()),
                    ..ConnInfo::default()
                };
            }
        };
        let sqlite = c.engine == Engine::Sqlite;
        ConnInfo {
            name: name.to_owned(),
            engine: Some(c.engine.name().into()),
            description: c.description.clone(),
            tier: Some(c.tier(self.settings.tier).name().into()),
            prod: c.prod.then_some(true),
            local: c.local.then_some(true),
            host: (!sqlite).then(|| c.host.clone()),
            port: (!sqlite).then_some(c.port),
            database: c.database.clone(),
            path: c.path.as_ref().map(|p| p.display().to_string()),
            tunnel: c.tunnel.as_ref().map(|t| tunnel::status(name, t)),
            max_tier_ignored: c.max_tier_ignored.map(|t| t.name().to_owned()),
            error: None,
        }
    }

    async fn describe_one(
        &self,
        c: &Conn,
        name: &str,
        database: Option<&str>,
    ) -> Result<TableInfo, String> {
        let missing = || TableInfo {
            table: name.to_owned(),
            missing: Some(true),
            ..TableInfo::default()
        };
        match c.engine {
            Engine::Postgres => {
                let (sql, params) = catalog::pg::relation(name);
                let rel = self.cat(c, &sql, params, database).await?;
                let Some(rel) = rel.into_iter().next() else {
                    return Ok(missing());
                };
                let oid = rel.get("oid").cloned().unwrap_or(Value::Null);
                let mut parts: [Vec<Row>; 4] = Default::default();
                for (slot, (sql, params)) in parts.iter_mut().zip(catalog::pg::details(&oid)) {
                    *slot = self.cat(c, &sql, params, database).await?;
                }
                Ok(catalog::pg::build(&rel, parts))
            }
            Engine::Mysql | Engine::Mssql => {
                let queries = if c.engine == Engine::Mysql {
                    catalog::mysql::queries(name, database)
                } else {
                    catalog::mssql::queries(name)
                };
                let mut parts: [Vec<Row>; 4] = Default::default();
                for (k, (slot, (sql, params))) in parts.iter_mut().zip(queries).enumerate() {
                    *slot = self.cat(c, &sql, params, database).await?;
                    if k == 0 && slot.is_empty() {
                        return Ok(missing());
                    }
                }
                Ok(if c.engine == Engine::Mysql {
                    catalog::mysql::build(name, database, parts)
                } else {
                    catalog::mssql::build(name, parts)
                })
            }
            Engine::Sqlite => self.describe_sqlite(c, name).await,
        }
    }

    async fn describe_sqlite(&self, c: &Conn, name: &str) -> Result<TableInfo, String> {
        use catalog::{Column, ForeignKey, Index, Reference, b, i, quote, s};
        let table = name.rsplit('.').next().unwrap_or(name);
        let q = |p: &str, t: &str| format!("pragma {p}({})", quote(t));
        let cols = self.cat(c, &q("table_info", table), vec![], None).await?;
        if cols.is_empty() {
            return Ok(TableInfo {
                table: name.to_owned(),
                missing: Some(true),
                ..TableInfo::default()
            });
        }
        let fks = self
            .cat(c, &q("foreign_key_list", table), vec![], None)
            .await?;
        let idx = self.cat(c, &q("index_list", table), vec![], None).await?;
        let mut refs = Vec::new();
        let tables = self
            .cat(
                c,
                "select name from sqlite_master where type = 'table'",
                vec![],
                None,
            )
            .await?;
        for t in tables {
            let other = s(&t, "name").unwrap_or_default();
            for fk in self
                .cat(c, &q("foreign_key_list", &other), vec![], None)
                .await?
            {
                if s(&fk, "table").as_deref() == Some(table) {
                    refs.push(Reference {
                        name: None,
                        from_table: Some(other.clone()),
                        from_column: None,
                        column: s(&fk, "from"),
                        to: s(&fk, "to"),
                        def: None,
                    });
                }
            }
        }
        Ok(TableInfo {
            table: table.to_owned(),
            columns: Some(
                cols.iter()
                    .map(|x| Column {
                        name: s(x, "name").unwrap_or_default(),
                        ty: s(x, "type").unwrap_or_default(),
                        null: !b(x, "notnull").unwrap_or(false),
                        default: s(x, "dflt_value"),
                        pk: i(x, "pk").filter(|&p| p != 0),
                        ..Column::default()
                    })
                    .collect(),
            ),
            foreign_keys: catalog::non_empty(
                fks.iter()
                    .map(|f| ForeignKey {
                        name: None,
                        column: s(f, "from").unwrap_or_default(),
                        references: format!(
                            "{}({})",
                            s(f, "table").unwrap_or_default(),
                            s(f, "to").unwrap_or_default()
                        ),
                        on_delete: s(f, "on_delete"),
                    })
                    .collect(),
            ),
            referenced_by: (!refs.is_empty()).then_some(refs),
            indexes: catalog::non_empty(
                idx.iter()
                    .map(|x| Index {
                        name: s(x, "name").unwrap_or_default(),
                        def: None,
                        unique: Some(b(x, "unique").unwrap_or(false)),
                        pk: None,
                        columns: None,
                    })
                    .collect(),
            ),
            ..TableInfo::default()
        })
    }

    async fn write(
        &self,
        c: &Conn,
        stmts: Vec<Stmt>,
        database: Option<&str>,
        dry_run: bool,
        allow_full: bool,
        max_rows: Option<usize>,
    ) -> Result<BatchResult, String> {
        if c.tier(self.settings.tier) < Tier::Unsafe {
            return Err(self.read_only(c));
        }
        let mut verdicts = Vec::with_capacity(stmts.len());
        for (i, st) in stmts.iter().enumerate() {
            let at = |e: String| {
                if stmts.len() > 1 {
                    format!("statement {}: {e}", i + 1)
                } else {
                    e
                }
            };
            let v = sqlguard::classify(c.engine, &st.sql).map_err(|e| at(e.0))?;
            self.check(c, &v, allow_full).map_err(at)?;
            if dry_run && v.class == Tier::Dangerous && c.engine == Engine::Mysql {
                return Err(at(
                    "DDL on MySQL commits implicitly; it cannot be dry-run".into()
                ));
            }
            verdicts.push(v);
        }
        let t0 = Instant::now();
        let limits = self.limits(max_rows, None);
        let res = self
            .transaction(c, database, false, &stmts, !dry_run, limits)
            .await;
        let sql: Vec<String> = stmts
            .iter()
            .map(|s| s.sql.chars().take(1000).collect())
            .collect();
        let outcomes = match res {
            Ok(o) => o,
            Err(e) => {
                self.audit(
                    json!({"conn": c.name, "db": database, "op": "write", "dry_run": dry_run,
                                  "sql": sql, "error": e.chars().take(300).collect::<String>()}),
                );
                return Err(e);
            }
        };
        let results: Vec<StatementResult> = verdicts
            .iter()
            .zip(outcomes)
            .map(|(v, o)| StatementResult {
                statement: v.statement.clone(),
                class: v.class.class_name().into(),
                rows_affected: o.rows_affected,
                last_insert_id: o.last_insert_id,
                truncated: o.truncated.then_some(true),
                rows: o.columns.is_some().then_some(o.rows),
                columns: o.columns,
            })
            .collect();
        self.audit(
            json!({"conn": c.name, "db": database, "op": "write", "dry_run": dry_run, "sql": sql,
                          "rows": results.iter().map(|r| r.rows_affected).collect::<Vec<_>>()}),
        );
        Ok(BatchResult {
            results,
            committed: !dry_run,
            dry_run: dry_run.then_some(true),
            ms: ms_since(t0),
        })
    }
}

// ---- tools -----------------------------------------------------------------------------------

#[tool_router]
impl Db {
    #[tool(
        description = "Configured connections; start here: descriptions say what each database holds. Then databases/tables/describe (many tables per call) and find_columns to locate data.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn connections(
        &self,
        Parameters(args): Parameters<ListArgs>,
    ) -> Result<Json<Page<ConnInfo>>, String> {
        let items: Vec<ConnInfo> = self
            .conns
            .iter()
            .map(|(name, c)| self.conn_info(name, c))
            .collect();
        Ok(Json(page(items, args.page, 100)))
    }

    #[tool(
        description = "Who/where you are actually connected: version, user, host, port, database, replica/read_only flags. Check it before writing.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn server(
        &self,
        Parameters(args): Parameters<ConnArgs>,
    ) -> Result<Json<ServerInfo>, String> {
        use catalog::{b, i, s};
        let c = self.conn(&args.conn)?;
        let tier = c.tier(self.settings.tier).name().to_owned();
        if c.engine == Engine::Sqlite {
            let r = self
                .cat(c, "select sqlite_version() as version", vec![], None)
                .await?;
            return Ok(Json(ServerInfo {
                version: r.first().and_then(|r| s(r, "version")).unwrap_or_default(),
                path: c.path.as_ref().map(|p| p.display().to_string()),
                tier,
                ..ServerInfo::default()
            }));
        }
        let sql = catalog::sql(c.engine, Cat::Server).unwrap_or_default();
        let rows = self.cat(c, sql, vec![], args.database.as_deref()).await?;
        let r = rows.first().cloned().unwrap_or_default();
        Ok(Json(ServerInfo {
            version: s(&r, "version").unwrap_or_default(),
            user: s(&r, "user"),
            host: s(&r, "host"),
            port: i(&r, "port"),
            database: s(&r, "database"),
            replica: b(&r, "replica"),
            read_only: b(&r, "read_only"),
            path: None,
            tier,
        }))
    }

    #[tool(
        description = "Databases/schemas on the server, size in MB.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn databases(
        &self,
        Parameters(args): Parameters<DatabasesArgs>,
    ) -> Result<Json<Page<DatabaseInfo>>, String> {
        use catalog::{f, s};
        let c = self.conn(&args.conn)?;
        let rows = match catalog::sql(c.engine, Cat::Databases) {
            Some(sql) => self.cat(c, sql, vec![], None).await?,
            None => {
                self.cat(
                    c,
                    "select name, file from pragma_database_list",
                    vec![],
                    None,
                )
                .await?
            }
        };
        let items = rows.iter().map(|r| DatabaseInfo {
            name: s(r, "name").unwrap_or_default(),
            mb: f(r, "mb"),
            file: s(r, "file"),
        });
        Ok(Json(page(items, args.page, 200)))
    }

    #[tool(
        description = "Tables and views with estimated rows and size.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn tables(
        &self,
        Parameters(args): Parameters<TablesArgs>,
    ) -> Result<Json<Page<TableRow>>, String> {
        use catalog::{f, i, s};
        let c = self.conn(&args.conn)?;
        let rows = if let Some(sql) = catalog::sql(c.engine, Cat::Tables) {
            let params = vec![
                json!(args.schema),
                json!(args.schema),
                json!(args.like),
                json!(args.like),
            ];
            self.cat(c, sql, params, args.database.as_deref()).await?
        } else {
            {
                let rows = self
                    .cat(
                        c,
                        "select name, type as kind from sqlite_master where type in ('table','view') \
                         and name not like 'sqlite_%' order by name",
                        vec![],
                        None,
                    )
                    .await?;
                rows.into_iter()
                    .filter(|r| {
                        args.like
                            .as_deref()
                            .is_none_or(|l| catalog::like(&s(r, "name").unwrap_or_default(), l))
                    })
                    .collect()
            }
        };
        let items = rows.iter().map(|r| TableRow {
            schema: s(r, "schema"),
            name: s(r, "name").unwrap_or_default(),
            kind: s(r, "kind").unwrap_or_default(),
            rows_est: i(r, "rows_est"),
            mb: f(r, "mb"),
        });
        Ok(Json(page(items, args.page, 500)))
    }

    #[tool(
        description = "Structure of one or more tables: columns, constraints, foreign keys in and out, indexes. Read it, then SELECT only the columns you need.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn describe(
        &self,
        Parameters(args): Parameters<DescribeArgs>,
    ) -> Result<Json<Page<TableInfo>>, String> {
        let c = self.conn(&args.conn)?;
        let ts = args.as_.as_deref() == Some("ts");
        let chars = if args.comments == Some(true) {
            None
        } else {
            Some(120)
        };
        let mut out = Vec::new();
        for t in args.tables.into_vec() {
            let mut d = self
                .describe_one(c, &t, args.database.as_deref())
                .await
                .unwrap_or_else(|e| TableInfo {
                    table: t.clone(),
                    error: Some(e),
                    ..TableInfo::default()
                });
            if ts && d.columns.as_ref().is_some_and(|c| !c.is_empty()) {
                d = TableInfo {
                    table: d.table.clone(),
                    ts: Some(catalog::as_typescript(&d, chars)),
                    ..TableInfo::default()
                };
            }
            out.push(d);
        }
        Ok(Json(page(out, args.page, 50)))
    }

    #[tool(
        description = "Where data lives: columns (or tables) whose name matches a SQL LIKE pattern.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn find_columns(
        &self,
        Parameters(args): Parameters<FindArgs>,
    ) -> Result<Json<Page<ColumnMatch>>, String> {
        use catalog::{like, quote, s};
        let c = self.conn(&args.conn)?;
        let pat = args.pattern.as_str();
        let mut items = Vec::new();
        if let Some(sql) = catalog::sql(c.engine, Cat::Find) {
            let cap = json!(CATALOG_ROWS);
            let params = if c.engine == Engine::Mssql {
                vec![cap, json!(pat), json!(pat)]
            } else {
                vec![json!(pat), json!(pat), cap]
            };
            for r in self.cat(c, sql, params, args.database.as_deref()).await? {
                items.push(ColumnMatch {
                    schema: s(&r, "schema"),
                    table: s(&r, "table").unwrap_or_default(),
                    column: s(&r, "column").unwrap_or_default(),
                    ty: s(&r, "type").unwrap_or_default(),
                });
            }
        } else {
            let tables = self
                .cat(
                    c,
                    "select name from sqlite_master where type in ('table','view')",
                    vec![],
                    None,
                )
                .await?;
            for t in tables {
                let table = s(&t, "name").unwrap_or_default();
                let sql = format!("pragma table_info({})", quote(&table));
                for col in self.cat(c, &sql, vec![], None).await? {
                    let column = s(&col, "name").unwrap_or_default();
                    if like(&column, pat) || like(&table, pat) {
                        items.push(ColumnMatch {
                            schema: None,
                            table: table.clone(),
                            column,
                            ty: s(&col, "type").unwrap_or_default(),
                        });
                    }
                }
            }
        }
        Ok(Json(page(items, args.page, 200)))
    }

    #[tool(
        description = "Run ONE read-only statement (SELECT/WITH/SHOW/EXPLAIN/VALUES) inside a READ ONLY transaction. Long cells are cut. SELECT only the columns you need; aggregate in SQL rather than fetching rows to count them.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn query(
        &self,
        Parameters(args): Parameters<QueryArgs>,
    ) -> Result<Json<QueryResult>, String> {
        let c = self.conn(&args.conn)?;
        let v = sqlguard::classify(c.engine, &args.sql).map_err(|e| e.0)?;
        if v.class != Tier::Safe {
            let hint = if self.settings.tier >= Tier::Unsafe {
                "; use exec"
            } else {
                ""
            };
            return Err(format!(
                "query is read-only and this is {}{hint}",
                v.describe()
            ));
        }
        let t0 = Instant::now();
        let stmt = Stmt {
            sql: args.sql.clone(),
            params: args.params.unwrap_or_default(),
        };
        let limits = self.limits(args.max_rows, args.timeout_sec);
        let sql: String = args.sql.chars().take(2000).collect();
        let db = args.database.as_deref();
        match self.transaction(c, db, true, &[stmt], false, limits).await {
            Ok(mut out) => {
                let o = out.pop().unwrap_or_default();
                let ms = ms_since(t0);
                self.audit(json!({"conn": c.name, "db": db, "op": "query", "sql": sql,
                                  "rows": o.rows.len(), "ms": ms}));
                Ok(Json(QueryResult {
                    columns: o.columns.unwrap_or_default(),
                    rows: o.rows,
                    truncated: o.truncated.then_some(true),
                    ms,
                }))
            }
            Err(e) => {
                self.audit(json!({"conn": c.name, "db": db, "op": "query", "sql": sql,
                                  "error": e.chars().take(300).collect::<String>()}));
                Err(e)
            }
        }
    }

    #[tool(
        description = "Execution plan of a statement, as text lines.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn explain(
        &self,
        Parameters(args): Parameters<ExplainArgs>,
    ) -> Result<Json<Plan>, String> {
        let c = self.conn(&args.conn)?;
        let sql = args.sql.trim().trim_end_matches(';').to_owned();
        let analyze = args.analyze == Some(true);
        let db = args.database.as_deref();
        let inner = sqlguard::classify(c.engine, &sql).map_err(|e| e.0)?;
        if analyze && inner.class != Tier::Safe {
            return Err(format!(
                "analyze runs the statement, so only plain reads; this is {}",
                inner.describe()
            ));
        }
        self.check(c, &inner, false)?;
        if analyze {
            // ANALYZE executes the statement (inside a READ ONLY transaction): tier unsafe, like
            // any statement that does work beyond planning.
            let run = Verdict {
                class: Tier::Unsafe,
                statement: "explain".into(),
                full_table: false,
                reason: "ANALYZE executes the statement".into(),
            };
            self.check(c, &run, false)?;
        }
        let stmt = match c.engine {
            Engine::Postgres if analyze => format!("EXPLAIN (ANALYZE, BUFFERS) {sql}"),
            Engine::Postgres => format!("EXPLAIN {sql}"),
            Engine::Mysql => {
                let (_, s) = self.session(c, db, false).await?;
                let maria = s.lock().await.is_mariadb();
                match (analyze, maria) {
                    (true, true) => format!("ANALYZE {sql}"),
                    (true, false) => format!("EXPLAIN ANALYZE {sql}"),
                    (false, true) => format!("EXPLAIN {sql}"),
                    (false, false) => format!("EXPLAIN FORMAT=TREE {sql}"),
                }
            }
            Engine::Sqlite => format!("EXPLAIN QUERY PLAN {sql}"),
            Engine::Mssql => {
                return Err(
                    "explain is not supported for mssql; use SET SHOWPLAN in a client".into(),
                );
            }
        };
        let t0 = Instant::now();
        let limits = Limits {
            max_rows: 2000,
            ..self.limits(None, None)
        };
        let st = Stmt {
            sql: stmt,
            params: args.params.unwrap_or_default(),
        };
        let out = self.transaction(c, db, true, &[st], false, limits).await?;
        let plan = out
            .first()
            .map(|o| {
                o.rows
                    .iter()
                    .map(|r| {
                        r.iter()
                            .map(|v| match v {
                                Value::String(s) => s.clone(),
                                Value::Null => "None".into(),
                                v => v.to_string(),
                            })
                            .collect::<Vec<_>>()
                            .join(" | ")
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.audit(json!({"conn": c.name, "db": db, "op": "explain",
                          "sql": sql.chars().take(2000).collect::<String>()}));
        Ok(Json(Plan {
            plan,
            ms: ms_since(t0),
        }))
    }

    #[tool(
        description = "Status of every configured tunnel. Tunnels open by themselves on first use.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn tunnels(
        &self,
        Parameters(args): Parameters<ListArgs>,
    ) -> Result<Json<Page<TunnelInfo>>, String> {
        let items: Vec<TunnelInfo> = self
            .conns
            .iter()
            .filter_map(|(name, c)| match c {
                Ok(c) => c.tunnel.as_ref().map(|t| TunnelInfo {
                    name: name.clone(),
                    status: Some(tunnel::status(name, t)),
                    error: None,
                }),
                Err(e) if e.contains("tunnel") => Some(TunnelInfo {
                    name: name.clone(),
                    status: None,
                    error: Some(e.clone()),
                }),
                Err(_) => None,
            })
            .collect();
        Ok(Json(page(items, args.page, 100)))
    }

    #[tool(
        description = "Close a connection's tunnel (if this tool started it).",
        annotations(destructive_hint = false, open_world_hint = false)
    )]
    async fn tunnel_close(
        &self,
        Parameters(args): Parameters<TunnelArgs>,
    ) -> Result<Json<TunnelClosed>, String> {
        let c = self.conn(&args.conn)?;
        let Some(t) = &c.tunnel else {
            return Err(format!("{} has no tunnel", c.name));
        };
        self.sessions.lock().await.retain(|k, _| k.0 != c.name);
        Ok(Json(TunnelClosed {
            conn: c.name.clone(),
            result: tunnel::close(c, t),
        }))
    }

    #[tool(
        description = "Run ONE write statement in its own transaction (INSERT/UPDATE/DELETE/MERGE; DDL only on tier dangerously-unsafe). Check server() first.",
        annotations(destructive_hint = true, open_world_hint = false)
    )]
    async fn exec(
        &self,
        Parameters(args): Parameters<ExecArgs>,
    ) -> Result<Json<ExecResult>, String> {
        let c = self.conn(&args.conn)?;
        let stmt = Stmt {
            sql: args.sql,
            params: args.params.unwrap_or_default(),
        };
        let mut r = self
            .write(
                c,
                vec![stmt],
                args.database.as_deref(),
                args.dry_run == Some(true),
                args.allow_full_table == Some(true),
                args.max_rows,
            )
            .await?;
        let result = r.results.pop().ok_or("no result")?;
        Ok(Json(ExecResult {
            result,
            committed: r.committed,
            dry_run: r.dry_run,
            ms: r.ms,
        }))
    }

    #[tool(
        description = "Several statements in ONE transaction: all or nothing.",
        annotations(destructive_hint = true, open_world_hint = false)
    )]
    async fn batch(
        &self,
        Parameters(args): Parameters<BatchArgs>,
    ) -> Result<Json<BatchResult>, String> {
        let c = self.conn(&args.conn)?;
        let stmts: Vec<Stmt> = args
            .statements
            .into_iter()
            .map(|s| match s {
                StatementArg::Sql(sql) => Stmt {
                    sql,
                    params: vec![],
                },
                StatementArg::WithParams { sql, params } => Stmt {
                    sql,
                    params: params.unwrap_or_default(),
                },
            })
            .collect();
        if stmts.is_empty() {
            return Err("no statements".into());
        }
        self.write(
            c,
            stmts,
            args.database.as_deref(),
            args.dry_run == Some(true),
            args.allow_full_table == Some(true),
            None,
        )
        .await
        .map(Json)
    }
}

#[cfg(test)]
mod tests;
