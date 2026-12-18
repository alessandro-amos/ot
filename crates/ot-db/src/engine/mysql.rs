//! MySQL and MariaDB via `mysql_async`: a server-side statement time limit per transaction,
//! `START TRANSACTION READ ONLY` for reads, the text protocol without parameters and the binary
//! one (a prepared statement) with them, values converted like pymysql's decoders.

use std::time::Duration;

use futures_util::TryStreamExt;
use mysql_async::consts::ColumnType;
use mysql_async::prelude::{Protocol, Queryable};
use mysql_async::{Column, Opts, OptsBuilder, Params, QueryResult, Row};
use serde_json::Value;

use super::{Collector, Failure, Limits, Outcome, Stmt, inserts, streams};
use crate::conn::{Conn, Engine};
use crate::value;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// The `binary` character set: the column holds bytes, not text.
const BINARY: u16 = 63;

pub struct Session {
    /// `None` after a connection was dropped (truncated read, broken link); reopened on demand.
    conn: Option<mysql_async::Conn>,
    opts: Opts,
    name: String,
    pub mariadb: bool,
}

impl Session {
    pub async fn connect(c: &Conn, database: Option<&str>) -> Result<Self, String> {
        let opts: Opts = OptsBuilder::default()
            .ip_or_hostname(c.host.clone())
            .tcp_port(c.port)
            .user(c.user.clone())
            .pass(Some(c.password()?.unwrap_or_default()))
            .db_name(database)
            // never swap the TCP link (maybe a tunnel) for a local socket
            .prefer_socket(false)
            .into();
        let mut conn = open(&c.name, &opts).await?;
        let version: Option<String> = conn
            .query_first("SELECT VERSION()")
            .await
            .map_err(|e| format!("{}: cannot connect: {e}", c.name))?;
        Ok(Self {
            conn: Some(conn),
            opts,
            name: c.name.clone(),
            mariadb: version.is_some_and(|v| v.to_lowercase().contains("mariadb")),
        })
    }

    pub async fn transaction(
        &mut self,
        readonly: bool,
        stmts: &[Stmt],
        commit: bool,
        limits: Limits,
    ) -> Result<Vec<Outcome>, (usize, Failure)> {
        let mut conn = match self.conn.take() {
            Some(c) => c,
            None => open(&self.name, &self.opts)
                .await
                .map_err(|e| (0, Failure::broken(e)))?,
        };
        let limit = if self.mariadb {
            // seconds, and it covers every statement
            format!(
                "SET SESSION max_statement_time = {}",
                limits.timeout.as_secs().max(1)
            )
        } else {
            // milliseconds, SELECT only
            format!(
                "SET SESSION MAX_EXECUTION_TIME = {}",
                limits.timeout.as_millis()
            )
        };
        let start = if readonly {
            "START TRANSACTION READ ONLY"
        } else {
            "START TRANSACTION"
        };
        let result = body(
            &mut conn,
            [limit.as_str(), start],
            readonly,
            stmts,
            commit,
            limits,
        )
        .await;
        match result {
            Ok((out, Keep::Yes)) => {
                self.conn = Some(conn);
                Ok(out)
            }
            Ok((out, Keep::No)) => {
                discard(conn);
                Ok(out)
            }
            Err((i, e)) => {
                let failure = failure(&e);
                if failure.broken {
                    discard(conn);
                } else {
                    let _ = conn.query_drop("ROLLBACK").await;
                    self.conn = Some(conn);
                }
                Err((i, failure))
            }
        }
    }
}

/// Whether the connection can serve the next transaction.
enum Keep {
    Yes,
    /// Rows are still on the wire: reading them could take as long as the query itself.
    No,
}

async fn open(name: &str, opts: &Opts) -> Result<mysql_async::Conn, String> {
    tokio::time::timeout(CONNECT_TIMEOUT, mysql_async::Conn::new(opts.clone()))
        .await
        .map_err(|_| format!("{name}: cannot connect: timed out"))?
        .map_err(|e| format!("{name}: cannot connect: {e}"))
}

/// Closes the socket without reading what is left on it: inside the runtime, dropping a `Conn`
/// spawns a task that first drains every pending row.
fn discard(conn: mysql_async::Conn) {
    std::thread::spawn(move || drop(conn));
}

