//! One open connection per (connection, database, mode) and how to run statements in a
//! transaction on it. Each engine sits behind a feature of the same name.
#![cfg_attr(
    not(any(
        feature = "postgres",
        feature = "sqlite",
        feature = "mysql",
        feature = "mssql"
    )),
    allow(dead_code)
)]

#[cfg(feature = "mssql")]
mod mssql;
#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod pg;
#[cfg(feature = "sqlite")]
mod sqlite;

use std::time::Duration;

use serde_json::Value;

use crate::conn::{Conn, Engine};

/// One statement with `?` placeholders and their values.
#[derive(Debug, Clone)]
pub struct Stmt {
    pub sql: String,
    pub params: Vec<Value>,
}

impl Stmt {
    /// The SQL in the engine's placeholder style (unchanged without params).
    #[must_use]
    pub fn engine_sql(&self, engine: Engine) -> String {
        if self.params.is_empty() {
            self.sql.clone()
        } else {
            crate::sqlguard::placeholders(engine, &self.sql)
        }
    }

    /// First keyword, lower case.
    #[must_use]
    pub fn first_word(&self, engine: Engine) -> String {
        crate::sqlguard::first_word(engine, &self.sql)
    }
}

/// How much a statement may return and how long it may run.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_rows: usize,
    pub max_cell: usize,
    pub timeout: Duration,
    /// Bytes of rows (as JSON) and column names kept per statement; the first row always is.
    pub max_bytes: usize,
}

/// Longest column name kept, in characters.
const MAX_COLUMN_NAME: usize = 256;

/// Rows kept while a result streams: at most `max_rows` and `max_bytes`, decoded only while
/// there is room, so a large result never sits in memory.
#[derive(Debug)]
pub struct Collector {
    max_rows: usize,
    max_bytes: usize,
    used: usize,
    pub rows: Vec<Vec<Value>>,
    /// A row did not fit.
    pub truncated: bool,
}

impl Collector {
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self {
            max_rows: limits.max_rows,
            max_bytes: limits.max_bytes,
            used: 0,
            rows: Vec::new(),
            truncated: false,
        }
    }

    /// Column names, each cut to [`MAX_COLUMN_NAME`] characters; they count against the bytes.
    pub fn columns<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let names: Vec<String> = names
            .into_iter()
            .map(|n| match crate::value::text(n, MAX_COLUMN_NAME) {
                Value::String(s) => s,
                v => v.to_string(),
            })
            .collect();
        self.used += names.iter().map(|n| n.len() + 3).sum::<usize>();
        names
    }

    /// Whether another row would still be kept (decode it only then).
    #[must_use]
    pub fn wants(&self) -> bool {
        !self.truncated
    }

    pub fn push(&mut self, row: Vec<Value>) {
        if self.truncated {
            return;
        }
        if self.rows.len() >= self.max_rows {
            self.truncated = true;
            return;
        }
        let size = serde_json::to_string(&row).map_or(0, |s| s.len() + 1);
        if !self.rows.is_empty() && self.used + size > self.max_bytes {
            self.truncated = true;
            return;
        }
        self.used += size;
        self.rows.push(row);
    }

    /// Moves the rows and the truncation flag into `out`.
    pub fn finish(self, out: &mut Outcome) {
        out.rows = self.rows;
        out.truncated = self.truncated;
    }
}

/// What one statement returned.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Outcome {
    /// Present when the statement returns rows (even zero).
    pub columns: Option<Vec<String>>,
    pub rows: Vec<Vec<Value>>,
    /// More rows existed than fit in `max_rows`/`max_bytes`.
    pub truncated: bool,
    pub rows_affected: Option<u64>,
    pub last_insert_id: Option<Value>,
}

impl Outcome {
    /// Rows as `{column: value}` objects (catalog queries, whose column names are unique).
    #[must_use]
    pub fn objects(&self) -> Vec<serde_json::Map<String, Value>> {
        let cols = self.columns.as_deref().unwrap_or_default();
        self.rows
            .iter()
            .map(|r| cols.iter().cloned().zip(r.iter().cloned()).collect())
            .collect()
    }
}

/// A failed statement; `broken` when the connection itself is unusable afterwards.
#[derive(Debug, Clone)]
pub struct Failure {
    pub message: String,
    pub broken: bool,
}

impl Failure {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            broken: false,
        }
    }

    pub fn broken(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            broken: true,
        }
    }
}

/// Statements that stream (only the first `max_rows + 1` rows are fetched).
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql", feature = "mssql")),
    allow(dead_code)
)]
fn streams(first: &str) -> bool {
    matches!(first, "select" | "with" | "values" | "table")
}

