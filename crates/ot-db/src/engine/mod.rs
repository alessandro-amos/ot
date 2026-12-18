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
}

/// What one statement returned.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Outcome {
    /// Present when the statement returns rows (even zero).
    pub columns: Option<Vec<String>>,
    pub rows: Vec<Vec<Value>>,
    /// More rows than `max_rows` existed.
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
fn streams(first: &str) -> bool {
    matches!(first, "select" | "with" | "values" | "table")
}

/// Statements whose `last_insert_id` is reported.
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
