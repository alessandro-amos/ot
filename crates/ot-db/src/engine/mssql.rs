//! SQL Server via `tiberius`: `SET LOCK_TIMEOUT` and an explicit transaction (there is no
//! read-only one: the classifier is the lock), plain batches without parameters and
//! `sp_executesql` with them, values converted like pymssql's.

use std::borrow::Cow;
use std::time::Duration;

use futures_util::TryStreamExt;
use serde_json::Value;
use tiberius::numeric::Numeric;
use tiberius::{
    AuthMethod, Client, ColumnData, ColumnType, Config, EncryptionLevel, FromSql, QueryItem,
    QueryStream, Row, ToSql,
};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use super::{Collector, Failure, Limits, Outcome, Stmt, inserts, streams};
use crate::conn::{Conn, Engine};
use crate::value;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(20);

/// Appended to writes: what the driver's `rowcount`/`lastrowid` report.
const COUNT: &str =
    "\n;SELECT @@ROWCOUNT AS __ot_rows, CAST(SCOPE_IDENTITY() AS bigint) AS __ot_id";
const COUNT_COLUMN: &str = "__ot_rows";

type Link = Client<Compat<TcpStream>>;

pub struct Session {
    /// `None` after a connection was dropped (truncated read, broken link); reopened on demand.
    client: Option<Box<Link>>,
    config: Box<Config>,
    name: String,
}

impl Session {
    pub async fn connect(c: &Conn, database: Option<&str>) -> Result<Self, String> {
        let mut config = Config::new();
        config.host(&c.host);
        config.port(c.port);
        config.application_name("ot");
        if let Some(d) = database {
            config.database(d);
        }
        config.authentication(AuthMethod::sql_server(
            c.user.as_deref().unwrap_or_default(),
            c.password()?.unwrap_or_default(),
        ));
        // TLS for the login only (the password), with whatever certificate the server has:
        // stock SQL Server and containers ship a self-signed one.
        config.encryption(EncryptionLevel::Off);
        config.trust_cert();
        let client = open(&c.name, &config).await?;
        Ok(Self {
            client: Some(Box::new(client)),
            config: Box::new(config),
            name: c.name.clone(),
        })
    }

    pub async fn transaction(
        &mut self,
        readonly: bool,
        stmts: &[Stmt],
        commit: bool,
        limits: Limits,
    ) -> Result<Vec<Outcome>, (usize, Failure)> {
        let mut client = match self.client.take() {
            Some(c) => *c,
            None => open(&self.name, &self.config)
                .await
                .map_err(|e| (0, Failure::broken(e)))?,
        };
        match body(&mut client, readonly, stmts, commit, limits).await {
            Ok((out, keep)) => {
                if keep {
                    self.client = Some(Box::new(client));
                }
                Ok(out)
            }
            Err((i, e)) => {
                let failure = failure(&e);
                if !failure.broken {
                    let _ = batch(&mut client, "IF @@TRANCOUNT > 0 ROLLBACK").await;
                    self.client = Some(Box::new(client));
                }
                Err((i, failure))
            }
        }
    }
}

async fn open(name: &str, config: &Config) -> Result<Link, String> {
    let login = async {
        let tcp = TcpStream::connect(config.get_addr())
            .await
            .map_err(|e| e.to_string())?;
        tcp.set_nodelay(true).map_err(|e| e.to_string())?;
        Client::connect(config.clone(), tcp.compat_write())
            .await
            .map_err(|e| e.to_string())
    };
    tokio::time::timeout(LOGIN_TIMEOUT, login)
        .await
        .map_err(|_| "timed out".to_owned())
        .and_then(|r| r)
        .map_err(|e| format!("{name}: cannot connect: {e}"))
}

