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
/// Anywhere in a statement: at least a write.
const DML_WORDS: &[&str] = &["insert", "update", "delete", "replace", "merge", "upsert"];
/// Anywhere in a statement: DDL/admin.
const DDL_WORDS: &[&str] = &[
    "truncate", "drop", "alter", "create", "grant", "revoke", "exec", "execute",
];
/// Functions that, even inside a SELECT, sleep, lock, read the server's disk, run other SQL or
/// touch other sessions: DDL/admin on every engine.
const DANGER_FUNCS: &[&str] = &[
    "sleep",
    "benchmark",
    "get_lock",
    "release_lock",
    "release_all_locks",
    "load_file",
    "master_pos_wait",
    "source_pos_wait",
    "wait_for_executed_gtid_set",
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
    "pg_promote",
    "pg_switch_wal",
    "pg_create_restore_point",
    "lo_import",
    "lo_export",
    "dblink",
    "dblink_exec",
    "set_config",
    "pg_advisory_lock",
    "pg_advisory_xact_lock",
    "query_to_xml",
    "query_to_xmlschema",
    "query_to_xml_and_xmlschema",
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
    "fts3_tokenizer",
];
/// Postgres function-name prefixes that are DDL/admin.
const PG_DANGER_PREFIXES: &[&str] = &[
    "pg_sleep",
    "pg_advisory",
    "pg_try_advisory",
    "dblink",
    "pg_create_",
    "pg_drop_",
    "pg_replication_",
    "pg_switch_",
    "pg_logical_",
    "pg_file_",
    "pg_read_",
    "pg_ls_",
    "pg_stat_reset",
    "pg_wal_replay_",
];
/// Postgres functions that write (sequences, transaction ids, notifications); `lo_*` too.
const PG_WRITE_FUNCS: &[&str] = &[
    "nextval",
    "setval",
    "txid_current",
    "pg_current_xact_id",
    "pg_notify",
    "lowrite",
];
/// Statement keywords T-SQL accepts without a `;` before them: one of these past the first word
/// starts a second statement unless its context says otherwise (see [`Stmt::second_statement`]).
const TSQL_STARTERS: &[&str] = &[
    "select",
    "insert",
    "update",
    "delete",
    "merge",
    "exec",
    "execute",
    "declare",
    "set",
    "use",
    "begin",
    "commit",
    "rollback",
    "save",
    "print",
    "raiserror",
    "waitfor",
    "dbcc",
    "kill",
    "shutdown",
    "reconfigure",
    "checkpoint",
    "backup",
    "restore",
    "revert",
    "bulk",
    "open",
    "close",
    "fetch",
    "deallocate",
    "if",
    "while",
    "return",
    "break",
    "continue",
    "goto",
    "truncate",
    "drop",
    "alter",
    "create",
    "grant",
    "revoke",
    "deny",
    "readtext",
    "writetext",
    "updatetext",
    "setuser",
    "load",
    "dump",
];
/// SQLite pragmas that only read, with or without an argument (`table_info(t)`).
const PRAGMA_READ_ARG: &[&str] = &[
    "table_info",
    "table_xinfo",
    "index_info",
    "index_xinfo",
    "index_list",
    "foreign_key_list",
    "foreign_key_check",
    "integrity_check",
    "quick_check",
    "table_list",
];
/// SQLite pragmas that only read when called without an argument.
const PRAGMA_READ: &[&str] = &[
    "database_list",
    "collation_list",
    "compile_options",
    "function_list",
    "module_list",
    "pragma_list",
    "data_version",
    "freelist_count",
    "page_count",
    "page_size",
    "max_page_count",
    "user_version",
    "application_id",
    "schema_version",
    "journal_mode",
    "journal_size_limit",
    "encoding",
    "foreign_keys",
    "auto_vacuum",
    "cache_size",
    "busy_timeout",
    "synchronous",
    "temp_store",
    "locking_mode",
    "query_only",
    "recursive_triggers",
    "secure_delete",
    "mmap_size",
    "cell_size_check",
    "defer_foreign_keys",
    "automatic_index",
    "ignore_check_constraints",
    "legacy_alter_table",
    "trusted_schema",
    "soft_heap_limit",
    "hard_heap_limit",
    "threads",
    "analysis_limit",
];
/// Name of a `U&"…"` identifier: its escapes are not decoded, so it may name anything.
const UNICODE_IDENT: &str = "\u{0}u&";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    /// Unquoted word, lower case.
    Word(String),
    /// Quoted identifier (`"x"`, `` `x` ``, `[x]`), lower case.
    Quoted(String),
    /// String literal.
    Lit,
    /// Any other character outside whitespace (digits included).
    Sym(char),
}

