//! SQL classifier: what a statement does, and so the minimum tier that may run it.
//!
//! Conservative: anything it does not recognise is DDL/admin (only `dangerously-unsafe` runs it).
//! On the `safe` tier the real lock is the database's READ ONLY transaction (Postgres, MySQL,
//! SQLite); the classifier is the first fence and the error message. SQL Server has no read-only
//! transaction, so there the classifier is the lock.

use std::fmt;

use crate::conn::Engine;

/// Power of a server or connection; a statement class is the minimum tier that may run it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// Read only.
    Safe,
    /// Plus INSERT/UPDATE/DELETE/MERGE.
    Unsafe,
    /// Plus DDL, procedures, anything.
    Dangerous,
}

impl Tier {
    /// # Errors
    /// An unknown tier name.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_lowercase().as_str() {
            "safe" | "" | "read" | "readonly" => Ok(Self::Safe),
            "unsafe" | "write" => Ok(Self::Unsafe),
            "dangerously-unsafe" | "dangerously_unsafe" | "dangerous" | "ddl" => {
                Ok(Self::Dangerous)
            }
            _ => Err(format!(
                "unknown tier {s:?} (safe|unsafe|dangerously-unsafe)"
            )),
        }
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Unsafe => "unsafe",
            Self::Dangerous => "dangerously-unsafe",
        }
    }

    /// Name of the statement class whose minimum tier is `self`.
    #[must_use]
    pub fn class_name(self) -> &'static str {
        match self {
            Self::Safe => "read",
            Self::Unsafe => "write (DML)",
            Self::Dangerous => "DDL/admin",
        }
    }
}

/// What a statement does: its class (the minimum tier) and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub class: Tier,
    /// First keyword, lower case.
    pub statement: String,
    /// UPDATE/DELETE without WHERE.
    pub full_table: bool,
    pub reason: String,
}

impl Verdict {
    fn new(class: Tier, statement: &str, reason: impl Into<String>) -> Self {
        Self {
            class,
            statement: statement.to_owned(),
            full_table: false,
            reason: reason.into(),
        }
    }

    #[must_use]
    pub fn describe(&self) -> String {
        if self.reason.is_empty() {
            self.class.class_name().to_owned()
        } else {
            format!("{} ({})", self.class.class_name(), self.reason)
        }
    }
}

/// Rejected SQL: empty, several statements, or an unterminated literal/comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlError(pub String);

impl fmt::Display for SqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

const READ_STARTS: &[&str] = &[
    "select", "with", "show", "describe", "desc", "explain", "values", "table", "pragma",
];
const DML_STARTS: &[&str] = &["insert", "update", "delete", "replace", "merge", "upsert"];
const DML_WORDS: &[&str] = &[
    "insert", "update", "delete", "replace", "merge", "truncate", "drop", "alter", "create",
];
/// Functions that, even inside a SELECT, sleep, lock, read the server's disk or touch other
/// sessions. They lift the statement to DDL/admin.
const DANGER_FUNCS: &[&str] = &[
    "sleep",
    "benchmark",
    "get_lock",
    "release_lock",
    "release_all_locks",
    "load_file",
    "pg_sleep",
    "pg_sleep_for",
    "pg_sleep_until",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_read_file",
    "pg_read_binary_file",
    "pg_ls_dir",
    "pg_stat_file",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "lo_import",
    "lo_export",
    "dblink",
    "dblink_exec",
    "set_config",
    "pg_advisory_lock",
    "pg_advisory_xact_lock",
    "openrowset",
    "opendatasource",
    "openquery",
    "xp_cmdshell",
    "xp_dirtree",
    "xp_fileexist",
    "waitfor",
    "load_extension",
    "writefile",
    "readfile",
];

/// One statement after [`scan`]: its lower-case words (literals are `_lit`, quoted identifiers
/// `_id`).
#[derive(Debug, Default)]
pub struct Stmt {
    pub words: Vec<String>,
    versioned_comment: bool,
    has_equals: bool,
}

/// Index of the quote closing the one at `i`. A doubled quote (except `]`) and, with
/// `backslash`, `\x` stay inside.
#[allow(clippy::many_single_char_names)]
fn skip_quoted(s: &[char], i: usize, q: char, backslash: bool) -> Result<usize, SqlError> {
    let n = s.len();
    let mut j = i + 1;
    while j < n {
        if backslash && s[j] == '\\' {
            j += 2;
            continue;
        }
        if s[j] == q {
            if j + 1 < n && s[j + 1] == q && q != ']' {
                j += 2;
                continue;
            }
            return Ok(j);
        }
        j += 1;
    }
    Err(SqlError(format!("unterminated literal {q}")))
}