/// Runs the statements; `false` alongside the outcomes when the connection must be dropped
/// (rows left unread on the wire, the transaction rolled back by the server).
async fn body(
    client: &mut Link,
    readonly: bool,
    stmts: &[Stmt],
    commit: bool,
    limits: Limits,
) -> Result<(Vec<Outcome>, bool), (usize, tiberius::error::Error)> {
    let begin = format!(
        "SET LOCK_TIMEOUT {}; BEGIN TRANSACTION",
        limits.timeout.as_millis()
    );
    batch(client, &begin).await.map_err(|e| (0, e))?;
    let mut out = Vec::with_capacity(stmts.len());
    for (i, st) in stmts.iter().enumerate() {
        let last = i + 1 == stmts.len();
        let (o, keep) = run(client, st, readonly, limits, last)
            .await
            .map_err(|e| (i, e))?;
        out.push(o);
        if !keep {
            return Ok((out, false));
        }
    }
    batch(client, if commit { "COMMIT" } else { "ROLLBACK" })
        .await
        .map_err(|e| (stmts.len().saturating_sub(1), e))?;
    Ok((out, true))
}

async fn batch(client: &mut Link, sql: &str) -> tiberius::Result<()> {
    client.simple_query(sql).await?.into_results().await?;
    Ok(())
}

async fn run(
    client: &mut Link,
    st: &Stmt,
    readonly: bool,
    limits: Limits,
    last: bool,
) -> tiberius::Result<(Outcome, bool)> {
    let first = st.first_word(Engine::Mssql);
    let mut sql = st.engine_sql(Engine::Mssql);
    // only DML: CREATE VIEW/PROCEDURE/... must be alone in their batch
    let counted = !readonly
        && matches!(
            first.as_str(),
            "insert" | "update" | "delete" | "merge" | "with"
        );
    if counted {
        sql.push_str(COUNT);
    }
    let params: Vec<Param> = st.params.iter().map(Param).collect();
    let refs: Vec<&dyn ToSql> = params.iter().map(|p| p as &dyn ToSql).collect();
    let stream = if params.is_empty() {
        client.simple_query(sql).await?
    } else {
        client.query(sql, &refs).await?
    };
    // reads stop at the budget; writes run to the end
    let stop = readonly && streams(&first);
    let (mut out, keep) = read(stream, stop, limits, last).await?;
    if readonly {
        out.rows_affected = None;
    }
    if readonly || !inserts(&first) {
        out.last_insert_id = None;
    }
    Ok((out, keep))
}

/// The first result set within the row/byte budget (with `stop`, reading ends there) and our row
/// count, the rest drained unless rows were left unread on the last statement.
async fn read(
    mut stream: QueryStream<'_>,
    stop: bool,
    limits: Limits,
    last: bool,
) -> tiberius::Result<(Outcome, bool)> {
    let mut out = Outcome::default();
    let mut keep = Collector::new(limits);
    let mut seen: u64 = 0;
    let mut types: Vec<ColumnType> = Vec::new();
    // result index of the statement's rows, and of the row count
    let (mut rows_at, mut count_at) = (None, None);
    while let Some(item) = stream.try_next().await? {
        match item {
            QueryItem::Metadata(m) => {
                let cols = m.columns();
                if cols.first().is_some_and(|c| c.name() == COUNT_COLUMN) {
                    count_at = Some(m.result_index());
                } else if rows_at.is_none() {
                    rows_at = Some(m.result_index());
                    out.columns = Some(keep.columns(cols.iter().map(tiberius::Column::name)));
                    types = cols.iter().map(tiberius::Column::column_type).collect();
                }
            }
            QueryItem::Row(r) if Some(r.result_index()) == count_at => {
                out.rows_affected = r.try_get::<i32, _>(0)?.and_then(|n| u64::try_from(n).ok());
                out.last_insert_id = r
                    .try_get::<i64, _>(1)?
                    .filter(|&id| id > 0)
                    .map(Value::from);
            }
            QueryItem::Row(r) if Some(r.result_index()) == rows_at => {
                seen += 1;
                if keep.wants() {
                    keep.push(row(&types, r, limits.max_cell));
                }
                if stop && !keep.wants() {
                    break;
                }
            }
            QueryItem::Row(_) => {}
        }
    }
    if out.columns.is_some() {
        if count_at.is_none() {
            // like a cursor's rowcount after reading a result set
            out.rows_affected = Some(if stop { keep.rows.len() as u64 } else { seen });
        }
        keep.finish(&mut out);
    }
    if out.truncated && last {
        return Ok((out, false));
    }
    while stream.try_next().await?.is_some() {}
    Ok((out, true))
}