#[derive(Debug, Clone)]
struct Token {
    tok: Tok,
    /// Parenthesis depth (a `(` and its `)` sit at the outer depth).
    depth: usize,
    /// Char index in the SQL.
    at: usize,
}

/// One statement after [`scan`]: its tokens, comments and whitespace removed.
#[derive(Debug, Default)]
pub struct Stmt {
    toks: Vec<Token>,
    /// A MySQL/MariaDB executable comment (`/*! … */`, `/*M! … */`).
    executable_comment: bool,
}

impl Stmt {
    fn word(&self, k: usize) -> Option<&str> {
        match &self.toks.get(k)?.tok {
            Tok::Word(w) => Some(w),
            _ => None,
        }
    }

    fn is_sym(&self, k: usize, c: char) -> bool {
        self.toks.get(k).is_some_and(|t| t.tok == Tok::Sym(c))
    }

    fn words(&self) -> impl Iterator<Item = &str> {
        self.toks.iter().filter_map(|t| match &t.tok {
            Tok::Word(w) => Some(w.as_str()),
            _ => None,
        })
    }

    /// Index and name of the first word, literal (`_lit`) or quoted identifier (`_id`).
    fn first(&self) -> (usize, &str) {
        self.toks
            .iter()
            .enumerate()
            .find_map(|(k, t)| match &t.tok {
                Tok::Word(w) => Some((k, w.as_str())),
                Tok::Quoted(_) => Some((k, "_id")),
                Tok::Lit => Some((k, "_lit")),
                Tok::Sym(_) => None,
            })
            .unwrap_or((0, "?"))
    }

    fn has_meaning(&self) -> bool {
        self.toks.iter().any(|t| !matches!(t.tok, Tok::Sym(_)))
    }

    /// The keyword that starts a second T-SQL statement, which SQL Server runs without a `;`
    /// between them (`SELECT 1 EXEC p`). Routine and DDL bodies are not checked: they are
    /// DDL/admin as a whole.
    fn second_statement(&self) -> Option<&str> {
        let (first_at, first) = self.first();
        if matches!(first, "create" | "alter" | "drop") {
            return None;
        }
        let mut sets = usize::from(first == "update");
        let mut insert_sources = usize::from(first == "insert");
        for (k, t) in self.toks.iter().enumerate().skip(first_at + 1) {
            let Tok::Word(w) = &t.tok else { continue };
            if t.depth == 0 && w == "values" {
                insert_sources = 0;
            }
            if t.depth != 0 || !TSQL_STARTERS.contains(&w.as_str()) {
                continue;
            }
            let prev = self.word(k - 1).unwrap_or("");
            let after_cte = self.is_sym(k - 1, ')') && first == "with";
            let ok = match w.as_str() {
                "select" => {
                    matches!(prev, "union" | "all" | "distinct" | "intersect" | "except")
                        || after_cte
                        || insert_sources > 0
                }
                "insert" | "update" | "delete" | "merge" => prev == "then" || after_cte,
                "set" => sets > 0,
                "exec" | "execute" => insert_sources > 0,
                "fetch" => matches!(prev, "rows" | "row"),
                _ => false,
            };
            if !ok {
                return Some(w);
            }
            match w.as_str() {
                "update" => sets += 1,
                "set" => sets -= 1,
                "insert" => insert_sources += 1,
                "select" | "exec" | "execute" if insert_sources > 0 && prev != "union" => {
                    insert_sources -= 1;
                }
                _ => {}
            }
        }
        None
    }

    /// UPDATE/DELETE operations (top level or in a CTE) without a WHERE at their own depth.
    fn full_table(&self) -> bool {
        self.toks.iter().enumerate().any(|(k, t)| {
            let Tok::Word(w) = &t.tok else { return false };
            if !matches!(w.as_str(), "update" | "delete") || self.is_sym(k + 1, '(') {
                return false;
            }
            let prev = k.checked_sub(1).and_then(|p| self.word(p)).unwrap_or("");
            if matches!(
                prev,
                "for" | "key" | "do" | "then" | "on" | "no" | "before" | "after" | "of"
            ) {
                return false;
            }
            !self.toks[k + 1..]
                .iter()
                .take_while(|x| x.depth >= t.depth)
                .any(|x| x.depth == t.depth && x.tok == Tok::Word("where".into()))
        })
    }
}

