//! Postgres via `tokio-postgres`: READ ONLY transactions, `statement_timeout`, a portal that
//! fetches only `max_rows + 1` rows, parameters sent as text so the server infers their types
//! (like psycopg's unknown-typed strings), values decoded from the binary protocol.

use std::error::Error as _;
use std::fmt::Write as _;
use std::time::Duration;

use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use postgres_types::{Format, FromSql, IsNull, Kind, ToSql, Type, to_sql_checked};
use serde_json::Value;
use tokio_postgres::{Client, Row};

use futures_util::TryStreamExt;

use super::{Collector, Failure, Limits, Outcome, Stmt, streams};
use crate::conn::{Conn, Engine};
use crate::value;

pub struct Session {
    client: Client,
}

impl Session {
    pub async fn connect(c: &Conn, database: Option<&str>) -> Result<Self, String> {
        let mut cfg = tokio_postgres::Config::new();
        cfg.host(&c.host)
            .port(c.port)
            .connect_timeout(Duration::from_secs(15))
            .application_name("ot")
            .ssl_mode(tokio_postgres::config::SslMode::Prefer);
        if let Some(u) = &c.user {
            cfg.user(u);
        }
        if let Some(p) = c.password()? {
            cfg.password(p);
        }
        if let Some(d) = database {
            cfg.dbname(d);
        }
        // libpq's `sslmode=prefer`: TLS when the server offers it, without checking the
        // certificate (the same guarantee psycopg gave by default).
        let tls = native_tls::TlsConnector::builder()
            .danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true)
            .build()
            .map_err(|e| format!("{}: tls: {e}", c.name))?;
        let (client, connection) = cfg
            .connect(postgres_native_tls::MakeTlsConnector::new(tls))
            .await
            .map_err(|e| format!("{}: cannot connect: {}", c.name, message(&e)))?;
        tokio::spawn(connection);
        Ok(Self { client })
    }

    pub async fn transaction(
        &mut self,
        readonly: bool,
        stmts: &[Stmt],
        commit: bool,
        limits: Limits,
    ) -> Result<Vec<Outcome>, (usize, Failure)> {
        let txn = self
            .client
            .build_transaction()
            .read_only(readonly)
            .start()
            .await
            .map_err(|e| (0, failure(&e)))?;
        let ms = limits.timeout.as_millis();
        txn.batch_execute(&format!("SET LOCAL statement_timeout = {ms}"))
            .await
            .map_err(|e| (0, failure(&e)))?;
        let mut out = Vec::with_capacity(stmts.len());
        for (i, st) in stmts.iter().enumerate() {
            match run(&txn, st, readonly, limits).await {
                Ok(o) => out.push(o),
                // dropping the transaction rolls it back
                Err(e) => return Err((i, failure(&e))),
            }
        }
        let end = if commit {
            txn.commit().await
        } else {
            txn.rollback().await
        };
        end.map_err(|e| (stmts.len().saturating_sub(1), failure(&e)))?;
        Ok(out)
    }
}

async fn run(
    txn: &tokio_postgres::Transaction<'_>,
    st: &Stmt,
    readonly: bool,
    limits: Limits,
) -> Result<Outcome, tokio_postgres::Error> {
    let first = st.first_word(Engine::Postgres);
    let stmt = txn.prepare(&st.engine_sql(Engine::Postgres)).await?;
    let params: Vec<Param> = st.params.iter().map(Param).collect();
    let mut out = Outcome::default();
    let mut rows = Collector::new(limits);
    let has_rows = !stmt.columns().is_empty();
    if has_rows {
        out.columns = Some(rows.columns(stmt.columns().iter().map(tokio_postgres::Column::name)));
    }
    let decode_row = |r: &Row| -> Vec<Value> {
        (0..r.len())
            .map(|i| {
                let ty = r.columns()[i].type_();
                r.get::<_, Raw>(i)
                    .0
                    .map_or(Value::Null, |b| decode(ty, &b, limits.max_cell))
            })
            .collect()
    };
    if readonly && streams(&first) {
        // a portal fetches at most one row more than can be kept
        let portal = txn.bind_raw(&stmt, params.iter()).await?;
        let limit = i32::try_from(limits.max_rows.saturating_add(1)).unwrap_or(i32::MAX);
        let mut stream = std::pin::pin!(txn.query_portal_raw(&portal, limit).await?);
        while let Some(r) = stream.try_next().await? {
            if !rows.wants() {
                break;
            }
            let row = decode_row(&r);
            rows.push(row);
        }
    } else {
        // writes run to the end (rows_affected); rows past the budget are dropped unread
        let mut stream = std::pin::pin!(txn.query_raw(&stmt, params.iter()).await?);
        while let Some(r) = stream.try_next().await? {
            if rows.wants() {
                let row = decode_row(&r);
                rows.push(row);
            } else if readonly {
                break;
            }
        }
        if !readonly {
            out.rows_affected = stream.rows_affected();
        }
    }
    if has_rows {
        rows.finish(&mut out);
    }
    Ok(out)
}