fn row(types: &[ColumnType], r: Row, max_cell: usize) -> Vec<Value> {
    types
        .iter()
        .zip(r)
        .map(|(&ty, data)| cell(ty, data, max_cell))
        .collect()
}

fn failure(e: &tiberius::error::Error) -> Failure {
    match e {
        tiberius::error::Error::Server(t) => Failure::new(format!(
            "Msg {}, Level {}, State {}: {}",
            t.code(),
            t.class(),
            t.state(),
            t.message()
        )),
        other => Failure::broken(other.to_string()),
    }
}

/// A JSON parameter (`@P1`, ...): documents as their JSON text, integers past `i64` as text.
struct Param<'a>(&'a Value);

impl ToSql for Param<'_> {
    fn to_sql(&self) -> ColumnData<'_> {
        match self.0 {
            Value::Null => ColumnData::String(None),
            Value::Bool(b) => ColumnData::Bit(Some(*b)),
            Value::Number(n) => match n.as_i64() {
                Some(i) => ColumnData::I64(Some(i)),
                None if n.is_u64() => ColumnData::String(Some(n.to_string().into())),
                None => ColumnData::F64(n.as_f64()),
            },
            Value::String(s) => ColumnData::String(Some(Cow::Borrowed(s))),
            other => ColumnData::String(Some(other.to_string().into())),
        }
    }
}

/// One value as pymssql would return it, then as a JSON cell.
fn cell(ty: ColumnType, data: ColumnData<'static>, max_cell: usize) -> Value {
    use chrono::Timelike;
    let opt = |v: Option<Value>| v.unwrap_or(Value::Null);
    match data {
        ColumnData::U8(n) => opt(n.map(Value::from)),
        ColumnData::I16(n) => opt(n.map(Value::from)),
        ColumnData::I32(n) => opt(n.map(Value::from)),
        ColumnData::I64(n) => opt(n.map(Value::from)),
        ColumnData::F32(f) => opt(f.map(|f| value::float(f64::from(f)))),
        // money arrives as a float; the driver gives a 4-place decimal
        ColumnData::F64(f) if matches!(ty, ColumnType::Money | ColumnType::Money4) => {
            opt(f.map(|f| value::decimal(&format!("{f:.4}"))))
        }
        ColumnData::F64(f) => opt(f.map(value::float)),
        ColumnData::Bit(b) => opt(b.map(Value::Bool)),
        ColumnData::String(s) => opt(s.map(|s| value::text(&s, max_cell))),
        ColumnData::Guid(g) => opt(g.map(|g| g.to_string().into())),
        ColumnData::Binary(b) => opt(b.map(|b| value::bytes(&b))),
        ColumnData::Numeric(n) => opt(n.map(|n| value::decimal(&numeric(n)))),
        ColumnData::Xml(x) => opt(x.map(|x| value::text(&x.to_string(), max_cell))),
        ColumnData::Date(_) => opt(chrono::NaiveDate::from_sql(&data)
            .ok()
            .flatten()
            .map(|d| d.format("%Y-%m-%d").to_string().into())),
        ColumnData::Time(_) => opt(chrono::NaiveTime::from_sql(&data).ok().flatten().map(|t| {
            let micros = i64::from(t.num_seconds_from_midnight()) * 1_000_000
                + i64::from(t.nanosecond() / 1000);
            value::time_of_day(micros).into()
        })),
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            opt(chrono::NaiveDateTime::from_sql(&data)
                .ok()
                .flatten()
                .map(|dt| value::datetime(dt).into()))
        }
        ColumnData::DateTimeOffset(_) => {
            opt(chrono::DateTime::<chrono::FixedOffset>::from_sql(&data)
                .ok()
                .flatten()
                .map(|dt| {
                    let east = dt.offset().local_minus_utc();
                    format!("{}{}", value::datetime(dt.naive_local()), offset(east)).into()
                }))
        }
    }
}