/// The class a function name gives a statement on `engine`, if any.
fn function_class(engine: Engine, name: &str) -> Option<Tier> {
    if name == UNICODE_IDENT || DANGER_FUNCS.contains(&name) {
        return Some(Tier::Dangerous);
    }
    match engine {
        Engine::Postgres => {
            if PG_DANGER_PREFIXES.iter().any(|p| name.starts_with(p)) {
                Some(Tier::Dangerous)
            } else if PG_WRITE_FUNCS.contains(&name) || name.starts_with("lo_") {
                Some(Tier::Unsafe)
            } else {
                None
            }
        }
        Engine::Mssql => ((name.starts_with("xp_") || name.starts_with("sp_"))
            && !name.starts_with("sp_help"))
        .then_some(Tier::Dangerous),
        Engine::Mysql | Engine::Sqlite => None,
    }
}

/// Index of the quote closing the one at `i`, and the quoted text. A doubled quote (`]]` for
/// brackets) and, with `backslash`, `\x` stay inside.
#[allow(clippy::many_single_char_names)]
fn quoted(s: &[char], i: usize, q: char, backslash: bool) -> Result<(usize, String), SqlError> {
    let n = s.len();
    let mut text = String::new();
    let mut j = i + 1;
    while j < n {
        if backslash && s[j] == '\\' {
            if let Some(&c) = s.get(j + 1) {
                text.push(c);
            }
            j += 2;
            continue;
        }
        if s[j] == q {
            if s.get(j + 1) == Some(&q) {
                text.push(q);
                j += 2;
                continue;
            }
            return Ok((j, text));
        }
        text.push(s[j]);
        j += 1;
    }
    Err(SqlError(format!("unterminated literal {q}")))
}

/// Index just past the `*/` closing the block comment at `i` (nested on Postgres and SQL Server).
fn block_end(s: &[char], i: usize, nested: bool) -> Result<usize, SqlError> {
    let mut depth = 1;
    let mut k = i + 2;
    while k + 1 < s.len() {
        if s[k] == '*' && s[k + 1] == '/' {
            depth -= 1;
            k += 2;
            if depth == 0 {
                return Ok(k);
            }
        } else if nested && s[k] == '/' && s[k + 1] == '*' {
            depth += 1;
            k += 2;
        } else {
            k += 1;
        }
    }
    Err(SqlError("unterminated /* comment".into()))
}

fn find(s: &[char], pat: &[char], from: usize) -> Option<usize> {
    (from..=s.len().saturating_sub(pat.len())).find(|&k| s[k..].starts_with(pat))
}

struct Scanner {
    engine: Engine,
    out: Vec<Stmt>,
    cur: Stmt,
    word: String,
    word_at: usize,
    depth: usize,
}

impl Scanner {
    fn push(&mut self, tok: Tok, at: usize) {
        let depth = match tok {
            Tok::Sym('(') => {
                self.depth += 1;
                self.depth - 1
            }
            Tok::Sym(')') => {
                self.depth = self.depth.saturating_sub(1);
                self.depth
            }
            _ => self.depth,
        };
        self.cur.toks.push(Token { tok, depth, at });
    }

    fn flush(&mut self) {
        if !self.word.is_empty() {
            let w = std::mem::take(&mut self.word).to_lowercase();
            self.push(Tok::Word(w), self.word_at);
        }
    }

    fn end_statement(&mut self) {
        self.flush();
        let stmt = std::mem::take(&mut self.cur);
        if stmt.has_meaning() {
            self.out.push(stmt);
        }
        self.depth = 0;
    }

    /// Whether `c` at `i` continues or starts a word.
    fn word_char(&self, c: char) -> bool {
        c.is_alphabetic()
            || c == '_'
            || (!self.word.is_empty()
                && (c.is_numeric()
                    || c == '$'
                    || (self.engine == Engine::Mssql && matches!(c, '@' | '#'))))
    }