fn message(e: &tokio_postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        let mut s = format!("{}: {}", db.severity(), db.message());
        if let Some(d) = db.detail() {
            let _ = write!(s, "\nDETAIL: {d}");
        }
        if let Some(h) = db.hint() {
            let _ = write!(s, "\nHINT: {h}");
        }
        return s;
    }
    match e.source() {
        Some(src) => format!("{e}: {src}"),
        None => e.to_string(),
    }
}

fn failure(e: &tokio_postgres::Error) -> Failure {
    if e.as_db_error().is_some() && !e.is_closed() {
        Failure::new(message(e))
    } else {
        Failure::broken(message(e))
    }
}

/// A parameter from JSON, sent in text format so the server parses it as whatever type the
/// statement needs.
#[derive(Debug)]
struct Param<'a>(&'a Value);

impl ToSql for Param<'_> {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match self.0 {
            Value::Null => return Ok(IsNull::Yes),
            Value::String(s) => out.extend_from_slice(s.as_bytes()),
            other => out.extend_from_slice(other.to_string().as_bytes()),
        }
        Ok(IsNull::No)
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, _ty: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

/// Any value's raw binary representation.
struct Raw(Option<Vec<u8>>);

impl<'a> FromSql<'a> for Raw {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(Some(raw.to_vec())))
    }

    fn from_sql_null(_ty: &Type) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(None))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

fn be<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at + N)?.try_into().ok()
}

/// 2000-01-01, the Postgres epoch.
fn epoch() -> chrono::NaiveDateTime {
    chrono::NaiveDate::from_ymd_opt(2000, 1, 1)
        .unwrap_or_default()
        .and_hms_opt(0, 0, 0)
        .unwrap_or_default()
}

/// One value from the binary protocol. Unknown types become their text when it is UTF-8, else
/// a hex preview.
fn decode(ty: &Type, b: &[u8], max_cell: usize) -> Value {
    decode_opt(ty, b, max_cell).unwrap_or_else(|| fallback(b, max_cell))
}

fn fallback(b: &[u8], max_cell: usize) -> Value {
    std::str::from_utf8(b).map_or_else(|_| value::bytes(b), |s| value::text(s, max_cell))
}

fn utf8(b: &[u8]) -> Option<&str> {
    std::str::from_utf8(b).ok()
}