/// `+HH:MM` like Python's `isoformat()` of an aware datetime.
fn offset(east_secs: i32) -> String {
    let sign = if east_secs < 0 { '-' } else { '+' };
    let s = east_secs.unsigned_abs();
    format!("{sign}{:02}:{:02}", s / 3600, s / 60 % 60)
}

/// A `DECIMAL`/`NUMERIC` as text with its scale (`-0.50`, `12`).
fn numeric(n: Numeric) -> String {
    let scale = usize::from(n.scale());
    let sign = if n.value() < 0 { "-" } else { "" };
    let digits = n.value().unsigned_abs().to_string();
    if scale == 0 {
        return format!("{sign}{digits}");
    }
    let padded = format!("{digits:0>width$}", width = scale + 1);
    let (int, frac) = padded.split_at(padded.len() - scale);
    format!("{sign}{int}.{frac}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numerics_keep_their_scale() {
        assert_eq!(numeric(Numeric::new_with_scale(-5, 1)), "-0.5");
        assert_eq!(numeric(Numeric::new_with_scale(1050, 2)), "10.50");
        assert_eq!(numeric(Numeric::new_with_scale(12, 0)), "12");
        assert_eq!(numeric(Numeric::new_with_scale(7, 4)), "0.0007");
    }

    #[test]
    fn cells_like_pymssql() {
        let c = |ty, d| cell(ty, d, 5);
        assert_eq!(
            c(ColumnType::Money, ColumnData::F64(Some(12.34))),
            json!(12.34)
        );
        assert_eq!(c(ColumnType::Floatn, ColumnData::F64(None)), Value::Null);
        assert_eq!(
            c(ColumnType::Bitn, ColumnData::Bit(Some(true))),
            json!(true)
        );
        assert_eq!(
            c(
                ColumnType::NVarchar,
                ColumnData::String(Some("abcdefg".into()))
            ),
            json!("abcde…(+2)")
        );
        assert_eq!(offset(-(3 * 3600 + 30 * 60)), "-03:30");
    }

    #[test]
    fn params_from_json() {
        assert!(matches!(
            Param(&json!(1)).to_sql(),
            ColumnData::I64(Some(1))
        ));
        assert!(matches!(
            Param(&Value::Null).to_sql(),
            ColumnData::String(None)
        ));
        assert!(
            matches!(Param(&json!({"a": 1})).to_sql(), ColumnData::String(Some(s)) if s == "{\"a\":1}")
        );
    }
}