    #[allow(clippy::too_many_lines, clippy::many_single_char_names)]
    fn run(mut self, s: &[char]) -> Result<Vec<Stmt>, SqlError> {
        use Engine::{Mssql, Mysql, Postgres, Sqlite};
        let engine = self.engine;
        let n = s.len();
        let mut i = 0;
        while i < n {
            let c = s[i];
            let nxt = s.get(i + 1).copied();
            // MySQL: `--` starts a comment only before whitespace or a control character.
            let dashes = c == '-'
                && nxt == Some('-')
                && (engine != Mysql || s.get(i + 2).is_none_or(|&x| x <= ' '));
            if dashes || (c == '#' && engine == Mysql) {
                self.flush();
                while i < n && s[i] != '\n' && s[i] != '\r' {
                    i += 1;
                }
                continue;
            }
            if c == '/' && nxt == Some('*') {
                self.flush();
                let marker = s.get(i + 2) == Some(&'!')
                    || (s.get(i + 2).is_some_and(|m| m.eq_ignore_ascii_case(&'m'))
                        && s.get(i + 3) == Some(&'!'));
                self.cur.executable_comment |= marker;
                i = block_end(s, i, matches!(engine, Postgres | Mssql))?;
                continue;
            }
            if c == '\'' {
                // Postgres E'…' strings take backslash escapes
                let escape =
                    engine == Mysql || (engine == Postgres && self.word.eq_ignore_ascii_case("e"));
                if escape && engine == Postgres {
                    self.word.clear();
                }
                self.flush();
                let (j, _) = quoted(s, i, '\'', escape)?;
                self.push(Tok::Lit, i);
                i = j + 1;
                continue;
            }
            if c == '"' && engine == Mysql {
                self.flush();
                let (j, _) = quoted(s, i, '"', true)?;
                self.push(Tok::Lit, i);
                i = j + 1;
                continue;
            }
            if c == '"' || c == '`' || (c == '[' && matches!(engine, Mssql | Sqlite)) {
                self.flush();
                let close = if c == '[' { ']' } else { c };
                let (j, text) = quoted(s, i, close, false)?;
                let unicode = engine == Postgres
                    && c == '"'
                    && i >= 2
                    && s[i - 1] == '&'
                    && s[i - 2].eq_ignore_ascii_case(&'u');
                let name = if unicode {
                    UNICODE_IDENT.to_owned()
                } else {
                    text.to_lowercase()
                };
                self.push(Tok::Quoted(name), i);
                i = j + 1;
                continue;
            }
            if c == '$'
                && engine == Postgres
                && self.word.is_empty()
                && nxt.is_some_and(|x| x == '$' || x == '_' || x.is_alphabetic())
            {
                let mut k = i + 1;
                while k < n && (s[k].is_alphanumeric() || s[k] == '_') {
                    k += 1;
                }
                if k < n && s[k] == '$' {
                    let tag = &s[i..=k];
                    let end = find(s, tag, k + 1).ok_or_else(|| {
                        SqlError(format!(
                            "unterminated literal {}",
                            tag.iter().collect::<String>()
                        ))
                    })?;
                    self.push(Tok::Lit, i);
                    i = end + tag.len();
                    continue;
                }
            }
            if c == ';' {
                self.end_statement();
                i += 1;
                continue;
            }
            if self.word_char(c) {
                if self.word.is_empty() {
                    self.word_at = i;
                }
                self.word.push(c);
                i += 1;
                continue;
            }
            self.flush();
            if !c.is_whitespace() {
                self.push(Tok::Sym(c), i);
            }
            i += 1;
        }
        self.end_statement();
        Ok(self.out)
    }
}

/// Strips comments and literals and splits on `;` the way `engine` reads SQL: quoting, comment
/// syntax (MySQL `#` and `-- `, nested `/* */` on Postgres and SQL Server, `\r` line ends),
/// Postgres dollar quotes and `E'…'` strings.
///
/// # Errors
/// An unterminated literal or block comment.
pub fn scan(engine: Engine, sql: &str) -> Result<Vec<Stmt>, SqlError> {
    let s: Vec<char> = sql.chars().collect();
    let scanner = Scanner {
        engine,
        out: Vec::new(),
        cur: Stmt::default(),
        word: String::new(),
        word_at: 0,
        depth: 0,
    };
    scanner.run(&s)
}

/// First keyword of the first statement (`"?"` when there is none or it does not scan).
#[must_use]
pub fn first_word(engine: Engine, sql: &str) -> String {
    scan(engine, sql)
        .ok()
        .and_then(|v| v.into_iter().next())
        .map_or_else(|| "?".into(), |s| s.first().1.to_owned())
}