async fn body(
    conn: &mut mysql_async::Conn,
    begin: [&str; 2],
    readonly: bool,
    stmts: &[Stmt],
    commit: bool,
    limits: Limits,
) -> Result<(Vec<Outcome>, Keep), (usize, mysql_async::Error)> {
    for sql in begin {
        conn.query_drop(sql).await.map_err(|e| (0, e))?;
    }
    let mut out = Vec::with_capacity(stmts.len());
    for (i, st) in stmts.iter().enumerate() {
        let last = i + 1 == stmts.len();
        let (o, keep) = run(conn, st, readonly, limits, last)
            .await
            .map_err(|e| (i, e))?;
        out.push(o);
        if let Keep::No = keep {
            // the server rolls back when the connection goes
            return Ok((out, Keep::No));
        }
    }
    conn.query_drop(if commit { "COMMIT" } else { "ROLLBACK" })
        .await
        .map_err(|e| (stmts.len().saturating_sub(1), e))?;
    Ok((out, Keep::Yes))
}

async fn run(
    conn: &mut mysql_async::Conn,
    st: &Stmt,
    readonly: bool,
    limits: Limits,
    last: bool,
) -> mysql_async::Result<(Outcome, Keep)> {
    let first = st.first_word(Engine::Mysql);
    let sql = st.engine_sql(Engine::Mysql);
    // reads stop at the budget; writes run to the end
    let stop = readonly && streams(&first);
    let (mut out, keep) = if st.params.is_empty() {
        read(conn.query_iter(sql).await?, stop, limits, last).await?
    } else {
        let params = Params::Positional(st.params.iter().map(param).collect());
        read(conn.exec_iter(sql, params).await?, stop, limits, last).await?
    };
    if !inserts(&first) || readonly {
        out.last_insert_id = None;
    }
    if readonly {
        out.rows_affected = None;
    }
    Ok((out, keep))
}

/// The first result set within the row/byte budget (with `stop`, reading ends there), the rest
/// of the reply drained unless rows were left unread on the last statement (then the connection
/// is dropped instead).
async fn read<P: Protocol + Unpin>(
    mut result: QueryResult<'_, 'static, P>,
    stop: bool,
    limits: Limits,
    last: bool,
) -> mysql_async::Result<(Outcome, Keep)> {
    let mut out = Outcome::default();
    if let Some(mut stream) = result.stream::<Row>().await? {
        let cols = stream.columns();
        if cols.is_empty() {
            out.rows_affected = Some(stream.affected_rows());
            out.last_insert_id = stream
                .last_insert_id()
                .filter(|&id| id > 0)
                .map(Value::from);
        } else {
            let mut keep = Collector::new(limits);
            let names: Vec<String> = cols.iter().map(|c| c.name_str().into_owned()).collect();
            out.columns = Some(keep.columns(names.iter().map(String::as_str)));
            let mut seen: u64 = 0;
            while let Some(row) = stream.try_next().await? {
                seen += 1;
                if keep.wants() {
                    keep.push(
                        cols.iter()
                            .zip(row.unwrap())
                            .map(|(c, v)| cell(c, v, limits.max_cell))
                            .collect(),
                    );
                }
                if stop && !keep.wants() {
                    break;
                }
            }
            // like a cursor's rowcount after reading a result set
            out.rows_affected = Some(if stop { keep.rows.len() as u64 } else { seen });
            keep.finish(&mut out);
        }
    }
    if out.truncated && last {
        return Ok((out, Keep::No));
    }
    result.drop_result().await?;
    Ok((out, Keep::Yes))
}

fn failure(e: &mysql_async::Error) -> Failure {
    match e {
        mysql_async::Error::Server(_) => Failure::new(e.to_string()),
        _ => Failure::broken(e.to_string()),
    }
}