fn find(s: &[char], pat: &[char], from: usize) -> Option<usize> {
    (from..=s.len().saturating_sub(pat.len())).find(|&k| s[k..].starts_with(pat))
}

/// Strips comments and literals, splits on `;`, returns each statement's lower-case words.
/// Quoted identifiers become `_id` and literals `_lit`, so a column named `delete` is harmless.
///
/// # Errors
/// An unterminated literal or block comment.
#[allow(clippy::many_single_char_names)]
pub fn scan(engine: Engine, sql: &str) -> Result<Vec<Stmt>, SqlError> {
    let s: Vec<char> = sql.chars().collect();
    let n = s.len();
    let mysql = engine == Engine::Mysql;
    let mut out = Vec::new();
    let mut cur = Stmt::default();
    let mut word = String::new();
    let flush_word = |word: &mut String, cur: &mut Stmt| {
        if !word.is_empty() {
            cur.words.push(word.to_lowercase());
            word.clear();
        }
    };
    let mut i = 0;
    while i < n {
        let c = s[i];
        let nxt = s.get(i + 1).copied();
        if (c == '-' && nxt == Some('-')) || (c == '#' && mysql) {
            flush_word(&mut word, &mut cur);
            while i < n && s[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && nxt == Some('*') {
            flush_word(&mut word, &mut cur);
            if s.get(i + 2) == Some(&'!') {
                cur.versioned_comment = true;
            }
            let end = find(&s, &['*', '/'], i + 2)
                .ok_or_else(|| SqlError("unterminated /* comment".into()))?;
            i = end + 1;
        } else if c == '\'' || (c == '"' && mysql) {
            flush_word(&mut word, &mut cur);
            i = skip_quoted(&s, i, c, mysql)?;
            cur.words.push("_lit".into());
        } else if c == '`' || c == '"' || (c == '[' && engine == Engine::Mssql) {
            flush_word(&mut word, &mut cur);
            i = skip_quoted(&s, i, if c == '[' { ']' } else { c }, false)?;
            cur.words.push("_id".into());
        } else if c == '$'
            && engine == Engine::Postgres
            && nxt.is_some_and(|x| x == '$' || x.is_alphabetic())
        {
            let mut k = i + 1;
            while k < n && (s[k].is_alphanumeric() || s[k] == '_') {
                k += 1;
            }
            if k < n && s[k] == '$' {
                flush_word(&mut word, &mut cur);
                let tag = &s[i..=k];
                let end = find(&s, tag, k + 1).ok_or_else(|| {
                    SqlError(format!(
                        "unterminated literal {}",
                        tag.iter().collect::<String>()
                    ))
                })?;
                i = end + tag.len() - 1;
                cur.words.push("_lit".into());
            } else {
                word.push(c);
            }
        } else if c == ';' {
            flush_word(&mut word, &mut cur);
            if !cur.words.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            cur = Stmt::default();
        } else if c.is_alphabetic() || c == '_' || (c.is_numeric() && !word.is_empty()) {
            word.push(c);
        } else {
            if c == '=' {
                cur.has_equals = true;
            }
            flush_word(&mut word, &mut cur);
        }
        i += 1;
    }
    flush_word(&mut word, &mut cur);
    if !cur.words.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

/// First keyword of the first statement (`"?"` when there is none or it does not scan).
#[must_use]
pub fn first_word(engine: Engine, sql: &str) -> String {
    scan(engine, sql)
        .ok()
        .and_then(|v| v.into_iter().next())
        .and_then(|s| s.words.into_iter().next())
        .unwrap_or_else(|| "?".into())
}

/// Classifies exactly one statement.
///
/// # Errors
/// Empty SQL, more than one statement, or SQL that does not scan.
pub fn classify(engine: Engine, sql: &str) -> Result<Verdict, SqlError> {
    let mut stmts = scan(engine, sql)?;
    if stmts.is_empty() {
        return Err(SqlError("empty SQL".into()));
    }
    if stmts.len() > 1 {
        return Err(SqlError(format!(
            "one statement per call (found {}); use batch for several in one transaction",
            stmts.len()
        )));
    }
    let s = stmts.remove(0);
    let words = &s.words;
    let first = words[0].as_str();
    let has = |w: &str| words.iter().any(|x| x == w);
    let seq = |a: &[&str]| words.windows(a.len()).any(|win| win.iter().eq(a.iter()));

    if s.versioned_comment {
        return Ok(Verdict::new(
            Tier::Dangerous,
            first,
            "executable comment /*! */",
        ));
    }
    if let Some(hit) = words.iter().find(|w| DANGER_FUNCS.contains(&w.as_str())) {
        return Ok(Verdict::new(Tier::Dangerous, first, format!("uses {hit}")));
    }
    if READ_STARTS.contains(&first) {
        if first == "pragma" && s.has_equals {
            return Ok(Verdict::new(Tier::Dangerous, first, "PRAGMA assignment"));
        }
        if let Some(w) = words.iter().find(|w| DML_WORDS.contains(&w.as_str())) {
            let class = if DML_STARTS.contains(&w.as_str()) {
                Tier::Unsafe
            } else {
                Tier::Dangerous
            };
            return Ok(Verdict::new(
                class,
                first,
                format!("contains {}", w.to_uppercase()),
            ));
        }
        if has("into") {
            return Ok(Verdict::new(Tier::Dangerous, first, "SELECT ... INTO"));
        }
        if seq(&["for", "update"])
            || seq(&["for", "share"])
            || seq(&["for", "no", "key", "update"])
            || seq(&["for", "key", "share"])
            || seq(&["lock", "in", "share", "mode"])
        {
            return Ok(Verdict::new(
                Tier::Unsafe,
                first,
                "locks rows (FOR UPDATE/SHARE)",
            ));
        }
        if engine == Engine::Postgres && seq(&["explain", "analyze"]) {
            return Ok(Verdict::new(
                Tier::Unsafe,
                first,
                "EXPLAIN ANALYZE executes the statement",
            ));
        }
        return Ok(Verdict::new(Tier::Safe, first, ""));
    }
    if DML_STARTS.contains(&first) {
        let mut v = Verdict::new(Tier::Unsafe, first, "");
        v.full_table = matches!(first, "update" | "delete") && !has("where");
        return Ok(v);
    }
    Ok(Verdict::new(Tier::Dangerous, first, ""))
}

/// `?` placeholders (outside quotes and `--` comments) in the engine's own style: `$1…` on
/// Postgres, `@P1…` on SQL Server; MySQL and SQLite take `?` as is. An unterminated quote copies
/// the rest unchanged.
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn placeholders(engine: Engine, sql: &str) -> String {
    let marker = match engine {
        Engine::Postgres => "$",
        Engine::Mssql => "@P",
        Engine::Mysql | Engine::Sqlite => return sql.to_owned(),
    };
    let s: Vec<char> = sql.chars().collect();
    let n = s.len();
    let mut out = String::with_capacity(sql.len() + 8);
    let mut next = 0;
    let mut i = 0;
    while i < n {
        let c = s[i];
        if matches!(c, '\'' | '"' | '`') || (c == '[' && engine == Engine::Mssql) {
            let close = if c == '[' { ']' } else { c };
            if let Ok(j) = skip_quoted(&s, i, close, false) {
                out.extend(&s[i..=j]);
                i = j + 1;
            } else {
                out.extend(&s[i..]);
                break;
            }
            continue;
        }
        if c == '-' && s.get(i + 1) == Some(&'-') {
            let j = (i..n).find(|&k| s[k] == '\n').unwrap_or(n);
            out.extend(&s[i..j]);
            i = j;
            continue;
        }
        if c == '?' {
            next += 1;
            out.push_str(marker);
            out.push_str(&next.to_string());
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use Engine::{Mssql, Mysql, Postgres, Sqlite};
    const R: Tier = Tier::Safe;
    const W: Tier = Tier::Unsafe;
    const X: Tier = Tier::Dangerous;

    /// (engine, sql, class, `full_table`, error): the cases of codemode-tools' `tests/test_db.py`.
    const CASES: &[(Engine, &str, Tier, bool, bool)] = &[
        (Mysql, "SELECT * FROM t", R, false, false),
        (Mysql, "  -- oi\n select 1;", R, false, false),
        (Mysql, "SHOW TABLES", R, false, false),
        (Mysql, "DESC t", R, false, false),
        (Mysql, "EXPLAIN SELECT 1", R, false, false),
        (
            Mysql,
            "WITH a AS (SELECT 1) SELECT * FROM a",
            R,
            false,
            false,
        ),
        (Mysql, "SELECT 'delete from x' AS s", R, false, false),
        (Mysql, "SELECT `delete` FROM t", R, false, false),
        (Mysql, "SELECT \"drop table\" FROM t", R, false, false),
        (
            Mysql,
            "SELECT 'a\\'b; drop table x' FROM t",
            R,
            false,
            false,
        ),
        (Mysql, "SELECT 1 /*! ; DELETE FROM x */", X, false, false),
        (Mysql, "SELECT SLEEP(10)", X, false, false),
        (
            Mysql,
            "SELECT * FROM t INTO OUTFILE '/tmp/x'",
            X,
            false,
            false,
        ),
        (Mysql, "SELECT * FROM t FOR UPDATE", W, false, false),
        (Mysql, "WITH a AS (SELECT 1) DELETE FROM t", W, false, false),
        (Mysql, "SELECT 1; DROP TABLE x", R, false, true),
        (Mysql, "SELECT 1;", R, false, false),
        (Mysql, "INSERT INTO t VALUES (1)", W, false, false),
        (Mysql, "INSERT INTO t SELECT * FROM u", W, false, false),
        (Mysql, "UPDATE t SET a=1 WHERE id=2", W, false, false),
        (Mysql, "UPDATE t SET a=1", W, true, false),
        (Mysql, "DELETE FROM t", W, true, false),
        (Mysql, "REPLACE INTO t VALUES (1)", W, false, false),
        (Mysql, "DROP TABLE t", X, false, false),
        (Mysql, "ALTER TABLE t ADD c INT", X, false, false),
        (Mysql, "TRUNCATE t", X, false, false),
        (Mysql, "CREATE TABLE x (a int)", X, false, false),
        (Mysql, "GRANT ALL ON *.* TO x", X, false, false),
        (Mysql, "CALL proc()", X, false, false),
        (Mysql, "SET GLOBAL read_only=0", X, false, false),
        (Mysql, "LOCK TABLES t WRITE", X, false, false),
        (Mysql, "# comentario\nSELECT 1", R, false, false),
        (Postgres, "SELECT $$ drop table x $$", R, false, false),
        (Postgres, "SELECT $tag$ ; delete $tag$", R, false, false),
        (Postgres, "EXPLAIN ANALYZE SELECT 1", W, false, false),
        (Postgres, "SELECT pg_terminate_backend(1)", X, false, false),
        (Postgres, "SELECT * INTO nova FROM t", X, false, false),
        (
            Postgres,
            "UPDATE t SET a=1 WHERE b=2 RETURNING *",
            W,
            false,
            false,
        ),
        (Postgres, "COPY t TO '/tmp/x'", X, false, false),
        (Mssql, "SELECT [delete] FROM t", R, false, false),
        (Mssql, "EXEC xp_cmdshell 'dir'", X, false, false),
        (Mssql, "SELECT * INTO #tmp FROM t", X, false, false),
        (Mssql, "SELECT TOP 10 * FROM ORDERS", R, false, false),
        (
            Mssql,
            "MERGE INTO t USING s ON 1=1 WHEN MATCHED THEN DELETE",
            W,
            false,
            false,
        ),
        (Mysql, "", R, false, true),
        (Mysql, "SELECT 'unterminated", R, false, true),
        (Sqlite, "PRAGMA table_info(t)", R, false, false),
        (Sqlite, "PRAGMA journal_mode = DELETE", X, false, false),
        (Sqlite, "SELECT load_extension('x')", X, false, false),
    ];

    #[test]
    fn same_verdicts_as_the_python_guard() {
        for &(engine, sql, class, full, err) in CASES {
            let got = classify(engine, sql);
            if err {
                assert!(got.is_err(), "{sql:?} should be rejected, got {got:?}");
                continue;
            }
            let v = got.unwrap_or_else(|e| panic!("{sql:?}: {e}"));
            assert_eq!(v.class, class, "{sql:?}: {v:?}");
            assert_eq!(v.full_table, full, "{sql:?}");
        }
    }

    #[test]
    fn placeholders_skip_quotes_and_line_comments() {
        assert_eq!(
            placeholders(Postgres, "select ? , '?%' -- ?%\n, x like '%a' and y = ?"),
            "select $1 , '?%' -- ?%\n, x like '%a' and y = $2"
        );
        assert_eq!(placeholders(Mssql, "select [a?], ?"), "select [a?], @P1");
        assert_eq!(placeholders(Sqlite, "select ?"), "select ?");
        assert_eq!(placeholders(Postgres, "select '?"), "select '?");
    }

    #[test]
    fn tiers_parse_aliases() {
        assert_eq!(Tier::parse("DDL"), Ok(Tier::Dangerous));
        assert_eq!(Tier::parse(" write "), Ok(Tier::Unsafe));
        assert_eq!(Tier::parse(""), Ok(Tier::Safe));
        assert!(Tier::parse("root").is_err());
    }

    #[test]
    fn first_word_of_unscannable_sql() {
        assert_eq!(first_word(Postgres, "  WITH x"), "with");
        assert_eq!(first_word(Postgres, "'"), "?");
    }
}