/// Classifies exactly one statement: the strongest of everything it does (its first keyword,
/// every DML/DDL keyword, side-effect functions, SELECT … INTO, row locks, EXPLAIN ANALYZE,
/// SQLite pragmas).
///
/// # Errors
/// Empty SQL, more than one statement (on SQL Server also without a `;` between them), or SQL
/// that does not scan.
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
    if engine == Engine::Mssql
        && let Some(w) = s.second_statement()
    {
        return Err(SqlError(format!(
            "one statement per call: {} starts another; use batch for several in one transaction",
            w.to_uppercase()
        )));
    }
    Ok(verdict(engine, &s))
}

fn verdict(engine: Engine, s: &Stmt) -> Verdict {
    let (first_at, first) = s.first();
    let read = READ_STARTS.contains(&first);
    let dml = DML_STARTS.contains(&first);
    let base = if read {
        Tier::Safe
    } else if dml {
        Tier::Unsafe
    } else {
        Tier::Dangerous
    };
    let mut v = Verdict::new(base, first, "");
    let mut raise = |class: Tier, reason: String| {
        if class > v.class {
            v.class = class;
            v.reason = reason;
        }
    };
    if s.executable_comment {
        raise(Tier::Dangerous, "executable comment /*! */".into());
    }
    for (k, t) in s.toks.iter().enumerate() {
        let name = match &t.tok {
            Tok::Word(w) => w,
            Tok::Quoted(q) if s.is_sym(k + 1, '(') => q,
            _ => continue,
        };
        if let Some(class) = function_class(engine, name) {
            let shown = if name == UNICODE_IDENT {
                "a U&\"…\" function name"
            } else {
                name
            };
            raise(class, format!("uses {shown}"));
        }
    }
    if first == "pragma"
        && let Some(reason) = pragma_write(engine, s, first_at)
    {
        raise(Tier::Dangerous, reason);
    }
    for (k, w) in s.toks.iter().enumerate().filter_map(|(k, t)| match &t.tok {
        Tok::Word(w) => Some((k, w.as_str())),
        _ => None,
    }) {
        if DDL_WORDS.contains(&w) {
            raise(Tier::Dangerous, format!("contains {}", w.to_uppercase()));
        } else if DML_WORDS.contains(&w) && !(w == "replace" && s.is_sym(k + 1, '(')) {
            raise(Tier::Unsafe, format!("contains {}", w.to_uppercase()));
        } else if w == "into" {
            let owner = s.toks[..k].iter().rev().find_map(|t| match &t.tok {
                Tok::Word(o) if o == "select" || DML_WORDS.contains(&o.as_str()) => Some(o),
                _ => None,
            });
            if owner.is_none_or(|o| o == "select") {
                raise(Tier::Dangerous, "SELECT ... INTO".into());
            }
        }
    }
    let words: Vec<&str> = s.words().collect();
    let seq = |a: &[&str]| words.windows(a.len()).any(|win| win == a);
    if seq(&["for", "update"])
        || seq(&["for", "share"])
        || seq(&["for", "no", "key", "update"])
        || seq(&["for", "key", "share"])
        || seq(&["lock", "in", "share", "mode"])
    {
        raise(Tier::Unsafe, "locks rows (FOR UPDATE/SHARE)".into());
    }
    if engine == Engine::Postgres
        && first == "explain"
        && words.iter().any(|w| matches!(*w, "analyze" | "analyse"))
    {
        raise(
            Tier::Unsafe,
            "EXPLAIN ANALYZE executes the statement".into(),
        );
    }
    if (read || dml) && first != "pragma" {
        v.full_table = s.full_table();
    }
    v
}