/// Statements whose `last_insert_id` is reported.
#[cfg_attr(
    not(any(feature = "sqlite", feature = "mysql", feature = "mssql")),
    allow(dead_code)
)]
fn inserts(first: &str) -> bool {
    matches!(first, "insert" | "replace" | "upsert")
}

/// An open connection to one database.
pub enum Session {
    #[cfg(feature = "postgres")]
    Postgres(pg::Session),
    #[cfg(feature = "sqlite")]
    Sqlite(sqlite::Session),
    #[cfg(feature = "mysql")]
    Mysql(mysql::Session),
    #[cfg(feature = "mssql")]
    Mssql(mssql::Session),
}

impl Session {
    /// Opens a connection (the caller has already brought its tunnel up). `write` matters for
    /// SQLite only, whose read sessions open the file read-only.
    ///
    /// # Errors
    /// The engine is not built in, a secret cannot be read, or the server refuses.
    #[cfg_attr(
        not(all(
            feature = "postgres",
            feature = "sqlite",
            feature = "mysql",
            feature = "mssql"
        )),
        allow(unused_variables)
    )]
    pub async fn connect(c: &Conn, database: Option<&str>, write: bool) -> Result<Self, String> {
        let database = database.or(c.database.as_deref());
        match c.engine {
            #[cfg(feature = "postgres")]
            Engine::Postgres => pg::Session::connect(c, database).await.map(Self::Postgres),
            #[cfg(feature = "sqlite")]
            Engine::Sqlite => sqlite::Session::connect(c, write).await.map(Self::Sqlite),
            #[cfg(feature = "mysql")]
            Engine::Mysql => mysql::Session::connect(c, database).await.map(Self::Mysql),
            #[cfg(feature = "mssql")]
            Engine::Mssql => mssql::Session::connect(c, database).await.map(Self::Mssql),
            #[allow(unreachable_patterns)]
            other => Err(format!(
                "{}: this ot was built without the `{}` engine",
                c.name,
                other.name()
            )),
        }
    }

    /// Runs `stmts` in one transaction (READ ONLY when `readonly`, where the engine has one),
    /// then commits when `commit`, else rolls back. Stops at the first failure (rolled back).
    ///
    /// # Errors
    /// The first failing statement, as `(index, failure)`.
    pub async fn transaction(
        &mut self,
        readonly: bool,
        stmts: &[Stmt],
        commit: bool,
        limits: Limits,
    ) -> Result<Vec<Outcome>, (usize, Failure)> {
        #[cfg(not(any(
            feature = "postgres",
            feature = "sqlite",
            feature = "mysql",
            feature = "mssql"
        )))]
        let _ = (readonly, stmts, commit, limits);
        match *self {
            #[cfg(feature = "postgres")]
            Self::Postgres(ref mut s) => s.transaction(readonly, stmts, commit, limits).await,
            #[cfg(feature = "sqlite")]
            Self::Sqlite(ref mut s) => s.transaction(readonly, stmts, commit, limits).await,
            #[cfg(feature = "mysql")]
            Self::Mysql(ref mut s) => s.transaction(readonly, stmts, commit, limits).await,
            #[cfg(feature = "mssql")]
            Self::Mssql(ref mut s) => s.transaction(readonly, stmts, commit, limits).await,
        }
    }

    /// MariaDB rather than MySQL (its EXPLAIN/ANALYZE syntax differs).
    #[must_use]
    pub fn is_mariadb(&self) -> bool {
        match self {
            #[cfg(feature = "mysql")]
            Self::Mysql(s) => s.mariadb,
            #[allow(unreachable_patterns)]
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn limits(max_rows: usize, max_bytes: usize) -> Limits {
        Limits {
            max_rows,
            max_cell: 10,
            timeout: Duration::from_secs(1),
            max_bytes,
        }
    }

    #[test]
    fn collector_stops_at_rows_or_bytes_and_cuts_names() {
        let mut c = Collector::new(limits(2, 1000));
        for i in 0..5 {
            if c.wants() {
                c.push(vec![json!(i)]);
            }
        }
        assert_eq!((c.rows.len(), c.truncated), (2, true));

        let mut c = Collector::new(limits(100, 40));
        let names = c.columns(["x".repeat(100_000).as_str()]);
        assert!(names[0].chars().count() < 300 && names[0].ends_with("…(+99744)"));
        c.push(vec![json!("a".repeat(30))]);
        assert_eq!(c.rows.len(), 1, "the first row always fits");
        c.push(vec![json!("b")]);
        assert_eq!((c.rows.len(), c.truncated), (1, true));
    }
}