fn decode_opt(ty: &Type, b: &[u8], max_cell: usize) -> Option<Value> {
    match ty.kind() {
        Kind::Array(member) => {
            return array(member, b, max_cell).map(|v| value::json(v, max_cell));
        }
        Kind::Domain(inner) => return decode_opt(inner, b, max_cell),
        Kind::Enum(_) => return Some(value::text(utf8(b)?, max_cell)),
        _ => {}
    }
    Some(match *ty {
        Type::BOOL => Value::Bool(*b.first()? != 0),
        Type::INT2 => i16::from_be_bytes(be(b, 0)?).into(),
        Type::INT4 => i32::from_be_bytes(be(b, 0)?).into(),
        Type::INT8 => i64::from_be_bytes(be(b, 0)?).into(),
        Type::OID | Type::XID | Type::CID => u32::from_be_bytes(be(b, 0)?).into(),
        Type::FLOAT4 => value::float(f64::from(f32::from_be_bytes(be(b, 0)?))),
        Type::FLOAT8 => value::float(f64::from_be_bytes(be(b, 0)?)),
        Type::NUMERIC => value::decimal(&numeric(b)?),
        Type::MONEY => {
            let cents = i64::from_be_bytes(be(b, 0)?);
            let sign = if cents < 0 { "-" } else { "" };
            let c = cents.unsigned_abs();
            value::decimal(&format!("{sign}{}.{:02}", c / 100, c % 100))
        }
        Type::TEXT
        | Type::VARCHAR
        | Type::BPCHAR
        | Type::NAME
        | Type::UNKNOWN
        | Type::XML
        | Type::CHAR
        | Type::REGCLASS
        | Type::REGPROC
        | Type::REGTYPE => value::text(utf8(b)?, max_cell),
        Type::JSON => value::json(serde_json::from_slice(b).ok()?, max_cell),
        Type::JSONB => value::json(serde_json::from_slice(b.get(1..)?).ok()?, max_cell),
        Type::UUID => {
            let h = b.get(..16)?.iter().fold(String::new(), |mut h, x| {
                let _ = write!(h, "{x:02x}");
                h
            });
            Value::String(format!(
                "{}-{}-{}-{}-{}",
                &h[..8],
                &h[8..12],
                &h[12..16],
                &h[16..20],
                &h[20..]
            ))
        }
        Type::BYTEA => value::bytes(b),
        Type::DATE => {
            let days = i32::from_be_bytes(be(b, 0)?);
            match days {
                i32::MAX => "infinity".into(),
                i32::MIN => "-infinity".into(),
                d => (epoch().date() + chrono::Duration::days(i64::from(d)))
                    .format("%Y-%m-%d")
                    .to_string()
                    .into(),
            }
        }
        Type::TIME => value::time_of_day(i64::from_be_bytes(be(b, 0)?)).into(),
        Type::TIMETZ => {
            let t = value::time_of_day(i64::from_be_bytes(be(b, 0)?));
            // seconds west of UTC
            let west = i32::from_be_bytes(be(b, 8)?);
            format!("{t}{}", offset(-west)).into()
        }
        Type::TIMESTAMP | Type::TIMESTAMPTZ => {
            let us = i64::from_be_bytes(be(b, 0)?);
            let s = match us {
                i64::MAX => "infinity".to_owned(),
                i64::MIN => "-infinity".to_owned(),
                us => value::datetime(epoch() + chrono::Duration::microseconds(us)),
            };
            if *ty == Type::TIMESTAMPTZ && us != i64::MAX && us != i64::MIN {
                format!("{s}+00:00").into()
            } else {
                s.into()
            }
        }
        Type::INTERVAL => {
            let us = i64::from_be_bytes(be(b, 0)?);
            let days = i32::from_be_bytes(be(b, 8)?);
            let months = i32::from_be_bytes(be(b, 12)?);
            value::interval(i64::from(days) + i64::from(months) * 30, us).into()
        }
        Type::INET | Type::CIDR => inet(b)?.into(),
        _ => return None,
    })
}

fn offset(east_secs: i32) -> String {
    let sign = if east_secs < 0 { '-' } else { '+' };
    let s = east_secs.unsigned_abs();
    let base = format!("{sign}{:02}:{:02}", s / 3600, s / 60 % 60);
    if s.is_multiple_of(60) {
        base
    } else {
        format!("{base}:{:02}", s % 60)
    }
}

fn array(member: &Type, b: &[u8], max_cell: usize) -> Option<Value> {
    let arr = postgres_protocol::types::array_from_sql(b).ok()?;
    let dims: Vec<usize> = arr
        .dimensions()
        .map(|d| Ok(usize::try_from(d.len).unwrap_or(0)))
        .collect()
        .ok()?;
    let flat: Vec<Value> = arr
        .values()
        .map(|v| Ok(v.map_or(Value::Null, |b| decode(member, b, max_cell))))
        .collect()
        .ok()?;
    Some(nest(&dims, &mut flat.into_iter()))
}