/// Why a PRAGMA may change something: an assignment, an argument to a pragma that is not a pure
/// query, a pragma not known to be read-only, or any PRAGMA outside SQLite.
fn pragma_write(engine: Engine, s: &Stmt, at: usize) -> Option<String> {
    if engine != Engine::Sqlite {
        return Some("PRAGMA outside SQLite".into());
    }
    if s.toks.iter().any(|t| t.tok == Tok::Sym('=')) {
        return Some("PRAGMA assignment".into());
    }
    // pragma [schema.]name [(arg)]
    let (name_at, name) = if s.is_sym(at + 2, '.') {
        (at + 3, s.word(at + 3))
    } else {
        (at + 1, s.word(at + 1))
    };
    let Some(name) = name else {
        return Some("PRAGMA without a known name".into());
    };
    if s.is_sym(name_at + 1, '(') {
        return (!PRAGMA_READ_ARG.contains(&name))
            .then(|| format!("PRAGMA {name}(…) sets a value"));
    }
    if s.toks.len() > name_at + 1 {
        return Some(format!("PRAGMA {name} with trailing tokens"));
    }
    (!PRAGMA_READ_ARG.contains(&name) && !PRAGMA_READ.contains(&name))
        .then(|| format!("PRAGMA {name} is not a known read-only pragma"))
}