/// Against a live server: `OT_DB_TEST_MSSQL_URL` (`mssql://sa:pw@127.0.0.1:31433`), skipped
/// when unset. Uses the table `dbo.ot_test` of the login's default database.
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

    fn sql(sql: &str) -> Stmt {
        st(sql, &[])
    }

    const LIMITS: Limits = Limits {
        max_rows: 100,
        max_cell: 100,
        timeout: Duration::from_secs(5),
        max_bytes: 1 << 20,
    };

    #[allow(clippy::too_many_lines)] // one scenario against one server
    #[tokio::test]
    async fn mssql() {
        let Ok(url) = std::env::var("OT_DB_TEST_MSSQL_URL") else {
            return;
        };
        let mut s = Session::connect(&conn(&url), None).await.unwrap();
        s.transaction(
            false,
            &[
                sql("IF OBJECT_ID('dbo.ot_test') IS NOT NULL DROP TABLE dbo.ot_test"),
                sql(
                    "CREATE TABLE dbo.ot_test (id INT IDENTITY PRIMARY KEY, d DECIMAL(10,2), \
                     m MONEY, r REAL, f FLOAT, dt DATETIME2, dd DATE, tm TIME, \
                     dto DATETIMEOFFSET, g UNIQUEIDENTIFIER, b VARBINARY(4), s NVARCHAR(20), \
                     bt BIT, n INT NULL)",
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
                        "INSERT INTO dbo.ot_test (d, m, r, f, dt, dd, tm, dto, g, b, s, bt) \
                         VALUES (?, ?, 1.5, ?, ?, ?, ?, ?, ?, 0x6162, ?, ?)",
                        &[
                            json!("-10.50"),
                            json!("12.34"),
                            json!(2.25),
                            json!("2024-01-02 03:04:05.5"),
                            json!("2024-01-02"),
                            json!("13:14:15.000001"),
                            json!("2024-01-02 03:04:05 -03:00"),
                            json!("6F9619FF-8B86-D011-B42D-00C04FC964FF"),
                            json!("héllo"),
                            json!(true),
                        ],
                    ),
                    sql("INSERT INTO dbo.ot_test (s) VALUES ('a'), ('b'), ('c'), ('d');"),
                    sql("UPDATE dbo.ot_test SET n = 1 WHERE s IN ('a', 'b') -- trailing comment"),
                    sql("SELECT COUNT(*) AS n FROM dbo.ot_test"),
                ],
                true,
                LIMITS,
            )
            .await
            .unwrap();
        assert_eq!(ins[0].last_insert_id, Some(json!(1)));
        assert_eq!(ins[0].rows_affected, Some(1));
        assert_eq!(ins[1].rows_affected, Some(4));
        assert_eq!(ins[2].rows_affected, Some(2));
        assert_eq!(ins[2].last_insert_id, None);
        assert_eq!(ins[3].rows, vec![vec![json!(5)]]);

        let cols = "SELECT id, d, m, r, f, dt, dd, tm, dto, g, b, s, bt, n FROM dbo.ot_test \
                    WHERE id = ";
        let plain = s
            .transaction(true, &[sql(&format!("{cols}1"))], false, LIMITS)
            .await
            .unwrap();
        let bound = s
            .transaction(true, &[st(&format!("{cols}?"), &[json!(1)])], false, LIMITS)
            .await
            .unwrap();
        let expected = vec![
            json!(1),
            json!(-10.5),
            json!(12.34),
            json!(1.5),
            json!(2.25),
            json!("2024-01-02T03:04:05.500000"),
            json!("2024-01-02"),
            json!("13:14:15.000001"),
            json!("2024-01-02T03:04:05-03:00"),
            json!("6f9619ff-8b86-d011-b42d-00c04fc964ff"),
            json!("0x6162"),
            json!("héllo"),
            json!(true),
            Value::Null,
        ];
        assert_eq!(plain[0].rows, vec![expected.clone()]);
        assert_eq!(bound[0].rows, vec![expected]);
        assert_eq!(plain[0].rows_affected, None);

        let few = Limits {
            max_rows: 2,
            ..LIMITS
        };
        let page = s
            .transaction(
                true,
                &[sql("SELECT id FROM dbo.ot_test ORDER BY id")],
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
                &[sql("SELECT id FROM dbo.ot_test WHERE id < 0")],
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
                &[sql("SELECT 1"), sql("SELECT nope FROM dbo.ot_test")],
                false,
                LIMITS,
            )
            .await
            .unwrap_err();
        assert!(i == 1 && !f.broken, "{f:?}");
        s.transaction(false, &[sql("DELETE FROM dbo.ot_test")], false, LIMITS)
            .await
            .unwrap();
        let n = s
            .transaction(
                true,
                &[sql("SELECT COUNT(*) AS n FROM dbo.ot_test")],
                false,
                LIMITS,
            )
            .await
            .unwrap();
        assert_eq!(n[0].rows, vec![vec![json!(5)]]);
        s.transaction(false, &[sql("DROP TABLE dbo.ot_test")], true, LIMITS)
            .await
            .unwrap();
    }
}