/// A JSON parameter as a MySQL value (`true` → 1, documents as their JSON text).
fn param(v: &Value) -> mysql_async::Value {
    use mysql_async::Value as M;
    match v {
        Value::Null => M::NULL,
        Value::Bool(b) => M::Int(i64::from(*b)),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => M::Int(i),
            (None, Some(u)) => M::UInt(u),
            _ => M::Double(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => M::Bytes(s.as_bytes().to_vec()),
        other => M::Bytes(other.to_string().into_bytes()),
    }
}

/// One value as pymysql would return it, then as a JSON cell.
fn cell(col: &Column, v: mysql_async::Value, max_cell: usize) -> Value {
    use mysql_async::Value as M;
    let ty = col.column_type();
    match v {
        M::NULL => Value::Null,
        M::Int(n) => n.into(),
        M::UInt(n) => n.into(),
        // the shortest text of the f32, as the text protocol would send it
        M::Float(f) => value::float(f.to_string().parse().unwrap_or(f64::from(f))),
        M::Double(f) => value::float(f),
        M::Date(year, month, day, hour, min, sec, us) => {
            date(ty, (year, month, day), (hour, min, sec, us))
        }
        M::Time(neg, days, hour, min, sec, us) => {
            let secs = (i64::from(days) * 24 + i64::from(hour)) * 3600 + i64::from(min) * 60;
            let micros = (secs + i64::from(sec)) * 1_000_000 + i64::from(us);
            value::interval(0, if neg { -micros } else { micros }).into()
        }
        M::Bytes(b) => text_cell(ty, col.character_set() == BINARY, &b, max_cell),
    }
}

/// A binary-protocol date or datetime (zero dates as the server writes them).
fn date(ty: ColumnType, (y, mo, d): (u16, u8, u8), (h, mi, s, us): (u8, u8, u8, u32)) -> Value {
    let day = chrono::NaiveDate::from_ymd_opt(i32::from(y), u32::from(mo), u32::from(d));
    let is_date = matches!(
        ty,
        ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE
    );
    match day {
        Some(day) if is_date => day.format("%Y-%m-%d").to_string().into(),
        Some(day) => day
            .and_hms_micro_opt(u32::from(h), u32::from(mi), u32::from(s), us)
            .map_or(Value::Null, |dt| value::datetime(dt).into()),
        None if is_date => format!("{y:04}-{mo:02}-{d:02}").into(),
        None => format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}").into(),
    }
}

/// A text-protocol value, decoded by column type like pymysql (bytes when the column is binary).
fn text_cell(ty: ColumnType, binary: bool, b: &[u8], max_cell: usize) -> Value {
    use ColumnType as T;
    let s = String::from_utf8_lossy(b);
    let parsed = match ty {
        T::MYSQL_TYPE_TINY
        | T::MYSQL_TYPE_SHORT
        | T::MYSQL_TYPE_LONG
        | T::MYSQL_TYPE_LONGLONG
        | T::MYSQL_TYPE_INT24
        | T::MYSQL_TYPE_YEAR => s
            .parse::<i64>()
            .map(Value::from)
            .or_else(|_| s.parse::<u64>().map(Value::from))
            .ok(),
        T::MYSQL_TYPE_FLOAT | T::MYSQL_TYPE_DOUBLE => s.parse().ok().map(value::float),
        T::MYSQL_TYPE_DECIMAL | T::MYSQL_TYPE_NEWDECIMAL => Some(value::decimal(&s)),
        T::MYSQL_TYPE_DATE | T::MYSQL_TYPE_NEWDATE => parse_date(&s).map(Value::from),
        T::MYSQL_TYPE_DATETIME
        | T::MYSQL_TYPE_DATETIME2
        | T::MYSQL_TYPE_TIMESTAMP
        | T::MYSQL_TYPE_TIMESTAMP2 => parse_datetime(&s).map(Value::from),
        T::MYSQL_TYPE_TIME | T::MYSQL_TYPE_TIME2 => parse_time(&s).map(Value::from),
        T::MYSQL_TYPE_JSON => None,
        _ if binary => return value::bytes(b),
        _ => None,
    };
    parsed.unwrap_or_else(|| value::text(&s, max_cell))
}

/// `YYYY-MM-DD` when it is a real date (zero dates stay text).
fn parse_date(s: &str) -> Option<String> {
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    Some(d.format("%Y-%m-%d").to_string())
}

/// pymysql's `convert_datetime`: a datetime, else a date, else the text.
fn parse_datetime(s: &str) -> Option<String> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
        .ok()
        .map(value::datetime)
        .or_else(|| parse_date(s))
}