/// `?` placeholders (outside literals, quoted names and comments, as [`scan`] reads them) in the
/// engine's own style: `$1…` on Postgres, `@P1…` on SQL Server; MySQL and SQLite take `?` as is.
/// SQL that does not scan is returned unchanged.
#[must_use]
pub fn placeholders(engine: Engine, sql: &str) -> String {
    let marker = match engine {
        Engine::Postgres => "$",
        Engine::Mssql => "@P",
        Engine::Mysql | Engine::Sqlite => return sql.to_owned(),
    };
    let Ok(stmts) = scan(engine, sql) else {
        return sql.to_owned();
    };
    let marks: Vec<usize> = stmts
        .iter()
        .flat_map(|s| s.toks.iter())
        .filter(|t| t.tok == Tok::Sym('?'))
        .map(|t| t.at)
        .collect();
    let mut out = String::with_capacity(sql.len() + 8);
    let mut next = 0;
    for (k, c) in sql.chars().enumerate() {
        if marks.binary_search(&k).is_ok() {
            next += 1;
            out.push_str(marker);
            out.push_str(&next.to_string());
        } else {
            out.push(c);
        }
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

    /// (engine, sql, class, `full_table`, error): the cases of the earlier Python implementation's tests.
    /// One intended change: `WITH … DELETE` without WHERE is now full-table.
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
        (Mysql, "WITH a AS (SELECT 1) DELETE FROM t", W, true, false),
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

    /// Bypasses found by review (Dec 2026) and the dialect rules behind them.
    const HARDENING: &[(Engine, &str, Tier, bool, bool)] = &[
        // quoted, schema-qualified and comment-hidden side-effect functions
        (
            Postgres,
            "select pg_catalog.\"set_config\"('application_name','demo',true)",
            X,
            false,
            false,
        ),
        (Postgres, "select --ok\r pg_sleep(0)", X, false, false),
        (Postgres, "select lo_create(0)", W, false, false),
        (Postgres, "select pg_try_advisory_lock(1)", X, false, false),
        (Postgres, "select dblink_connect('demo')", X, false, false),
        (Postgres, "select nextval('s')", W, false, false),
        (Postgres, "select currval('s')", R, false, false),
        (
            Postgres,
            "select query_to_xml('delete from t', true, true, '')",
            X,
            false,
            false,
        ),
        (Postgres, "select U&\"\\0070g_sleep\"(1)", X, false, false),
        (Postgres, "select \"sleep\" from t", R, false, false),
        // `$` continues an identifier, so `a$b$ … c$b$` is no dollar quote
        (
            Postgres,
            "select 1 as a$b$, pg_sleep(1) as x, 1 as c$b$",
            X,
            false,
            false,
        ),
        // nested comments and E'' strings read as Postgres reads them
        (
            Postgres,
            "select 1 /* /* */ ; delete from t */",
            R,
            false,
            false,
        ),
        (
            Mysql,
            "select 1 /* /* */ ; delete from t */",
            R,
            false,
            true,
        ),
        (
            Postgres,
            "select E'\\' ; select pg_sleep(1) --'",
            R,
            false,
            false,
        ),
        (
            Postgres,
            "explain (buffers, analyze) select 1",
            W,
            false,
            false,
        ),
        // MySQL: `--` needs a space after it; MariaDB executable comments
        (Mysql, "select 2--1 + sleep(0)", X, false, false),
        (Mysql, "select 1 -- sleep(0)", R, false, false),
        (Mysql, "select 1 /*M!100000 INTO @demo */", X, false, false),
        // SQL Server runs adjacent statements without `;`
        (Mssql, "SELECT 1 SELECT 2", R, false, true),
        (Mssql, "SELECT 1 EXEC dbo.example", R, false, true),
        (Mssql, "select 1 commit transaction", R, false, true),
        (Mssql, "SELECT (1) SELECT 2", R, false, true),
        (
            Mssql,
            "UPDATE t SET a = 1 WHERE id = 1 SET NOCOUNT ON",
            W,
            false,
            true,
        ),
        (Mssql, "SELECT 1 IF 1=1 SELECT 2", R, false, true),
        (
            Mssql,
            "INSERT INTO t VALUES (1) SELECT * FROM u",
            W,
            false,
            true,
        ),
        (
            Mssql,
            "SELECT * FROM a UNION ALL SELECT * FROM b",
            R,
            false,
            false,
        ),
        (
            Mssql,
            "WITH a AS (SELECT 1 x) SELECT * FROM a EXCEPT SELECT 2",
            R,
            false,
            false,
        ),
        (
            Mssql,
            "SELECT * FROM t WITH (NOLOCK) WHERE a = 1",
            R,
            false,
            false,
        ),
        (
            Mssql,
            "SELECT x FROM t ORDER BY 1 OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY",
            R,
            false,
            false,
        ),
        (Mssql, "INSERT INTO t (a) SELECT a FROM u", W, false, false),
        (
            Mssql,
            "MERGE t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = s.a \
             WHEN NOT MATCHED THEN INSERT (a) VALUES (s.a)",
            W,
            false,
            false,
        ),
        (Mssql, "SELECT sp_who()", X, false, false),
        (Mssql, "SELECT name FROM sp_helpdb", R, false, false),
        // every operation counts: the strongest verdict and any full-table DML
        (
            Postgres,
            "with x as (delete from t returning *) select * into tmp from x",
            X,
            true,
            false,
        ),
        (
            Postgres,
            "with x as (delete from t where id = 1 returning *) select * from x",
            W,
            false,
            false,
        ),
        (
            Postgres,
            "update t set a = (select 1 from u where u.id = t.id)",
            W,
            true,
            false,
        ),
        (
            Postgres,
            "insert into t values (1) on conflict (id) do update set a = 1",
            W,
            false,
            false,
        ),
        (
            Mysql,
            "insert into t values (1) on duplicate key update a = 1",
            W,
            false,
            false,
        ),
        (
            Postgres,
            "update t set a = 1 where id = 1 returning (select 1) drop",
            X,
            false,
            false,
        ),
        (
            Postgres,
            "select replace(name, 'a', 'b') from t",
            R,
            false,
            false,
        ),
        // SQLite pragmas: a whitelist of reads; any argument or assignment elsewhere writes
        (Sqlite, "pragma query_only(off)", X, false, false),
        (Sqlite, "pragma user_version(123)", X, false, false),
        (Sqlite, "pragma user_version = 123", X, false, false),
        (Sqlite, "pragma user_version", R, false, false),
        (Sqlite, "pragma main.table_info(t)", R, false, false),
        (Sqlite, "pragma optimize", X, false, false),
        (Sqlite, "select [delete] from t", R, false, false),
        (Postgres, "pragma user_version", X, false, false),
    ];

    fn check(cases: &[(Engine, &str, Tier, bool, bool)]) {
        for &(engine, sql, class, full, err) in cases {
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
    fn same_verdicts_as_the_python_guard() {
        check(CASES);
    }

    #[test]
    fn dialect_aware_hardening() {
        check(HARDENING);
    }

    #[test]
    fn reasons_name_the_strongest_operation() {
        let v = classify(Postgres, "select pg_sleep(1)").unwrap();
        assert_eq!(v.describe(), "DDL/admin (uses pg_sleep)");
        let v = classify(Mysql, "SELECT * FROM t FOR UPDATE").unwrap();
        assert_eq!(v.describe(), "write (DML) (contains UPDATE)");
        let e = classify(Mssql, "SELECT 1 EXEC dbo.example").unwrap_err();
        assert!(e.0.contains("EXEC starts another"), "{e}");
    }

    #[test]
    fn placeholders_skip_quotes_and_comments() {
        assert_eq!(
            placeholders(Postgres, "select ? , '?%' -- ?%\n, x like '%a' and y = ?"),
            "select $1 , '?%' -- ?%\n, x like '%a' and y = $2"
        );
        assert_eq!(
            placeholders(Postgres, "select $$?$$, ?"),
            "select $$?$$, $1"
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
