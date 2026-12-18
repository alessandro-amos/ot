//! SQLite via `rusqlite` (bundled): read sessions open the file read-only, a progress handler
//! enforces the timeout, statements run on a blocking thread.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, OpenFlags, ToSql};
use serde_json::Value;

use super::{Collector, Failure, Limits, Outcome, Stmt, inserts};
use crate::conn::{Conn, Engine};
use crate::value;

pub struct Session {
    conn: Arc<Mutex<Connection>>,
}

impl Session {
    pub async fn connect(c: &Conn, write: bool) -> Result<Self, String> {
        let path = c
            .path
            .clone()
            .ok_or_else(|| format!("{}: no path", c.name))?;
        if !path.exists() {
            return Err(format!(
                "{}: sqlite file not found: {}",
                c.name,
                path.display()
            ));
        }
        let mode = if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let name = c.name.clone();
        let conn = tokio::task::spawn_blocking(move || {
            Connection::open_with_flags(&path, mode | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{name}: cannot connect: {e}"))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub async fn transaction(
        &mut self,
        readonly: bool,
        stmts: &[Stmt],
        commit: bool,
        limits: Limits,
    ) -> Result<Vec<Outcome>, (usize, Failure)> {
        let conn = Arc::clone(&self.conn);
        let stmts = stmts.to_vec();
        tokio::task::spawn_blocking(move || {
            let conn = conn
                .lock()
                .map_err(|_| (0, Failure::broken("sqlite connection poisoned")))?;
            transaction(&conn, readonly, &stmts, commit, limits)
        })
        .await
        .map_err(|e| (0, Failure::broken(e.to_string())))?
    }
}

fn transaction(
    conn: &Connection,
    readonly: bool,
    stmts: &[Stmt],
    commit: bool,
    limits: Limits,
) -> Result<Vec<Outcome>, (usize, Failure)> {
    let deadline = Instant::now()
        .checked_add(limits.timeout)
        .unwrap_or_else(Instant::now);
    conn.progress_handler(10_000, Some(move || Instant::now() > deadline));
    let fail = |i: usize| move |e: rusqlite::Error| (i, Failure::new(e.to_string()));
    conn.execute_batch("BEGIN").map_err(fail(0))?;
    let mut out = Vec::with_capacity(stmts.len());
    for (i, st) in stmts.iter().enumerate() {
        match run(conn, st, readonly, limits) {
            Ok(o) => out.push(o),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                conn.progress_handler(0, None::<fn() -> bool>);
                return Err((i, Failure::new(e.to_string())));
            }
        }
    }
    let end = conn.execute_batch(if commit { "COMMIT" } else { "ROLLBACK" });
    conn.progress_handler(0, None::<fn() -> bool>);
    end.map_err(fail(stmts.len().saturating_sub(1)))?;
    Ok(out)
}

fn run(conn: &Connection, st: &Stmt, readonly: bool, limits: Limits) -> rusqlite::Result<Outcome> {
    let first = st.first_word(Engine::Sqlite);
    let mut stmt = conn.prepare(&st.engine_sql(Engine::Sqlite))?;
    if readonly && !stmt.readonly() && stmt.is_explain() == 0 {
        // a second fence after the classifier: SQLite knows what the statement does
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
            Some("attempt to write in a read-only query".into()),
        ));
    }
    let params: Vec<Param> = st.params.iter().map(Param).collect();
    let params = rusqlite::params_from_iter(params.iter());
    let mut out = Outcome::default();
    let writes = !stmt.readonly();
    if stmt.column_count() == 0 {
        let n = stmt.execute(params)?;
        if writes {
            out.rows_affected = Some(n as u64);
        }
    } else {
        let mut keep = Collector::new(limits);
        out.columns = Some(keep.columns(stmt.column_names()));
        let ncol = stmt.column_count();
        let mut rows = stmt.query(params)?;
        while let Some(row) = rows.next()? {
            if keep.wants() {
                let cells = (0..ncol)
                    .map(|i| row.get_ref(i).map(|v| cell(v, limits.max_cell)))
                    .collect::<rusqlite::Result<_>>()?;
                keep.push(cells);
            } else if !writes {
                break;
            }
        }
        drop(rows);
        keep.finish(&mut out);
        if writes {
            out.rows_affected = Some(conn.changes());
        }
    }
    if inserts(&first) {
        let id = conn.last_insert_rowid();
        if id != 0 {
            out.last_insert_id = Some(id.into());
        }
    }
    Ok(out)
}

fn cell(v: ValueRef<'_>, max_cell: usize) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => n.into(),
        ValueRef::Real(f) => value::float(f),
        ValueRef::Text(t) => value::text(&String::from_utf8_lossy(t), max_cell),
        ValueRef::Blob(b) => value::bytes(b),
    }
}

struct Param<'a>(&'a Value);

impl ToSql for Param<'_> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match self.0 {
            Value::Null => ToSqlOutput::from(rusqlite::types::Null),
            Value::Bool(b) => ToSqlOutput::from(i64::from(*b)),
            Value::Number(n) => match n.as_i64() {
                Some(i) => ToSqlOutput::from(i),
                None => ToSqlOutput::from(n.as_f64().unwrap_or(f64::NAN)),
            },
            Value::String(s) => ToSqlOutput::from(s.as_str()),
            other => ToSqlOutput::from(other.to_string()),
        })
    }
}