/// pymysql's `convert_timedelta`: `[-]H:MM:SS[.ffffff]` as `str(timedelta)`.
fn parse_time(s: &str) -> Option<String> {
    let (neg, body) = s.strip_prefix('-').map_or((false, s), |b| (true, b));
    let (hms, frac) = body.split_once('.').unwrap_or((body, ""));
    let mut parts = hms.split(':').map(|p| p.parse::<i64>().ok());
    let (h, m, sec) = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() || frac.len() > 6 || !frac.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let us: i64 = format!("{frac:0<6}").parse().ok()?;
    let micros = (h * 3600 + m * 60 + sec) * 1_000_000 + us;
    Some(value::interval(0, if neg { -micros } else { micros }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_values_like_pymysql() {
        let t = |ty, s: &str| text_cell(ty, false, s.as_bytes(), 5);
        assert_eq!(t(ColumnType::MYSQL_TYPE_LONGLONG, "-7"), json!(-7));
        assert_eq!(
            t(ColumnType::MYSQL_TYPE_LONGLONG, "18446744073709551615"),
            json!(18_446_744_073_709_551_615_u64)
        );
        assert_eq!(t(ColumnType::MYSQL_TYPE_FLOAT, "1.1"), json!(1.1));
        assert_eq!(t(ColumnType::MYSQL_TYPE_NEWDECIMAL, "10.50"), json!(10.5));
        assert_eq!(
            t(ColumnType::MYSQL_TYPE_DATE, "2024-02-29"),
            json!("2024-02-29")
        );
        assert_eq!(
            t(ColumnType::MYSQL_TYPE_DATE, "0000-00-00"),
            json!("0000-…(+5)")
        );
        assert_eq!(
            t(ColumnType::MYSQL_TYPE_DATETIME, "2024-01-02 03:04:05.5"),
            json!("2024-01-02T03:04:05.500000")
        );
        assert_eq!(
            t(ColumnType::MYSQL_TYPE_TIME, "-01:00:00"),
            json!("-1 day, 23:00:00")
        );
        assert_eq!(
            t(ColumnType::MYSQL_TYPE_JSON, "{\"a\":1}"),
            json!("{\"a\":…(+2)")
        );
        assert_eq!(t(ColumnType::MYSQL_TYPE_VAR_STRING, "abc"), json!("abc"));
        assert_eq!(
            text_cell(ColumnType::MYSQL_TYPE_BLOB, true, &[0xde, 0xad], 5),
            json!("0xdead")
        );
    }

    #[test]
    fn times_like_timedelta() {
        assert_eq!(parse_time("838:59:59").unwrap(), "34 days, 22:59:59");
        assert_eq!(parse_time("00:00:01.25").unwrap(), "0:00:01.250000");
        assert_eq!(parse_time("x"), None);
    }

    #[test]
    fn binary_dates() {
        let (dt, d) = (ColumnType::MYSQL_TYPE_DATETIME, ColumnType::MYSQL_TYPE_DATE);
        assert_eq!(date(d, (2024, 1, 2), (0, 0, 0, 0)), json!("2024-01-02"));
        assert_eq!(
            date(dt, (2024, 1, 2), (3, 4, 5, 6)),
            json!("2024-01-02T03:04:05.000006")
        );
        assert_eq!(date(d, (0, 0, 0), (0, 0, 0, 0)), json!("0000-00-00"));
    }

    #[test]
    fn params_from_json() {
        use mysql_async::Value as M;
        assert_eq!(param(&json!(true)), M::Int(1));
        assert_eq!(param(&json!(u64::MAX)), M::UInt(u64::MAX));
        assert_eq!(param(&json!([1])), M::Bytes(b"[1]".to_vec()));
    }
}

/// Against a live server: `OT_DB_TEST_MYSQL_URL` / `OT_DB_TEST_MARIADB_URL`
/// (`mysql://root:pw@127.0.0.1:33306`), skipped when unset. Uses the database `ot_test`.
#[cfg(test)]
mod live {
    use super::*;
    use serde_json::json;

    fn conn(url: &str) -> Conn {
        let layer = ot_core::config::Layer {
            path: "/nonexistent/ot/config.toml".into(),
            trusted: true,
            extensions: std::collections::BTreeMap::new(),
        };
        let mut t = toml::Table::new();
        t.insert("url".into(), url.into());
        let mut conns = toml::Table::new();
        conns.insert("t".into(), t.into());
        let mut opts = toml::Table::new();
        opts.insert("connections".into(), conns.into());
        let (_, mut all) = crate::conn::load(&[(&layer, &opts)]).unwrap();
        all.remove("t").unwrap().unwrap()
    }

    fn st(sql: &str, params: &[Value]) -> Stmt {
        Stmt {
            sql: sql.into(),
            params: params.to_vec(),
        }
    }

    const LIMITS: Limits = Limits {
        max_rows: 100,
        max_cell: 100,
        timeout: Duration::from_secs(5),
        max_bytes: 1 << 20,
    };

    #[tokio::test]
    async fn mysql() {
        if let Ok(url) = std::env::var("OT_DB_TEST_MYSQL_URL") {
            exercise(&url, false).await;
        }
    }

    #[tokio::test]
    async fn mariadb() {
        if let Ok(url) = std::env::var("OT_DB_TEST_MARIADB_URL") {
            exercise(&url, true).await;
        }
    }

    #[allow(clippy::too_many_lines)] // one scenario against one server
    async fn exercise(url: &str, mariadb: bool) {
        let mut s = Session::connect(&conn(url), None).await.unwrap();
        assert_eq!(s.mariadb, mariadb);
        let write = |sql: &str| st(sql, &[]);
        s.transaction(
            false,
            &[
                write("CREATE DATABASE IF NOT EXISTS ot_test"),
                write("DROP TABLE IF EXISTS ot_test.t"),
                write(
                    "CREATE TABLE ot_test.t (id INT AUTO_INCREMENT PRIMARY KEY, d DECIMAL(10,2), \
                     f FLOAT, dt DATETIME(6), dd DATE, tm TIME, j JSON, b VARBINARY(4), \
                     s VARCHAR(20), bt BIT(8), n INT NULL)",
                ),
            ],
            true,
            LIMITS,
        )
        .await
        .unwrap();
        let ins = s
            .transaction(
                false,
                &[
                    st(
                        "INSERT INTO ot_test.t (d, f, dt, dd, tm, j, b, s, bt) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, b'101')",
                        &[
                            json!("10.50"),
                            json!(1.1),
                            json!("2024-01-02 03:04:05.5"),
                            json!("2024-01-02"),
                            json!("-01:00:00"),
                            json!({"a": 1}),
                            json!("ab"),
                            json!("héllo"),
                        ],
                    ),
                    write("INSERT INTO ot_test.t (s) VALUES ('a'), ('b'), ('c'), ('d')"),
                    write("UPDATE ot_test.t SET n = 1 WHERE s IN ('a', 'b')"),
                ],
                true,
                LIMITS,
            )
            .await
            .unwrap();
        assert_eq!(ins[0].last_insert_id, Some(json!(1)));
        assert_eq!(ins[1].rows_affected, Some(4));
        assert_eq!(ins[2].rows_affected, Some(2));
        assert_eq!(ins[2].last_insert_id, None);

        let cols = "SELECT id, d, f, dt, dd, tm, j, b, s, bt, n FROM ot_test.t WHERE id = ";
        let text = s
            .transaction(true, &[write(&format!("{cols}1"))], false, LIMITS)
            .await
            .unwrap();
        let binary = s
            .transaction(true, &[st(&format!("{cols}?"), &[json!(1)])], false, LIMITS)
            .await
            .unwrap();
        // MariaDB's JSON is LONGTEXT: kept as sent
        let json_doc = if mariadb { "{\"a\":1}" } else { "{\"a\": 1}" };
        let expected = vec![
            json!(1),
            json!(10.5),
            json!(1.1),
            json!("2024-01-02T03:04:05.500000"),
            json!("2024-01-02"),
            json!("-1 day, 23:00:00"),
            json!(json_doc),
            json!("0x6162"),
            json!("héllo"),
            json!("0x05"),
            Value::Null,
        ];
        assert_eq!(text[0].rows, vec![expected.clone()]);
        assert_eq!(binary[0].rows, vec![expected]);
        assert_eq!(text[0].columns.as_ref().unwrap()[0], "id");
        assert_eq!(text[0].rows_affected, None);

        // truncated: the connection is dropped, the next call reconnects
        let few = Limits {
            max_rows: 2,
            ..LIMITS
        };
        let page = s
            .transaction(
                true,
                &[write("SELECT id FROM ot_test.t ORDER BY id")],
                false,
                few,
            )
            .await
            .unwrap();
        assert!(page[0].truncated);
        assert_eq!(page[0].rows, vec![vec![json!(1)], vec![json!(2)]]);
        let empty = s
            .transaction(
                true,
                &[write("SELECT id FROM ot_test.t WHERE id < 0")],
                false,
                few,
            )
            .await
            .unwrap();
        assert_eq!(empty[0].columns, Some(vec!["id".to_owned()]));
        assert!(empty[0].rows.is_empty() && !empty[0].truncated);

        let (i, f) = s
            .transaction(
                true,
                &[write("SELECT 1"), write("SELECT nope FROM ot_test.t")],
                false,
                LIMITS,
            )
            .await
            .unwrap_err();
        assert!(i == 1 && !f.broken, "{f:?}");
        let (_, f) = s
            .transaction(true, &[write("DELETE FROM ot_test.t")], false, LIMITS)
            .await
            .unwrap_err();
        assert!(!f.broken && f.message.contains("READ ONLY"), "{f:?}");
        // rolled back
        s.transaction(false, &[write("DELETE FROM ot_test.t")], false, LIMITS)
            .await
            .unwrap();
        let n = s
            .transaction(
                true,
                &[write("SELECT COUNT(*) AS n FROM ot_test.t")],
                false,
                LIMITS,
            )
            .await
            .unwrap();
        assert_eq!(n[0].rows, vec![vec![json!(5)]]);
        s.transaction(false, &[write("DROP DATABASE ot_test")], true, LIMITS)
            .await
            .unwrap();
    }
}