/// A flat array of values shaped by its dimensions (`{{1,2},{3,4}}` → `[[1,2],[3,4]]`).
fn nest(dims: &[usize], flat: &mut std::vec::IntoIter<Value>) -> Value {
    match dims {
        [] => Value::Array(vec![]),
        [n] => Value::Array(flat.take(*n).collect()),
        [n, rest @ ..] => Value::Array((0..*n).map(|_| nest(rest, flat)).collect()),
    }
}

/// `NUMERIC` binary (base-10000 digits) as decimal text with its display scale.
fn numeric(b: &[u8]) -> Option<String> {
    let ndigits = usize::from(u16::from_be_bytes(be(b, 0)?));
    let weight = i32::from(i16::from_be_bytes(be(b, 2)?));
    let sign = u16::from_be_bytes(be(b, 4)?);
    let dscale = usize::from(u16::from_be_bytes(be(b, 6)?));
    match sign {
        0xC000 => return Some("NaN".into()),
        0xD000 => return Some("Infinity".into()),
        0xF000 => return Some("-Infinity".into()),
        _ => {}
    }
    let digits: Vec<u16> = (0..ndigits)
        .map(|i| be(b, 8 + 2 * i).map(u16::from_be_bytes))
        .collect::<Option<_>>()?;
    let digit = |k: i32| -> u16 {
        usize::try_from(k)
            .ok()
            .and_then(|k| digits.get(k).copied())
            .unwrap_or(0)
    };
    let mut int = String::new();
    for k in 0..=weight {
        if int.is_empty() {
            let d = digit(k);
            if d != 0 {
                int = d.to_string();
            }
        } else {
            let _ = write!(int, "{:04}", digit(k));
        }
    }
    if int.is_empty() {
        int.push('0');
    }
    let mut frac = String::new();
    let mut k = weight + 1;
    while frac.len() < dscale {
        let _ = write!(frac, "{:04}", digit(k));
        k += 1;
    }
    frac.truncate(dscale);
    let neg = if sign == 0x4000 { "-" } else { "" };
    Some(if frac.is_empty() {
        format!("{neg}{int}")
    } else {
        format!("{neg}{int}.{frac}")
    })
}

/// psycopg's `str()` of an `ipaddress` interface (`inet`, `/32` and `/128` omitted) or network
/// (`cidr`).
fn inet(b: &[u8]) -> Option<String> {
    let family = *b.first()?;
    let bits = *b.get(1)?;
    let is_cidr = *b.get(2)? != 0;
    let addr = b.get(4..)?;
    let (ip, full): (std::net::IpAddr, u8) = if family == 2 {
        (<[u8; 4]>::try_from(addr).ok()?.into(), 32)
    } else {
        (<[u8; 16]>::try_from(addr).ok()?.into(), 128)
    };
    Some(if bits == full && !is_cidr {
        ip.to_string()
    } else {
        format!("{ip}/{bits}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(ndigits: u16, weight: i16, sign: u16, dscale: u16, d: &[u16]) -> Vec<u8> {
        let mut v = Vec::new();
        for x in [ndigits, weight.cast_unsigned(), sign, dscale] {
            v.extend(x.to_be_bytes());
        }
        for x in d {
            v.extend(x.to_be_bytes());
        }
        v
    }

    #[test]
    fn numeric_text() {
        assert_eq!(numeric(&num(2, 0, 0, 2, &[10, 5000])).unwrap(), "10.50");
        assert_eq!(numeric(&num(1, 1, 0, 0, &[2])).unwrap(), "20000");
        assert_eq!(numeric(&num(1, -1, 0x4000, 4, &[5])).unwrap(), "-0.0005");
        assert_eq!(numeric(&num(0, 0, 0, 0, &[])).unwrap(), "0");
        assert_eq!(numeric(&num(0, 0, 0xC000, 0, &[])).unwrap(), "NaN");
        assert_eq!(
            numeric(&num(3, 1, 0, 3, &[12, 3456, 7800])).unwrap(),
            "123456.780"
        );
    }

    #[test]
    fn inet_text() {
        assert_eq!(inet(&[2, 32, 0, 4, 10, 0, 0, 1]).unwrap(), "10.0.0.1");
        assert_eq!(inet(&[2, 24, 1, 4, 10, 0, 0, 0]).unwrap(), "10.0.0.0/24");
    }
}
