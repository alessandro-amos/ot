//! Database values as JSON cells: long text cut, bytes as a hex preview, exact numbers kept exact.

use serde_json::Value;

/// Text cut to `max_cell` characters, with how much was left out.
#[must_use]
pub fn text(s: &str, max_cell: usize) -> Value {
    let len = s.chars().count();
    if len <= max_cell {
        return Value::String(s.to_owned());
    }
    let head: String = s.chars().take(max_cell).collect();
    Value::String(format!("{head}…(+{})", len - max_cell))
}

/// `0x` + the first 32 bytes in hex, plus the full length when longer.
#[must_use]
pub fn bytes(b: &[u8]) -> Value {
    use std::fmt::Write;
    let mut s = String::from("0x");
    for x in b.iter().take(32) {
        let _ = write!(s, "{x:02x}");
    }
    if b.len() > 32 {
        let _ = write!(s, "…({} bytes)", b.len());
    }
    Value::String(s)
}

/// A JSON document kept as is when short, else its text cut with `…`.
#[must_use]
pub fn json(v: Value, max_cell: usize) -> Value {
    if !(v.is_object() || v.is_array()) {
        return v;
    }
    let s = v.to_string();
    if s.chars().count() <= max_cell {
        return v;
    }
    Value::String(format!("{}…", s.chars().take(max_cell).collect::<String>()))
}

/// A decimal written as text (`-12.340`, `NaN`): an integer when integral and below 2^53, a float
/// when it has at most 15 significant digits, else the text itself.
#[must_use]
pub fn decimal(s: &str) -> Value {
    let body = s.strip_prefix('-').unwrap_or(s);
    let (int, frac) = body.split_once('.').unwrap_or((body, ""));
    let numeric = !int.is_empty()
        && int.bytes().all(|b| b.is_ascii_digit())
        && frac.bytes().all(|b| b.is_ascii_digit());
    if !numeric {
        return Value::String(s.to_owned());
    }
    if frac.bytes().all(|b| b == b'0')
        && let Ok(n) = format!("{}{int}", if s.starts_with('-') { "-" } else { "" }).parse::<i64>()
        && n.unsigned_abs() < (1 << 53)
    {
        return Value::from(n);
    }
    let digits = format!("{int}{frac}");
    let significant = digits.trim_start_matches('0').len().max(1);
    if significant <= 15
        && let Ok(f) = s.parse::<f64>()
        && let Some(n) = serde_json::Number::from_f64(f)
    {
        return Value::Number(n);
    }
    Value::String(s.to_owned())
}

/// A float as a JSON number (`NaN`/infinities as text).
#[must_use]
pub fn float(f: f64) -> Value {
    serde_json::Number::from_f64(f).map_or_else(|| Value::String(f.to_string()), Value::Number)
}

/// Seconds and microseconds of a duration as Python's `str(timedelta)`: `[-]D day[s], H:MM:SS[.ffffff]`.
#[must_use]
pub fn interval(days: i64, micros: i64) -> String {
    let total = days * 86_400_000_000 + micros;
    let d = total.div_euclid(86_400_000_000);
    let rest = total.rem_euclid(86_400_000_000);
    let (secs, us) = (rest / 1_000_000, rest % 1_000_000);
    let hms = format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    let hms = if us == 0 {
        hms
    } else {
        format!("{hms}.{us:06}")
    };
    match d {
        0 => hms,
        1 | -1 => format!("{d} day, {hms}"),
        _ => format!("{d} days, {hms}"),
    }
}

/// `HH:MM:SS[.ffffff]` like Python's `time.isoformat()`.
#[must_use]
pub fn time_of_day(micros: i64) -> String {
    let (secs, us) = (micros / 1_000_000, micros % 1_000_000);
    let hms = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    if us == 0 {
        hms
    } else {
        format!("{hms}.{us:06}")
    }
}

/// `YYYY-MM-DDTHH:MM:SS[.ffffff]` like Python's `datetime.isoformat()`.
#[must_use]
pub fn datetime(dt: chrono::NaiveDateTime) -> String {
    use chrono::Timelike;
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let us = dt.nanosecond() / 1000;
    if us == 0 {
        base
    } else {
        format!("{base}.{us:06}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decimals_like_python_conv() {
        assert_eq!(decimal("20"), json!(20));
        assert_eq!(decimal("20.000"), json!(20));
        assert_eq!(decimal("-3.50"), json!(-3.5));
        assert_eq!(decimal("10.5"), json!(10.5));
        assert_eq!(decimal("0.000001"), json!(0.000_001));
        assert_eq!(decimal("9007199254740993"), json!("9007199254740993"));
        assert_eq!(decimal("1234567890.1234567"), json!("1234567890.1234567"));
        assert_eq!(decimal("NaN"), json!("NaN"));
    }

    #[test]
    fn cells_are_cut() {
        assert_eq!(text("abcdef", 4), json!("abcd…(+2)"));
        assert_eq!(text("abc", 4), json!("abc"));
        assert_eq!(bytes(&[0xde, 0xad]), json!("0xdead"));
        assert_eq!(
            bytes(&[1; 40]),
            json!(format!("0x{}…(40 bytes)", "01".repeat(32)))
        );
        assert_eq!(json(json!({"a": "bcdef"}), 5), json!("{\"a\":…"));
        assert_eq!(json(json!([1]), 5), json!([1]));
    }

    #[test]
    fn durations_like_timedelta() {
        assert_eq!(interval(0, 3_600_000_000), "1:00:00");
        assert_eq!(interval(1, 7_200_000_000 + 5), "1 day, 2:00:00.000005");
        assert_eq!(interval(-1, 0), "-1 day, 0:00:00");
        assert_eq!(interval(0, -1_000_000), "-1 day, 23:59:59");
        assert_eq!(interval(30, 0), "30 days, 0:00:00");
        assert_eq!(time_of_day(3_723_000_001), "01:02:03.000001");
    }
}
