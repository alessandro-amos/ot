//! Catalog SQL per engine (our own read-only statements, never classified) and `describe`.

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::conn::Engine;

pub type Row = Map<String, Value>;

#[must_use]
pub fn s(r: &Row, k: &str) -> Option<String> {
    match r.get(k)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        v => Some(v.to_string()),
    }
}

#[must_use]
pub fn b(r: &Row, k: &str) -> Option<bool> {
    match r.get(k)? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => Some(n.as_f64() != Some(0.0)),
        Value::String(s) => Some(matches!(s.as_str(), "1" | "t" | "true" | "YES" | "ON")),
        _ => None,
    }
}

#[must_use]
pub fn i(r: &Row, k: &str) -> Option<i64> {
    match r.get(k)? {
        Value::Number(n) => n.as_i64().or_else(|| {
            #[allow(clippy::cast_possible_truncation)]
            n.as_f64().map(|f| f as i64)
        }),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

#[must_use]
pub fn f(r: &Row, k: &str) -> Option<f64> {
    match r.get(k)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Catalog statement kinds.
#[derive(Debug, Clone, Copy)]
pub enum Cat {
    Server,
    Databases,
    Tables,
    Find,
}

/// The engine's catalog SQL (`?` placeholders), `None` for SQLite (handled with pragmas).
#[must_use]
pub fn sql(engine: Engine, cat: Cat) -> Option<&'static str> {
    Some(match (engine, cat) {
        (Engine::Postgres, Cat::Server) => {
            "select version() as version, current_user as user, inet_server_addr()::text as host, \
             inet_server_port() as port, current_database() as database, pg_is_in_recovery() as replica"
        }
        (Engine::Postgres, Cat::Databases) => {
            "select datname as name, round(pg_database_size(datname)/1048576.0, 1) as mb from pg_database \
             where not datistemplate and datallowconn order by 1"
        }
        (Engine::Postgres, Cat::Tables) => {
            "select n.nspname as schema, c.relname as name, case c.relkind when 'r' then 'table' when 'p' then \
             'table' when 'v' then 'view' when 'm' then 'matview' when 'f' then 'foreign' end as kind, \
             greatest(c.reltuples, 0)::bigint as rows_est, round(pg_total_relation_size(c.oid)/1048576.0, 2) as mb \
             from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relkind in ('r','p','v','m','f') \
             and not c.relispartition and n.nspname not in ('pg_catalog','information_schema') and n.nspname not like 'pg_toast%' \
             and (?::text is null or n.nspname = ?) and (?::text is null or c.relname ilike ?) order by 1, 2"
        }
        (Engine::Postgres, Cat::Find) => {
            "select table_schema as schema, table_name as table, column_name as column, data_type as type \
             from information_schema.columns where table_schema not in ('pg_catalog','information_schema') \
             and (column_name ilike ? or table_name ilike ?) order by 1, 2, ordinal_position limit ?"
        }
        (Engine::Mysql, Cat::Server) => {
            "select version() as version, current_user() as user, @@hostname as host, @@port as port, \
             database() as `database`, @@read_only as read_only"
        }
        (Engine::Mysql, Cat::Databases) => {
            "select s.schema_name as name, round(sum(t.data_length + t.index_length)/1048576, 1) as mb \
             from information_schema.schemata s left join information_schema.tables t on t.table_schema = s.schema_name \
             where s.schema_name not in ('mysql','information_schema','performance_schema','sys') group by s.schema_name order by 1"
        }
        (Engine::Mysql, Cat::Tables) => {
            "select table_schema as `schema`, table_name as name, lower(replace(table_type, 'BASE ', '')) as kind, \
             table_rows as rows_est, round((data_length + index_length)/1048576, 2) as mb from information_schema.tables \
             where table_schema = coalesce(?, database()) and (? is null or 1=1) and (? is null or table_name like ?) order by 2"
        }
        (Engine::Mysql, Cat::Find) => {
            "select table_schema as `schema`, table_name as `table`, column_name as `column`, column_type as type \
             from information_schema.columns where table_schema not in ('mysql','information_schema','performance_schema','sys') \
             and (column_name like ? or table_name like ?) order by 1, 2, ordinal_position limit ?"
        }
        (Engine::Mssql, Cat::Server) => {
            "select @@version as version, suser_sname() as [user], @@servername as host, db_name() as [database]"
        }
        (Engine::Mssql, Cat::Databases) => {
            "select d.name, cast(sum(f.size) * 8 / 1024.0 as decimal(12,1)) as mb from sys.databases d \
             join sys.master_files f on f.database_id = d.database_id where d.database_id > 4 group by d.name order by 1"
        }
        (Engine::Mssql, Cat::Tables) => {
            "select s.name as [schema], o.name, case o.type when 'U' then 'table' else 'view' end as kind, \
             (select sum(p.rows) from sys.partitions p where p.object_id = o.object_id and p.index_id in (0,1)) as rows_est, \
             null as mb from sys.objects o join sys.schemas s on s.schema_id = o.schema_id where o.type in ('U','V') \
             and (? is null or s.name = ?) and (? is null or o.name like ?) order by 1, 2"
        }
        (Engine::Mssql, Cat::Find) => {
            "select top (?) table_schema as [schema], table_name as [table], column_name as [column], data_type as type \
             from information_schema.columns where column_name like ? or table_name like ? order by 1, 2, ordinal_position"
        }
        (Engine::Sqlite, _) => return None,
    })
}

/// SQL LIKE for SQLite catalog filters (case-insensitive, `%` and `_`).
#[must_use]
pub fn like(value: &str, pattern: &str) -> bool {
    fn go(v: &[char], p: &[char]) -> bool {
        match p.split_first() {
            None => v.is_empty(),
            Some(('%', rest)) => (0..=v.len()).any(|k| go(&v[k..], rest)),
            Some(('_', rest)) => !v.is_empty() && go(&v[1..], rest),
            Some((c, rest)) => v.first() == Some(c) && go(&v[1..], rest),
        }
    }
    let v: Vec<char> = value.to_lowercase().chars().collect();
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    go(&v, &p)
}

/// `"ident"` with inner quotes doubled.
#[must_use]
pub fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// `schema.table` split at the last dot.
#[must_use]
pub fn split_name(name: &str) -> (Option<&str>, &str) {
    match name.rsplit_once('.') {
        Some((s, t)) if !s.is_empty() => (Some(s), t),
        Some((_, t)) => (None, t),
        None => (None, name),
    }
}

/// One table as `describe` returns it.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct TableInfo {
    pub table: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows_est: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    // No such table
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    // With as: "ts", instead of the fields below
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<Column>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub constraints: Option<Vec<Constraint>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreign_keys: Option<Vec<ForeignKey>>,
    // Foreign keys pointing in
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referenced_by: Option<Vec<Reference>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indexes: Option<Vec<Index>>,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct Column {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    pub null: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    // mysql: PRI, UNI, MUL
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<String>,
    // sqlite: position in the primary key
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pk: Option<i64>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Constraint {
    pub name: String,
    // pk, fk, unique, check, exclude
    #[serde(rename = "type")]
    pub ty: String,
    pub def: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ForeignKey {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub column: String,
    // table(column)
    pub references: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_delete: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Reference {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_table: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_column: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub def: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Index {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub def: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pk: Option<bool>,
    // Comma-separated
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<String>,
}

#[must_use]
pub fn non_empty<T>(v: Vec<T>) -> Option<Vec<T>> {
    (!v.is_empty()).then_some(v)
}

/// Catalog queries `describe` needs, run by the caller (`?` placeholders).
pub type Query = (String, Vec<Value>);

pub mod pg {
    use super::{
        Column, Constraint, Index, Query, Reference, Row, TableInfo, b, i, non_empty, s, split_name,
    };
    use serde_json::{Value, json};

    #[must_use]
    pub fn relation(name: &str) -> Query {
        let (schema, table) = split_name(name);
        (
            "select c.oid::int as oid, n.nspname as schema, c.relname as name, obj_description(c.oid) as comment, \
             c.relkind::text as kind, greatest(c.reltuples,0)::bigint as rows_est from pg_class c join pg_namespace n on \
             n.oid = c.relnamespace where c.relname = ? and (?::text is null and pg_table_is_visible(c.oid) \
             or n.nspname = ?) limit 1"
                .into(),
            vec![json!(table), json!(schema), json!(schema)],
        )
    }

    /// Columns, constraints, incoming foreign keys and indexes of relation `oid`.
    #[must_use]
    pub fn details(oid: &Value) -> [Query; 4] {
        let q = |sql: &str| (sql.to_owned(), vec![oid.clone()]);
        [
            q(
                "select a.attname as name, format_type(a.atttypid, a.atttypmod) as type, not a.attnotnull as null, \
               pg_get_expr(d.adbin, d.adrelid) as default, col_description(a.attrelid, a.attnum) as comment \
               from pg_attribute a left join pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum \
               where a.attrelid = ? and a.attnum > 0 and not a.attisdropped order by a.attnum",
            ),
            q(
                "select conname as name, contype::text as type, pg_get_constraintdef(oid) as def from pg_constraint \
               where conrelid = ? order by contype, conname",
            ),
            q(
                "select conname as name, conrelid::regclass::text as from_table, pg_get_constraintdef(oid) as def \
               from pg_constraint where confrelid = ? and contype = 'f' order by 2",
            ),
            q(
                "select indexrelid::regclass::text as name, pg_get_indexdef(indexrelid) as def from pg_index \
               where indrelid = ? order by 1",
            ),
        ]
    }

    #[must_use]
    pub fn build(rel: &Row, [columns, constraints, incoming, indexes]: [Vec<Row>; 4]) -> TableInfo {
        let kind = s(rel, "kind").map(|k| {
            match k.as_str() {
                "r" | "p" => "table",
                "v" => "view",
                "m" => "matview",
                _ => return k,
            }
            .to_owned()
        });
        let con_type = |t: String| {
            match t.as_str() {
                "p" => "pk",
                "f" => "fk",
                "u" => "unique",
                "c" => "check",
                "x" => "exclude",
                _ => return t,
            }
            .to_owned()
        };
        TableInfo {
            table: format!(
                "{}.{}",
                s(rel, "schema").unwrap_or_default(),
                s(rel, "name").unwrap_or_default()
            ),
            kind,
            rows_est: i(rel, "rows_est"),
            comment: s(rel, "comment"),
            columns: Some(
                columns
                    .iter()
                    .map(|c| Column {
                        name: s(c, "name").unwrap_or_default(),
                        ty: s(c, "type").unwrap_or_default(),
                        null: b(c, "null").unwrap_or(true),
                        default: s(c, "default"),
                        comment: s(c, "comment"),
                        ..Column::default()
                    })
                    .collect(),
            ),
            constraints: Some(
                constraints
                    .iter()
                    .map(|c| Constraint {
                        name: s(c, "name").unwrap_or_default(),
                        ty: con_type(s(c, "type").unwrap_or_default()),
                        def: s(c, "def").unwrap_or_default(),
                    })
                    .collect(),
            ),
            referenced_by: non_empty(
                incoming
                    .iter()
                    .map(|r| Reference {
                        name: s(r, "name"),
                        from_table: s(r, "from_table"),
                        from_column: None,
                        column: None,
                        to: None,
                        def: s(r, "def"),
                    })
                    .collect(),
            ),
            indexes: non_empty(
                indexes
                    .iter()
                    .map(|x| {
                        let def = s(x, "def").unwrap_or_default();
                        let def = def.split_once(" USING ").map_or(def.as_str(), |(_, d)| d);
                        Index {
                            name: s(x, "name").unwrap_or_default(),
                            def: Some(def.to_owned()),
                            unique: None,
                            pk: None,
                            columns: None,
                        }
                    })
                    .collect(),
            ),
            ..TableInfo::default()
        }
    }
}

pub mod mysql {
    use super::{
        Column, ForeignKey, Index, Query, Reference, Row, TableInfo, b, non_empty, s, split_name,
    };
    use serde_json::json;

    /// Columns, foreign keys, incoming foreign keys, indexes.
    #[must_use]
    pub fn queries(name: &str, database: Option<&str>) -> [Query; 4] {
        let (schema, table) = split_name(name);
        let schema = schema.or(database);
        let p = || vec![json!(schema), json!(table)];
        [
            ("select column_name as name, column_type as type, is_nullable = 'YES' as `null`, column_default as `default`, \
              nullif(column_key, '') as `key`, nullif(extra, '') as extra, nullif(column_comment, '') as comment \
              from information_schema.columns where table_schema = coalesce(?, database()) and table_name = ? \
              order by ordinal_position".into(), p()),
            ("select constraint_name as name, column_name as `column`, concat(referenced_table_schema, '.', referenced_table_name, \
              '(', referenced_column_name, ')') as `references` from information_schema.key_column_usage where table_schema = \
              coalesce(?, database()) and table_name = ? and referenced_table_name is not null".into(), p()),
            ("select constraint_name as name, concat(table_schema, '.', table_name, '(', column_name, ')') as from_column, \
              referenced_column_name as `column` from information_schema.key_column_usage where referenced_table_schema = \
              coalesce(?, database()) and referenced_table_name = ?".into(), p()),
            ("select index_name as name, non_unique = 0 as `unique`, group_concat(column_name order by seq_in_index) as columns \
              from information_schema.statistics where table_schema = coalesce(?, database()) and table_name = ? \
              group by index_name, non_unique".into(), p()),
        ]
    }

    #[must_use]
    pub fn build(
        name: &str,
        database: Option<&str>,
        [cols, fks, refs, idx]: [Vec<Row>; 4],
    ) -> TableInfo {
        let (schema, table) = split_name(name);
        let schema = schema.or(database).unwrap_or("");
        TableInfo {
            table: format!("{schema}.{table}")
                .trim_start_matches('.')
                .to_owned(),
            columns: Some(
                cols.iter()
                    .map(|c| Column {
                        name: s(c, "name").unwrap_or_default(),
                        ty: s(c, "type").unwrap_or_default(),
                        null: b(c, "null").unwrap_or(true),
                        default: s(c, "default"),
                        comment: s(c, "comment"),
                        key: s(c, "key"),
                        extra: s(c, "extra"),
                        pk: None,
                    })
                    .collect(),
            ),
            foreign_keys: non_empty(
                fks.iter()
                    .map(|f| ForeignKey {
                        name: s(f, "name"),
                        column: s(f, "column").unwrap_or_default(),
                        references: s(f, "references").unwrap_or_default(),
                        on_delete: None,
                    })
                    .collect(),
            ),
            referenced_by: non_empty(
                refs.iter()
                    .map(|r| Reference {
                        name: s(r, "name"),
                        from_table: None,
                        from_column: s(r, "from_column"),
                        column: s(r, "column"),
                        to: None,
                        def: None,
                    })
                    .collect(),
            ),
            indexes: non_empty(
                idx.iter()
                    .map(|x| Index {
                        name: s(x, "name").unwrap_or_default(),
                        def: None,
                        unique: b(x, "unique"),
                        pk: None,
                        columns: s(x, "columns"),
                    })
                    .collect(),
            ),
            ..TableInfo::default()
        }
    }
}

pub mod mssql {
    use super::{
        Column, ForeignKey, Index, Query, Reference, Row, TableInfo, b, non_empty, s, split_name,
    };
    use serde_json::json;

    /// Columns, foreign keys, incoming foreign keys, indexes.
    #[must_use]
    pub fn queries(name: &str) -> [Query; 4] {
        let (schema, table) = split_name(name);
        let qualified = json!(schema.map_or_else(|| table.to_owned(), |s| format!("{s}.{table}")));
        [
            ("select column_name as name, data_type + coalesce('(' + cast(nullif(character_maximum_length, -1) as varchar) + ')', \
              case when data_type in ('decimal','numeric') then '(' + cast(numeric_precision as varchar) + ',' + \
              cast(numeric_scale as varchar) + ')' end, '') \
              as type, case is_nullable when 'YES' then 1 else 0 end as [null], column_default as [default] \
              from information_schema.columns where table_name = ? and (? is null or table_schema = ?) \
              order by ordinal_position".into(), vec![json!(table), json!(schema), json!(schema)]),
            ("select fk.name, pc.name as [column], object_schema_name(fk.referenced_object_id) + '.' + \
              object_name(fk.referenced_object_id) + '(' + rc.name + ')' as [references] from sys.foreign_keys fk \
              join sys.foreign_key_columns k on k.constraint_object_id = fk.object_id \
              join sys.columns pc on pc.object_id = k.parent_object_id and pc.column_id = k.parent_column_id \
              join sys.columns rc on rc.object_id = k.referenced_object_id and rc.column_id = k.referenced_column_id \
              where fk.parent_object_id = object_id(?)".into(), vec![qualified.clone()]),
            ("select fk.name, object_schema_name(fk.parent_object_id) + '.' + object_name(fk.parent_object_id) as from_table \
              from sys.foreign_keys fk where fk.referenced_object_id = object_id(?)".into(), vec![qualified.clone()]),
            ("select i.name, i.is_unique as [unique], i.is_primary_key as pk, stuff((select ',' + c.name from sys.index_columns ic \
              join sys.columns c on c.object_id = ic.object_id and c.column_id = ic.column_id where ic.object_id = i.object_id \
              and ic.index_id = i.index_id order by ic.key_ordinal for xml path('')), 1, 1, '') as columns \
              from sys.indexes i where i.object_id = object_id(?) and i.name is not null".into(), vec![qualified]),
        ]
    }

    #[must_use]
    pub fn build(name: &str, [cols, fks, refs, idx]: [Vec<Row>; 4]) -> TableInfo {
        TableInfo {
            table: name.to_owned(),
            columns: Some(
                cols.iter()
                    .map(|c| Column {
                        name: s(c, "name").unwrap_or_default(),
                        ty: s(c, "type").unwrap_or_default(),
                        null: b(c, "null").unwrap_or(true),
                        default: s(c, "default"),
                        ..Column::default()
                    })
                    .collect(),
            ),
            foreign_keys: non_empty(
                fks.iter()
                    .map(|f| ForeignKey {
                        name: s(f, "name"),
                        column: s(f, "column").unwrap_or_default(),
                        references: s(f, "references").unwrap_or_default(),
                        on_delete: None,
                    })
                    .collect(),
            ),
            referenced_by: non_empty(
                refs.iter()
                    .map(|r| Reference {
                        name: s(r, "name"),
                        from_table: s(r, "from_table"),
                        from_column: None,
                        column: None,
                        to: None,
                        def: None,
                    })
                    .collect(),
            ),
            indexes: non_empty(
                idx.iter()
                    .map(|x| Index {
                        name: s(x, "name").unwrap_or_default(),
                        def: None,
                        unique: b(x, "unique"),
                        pk: b(x, "pk"),
                        columns: s(x, "columns"),
                    })
                    .collect(),
            ),
            ..TableInfo::default()
        }
    }
}

const TS_NUM: &[&str] = &[
    "int", "serial", "numeric", "decimal", "real", "double", "float", "money", "number", "bit",
];
const TS_PLAIN: &[&str] = &[
    "integer",
    "int",
    "bigint",
    "smallint",
    "text",
    "boolean",
    "bool",
    "tinyint(1)",
];

/// TypeScript type of an SQL type.
#[must_use]
pub fn ts_type(sql_type: &str) -> String {
    let t = sql_type.to_lowercase();
    let (t, arr) = match t.strip_suffix("[]") {
        Some(inner) => (inner.to_owned(), true),
        None => (t, false),
    };
    let ts = if t.starts_with("bool") || t.starts_with("tinyint(1)") || t == "bit" {
        "boolean"
    } else if t.starts_with("json") {
        "unknown"
    } else if TS_NUM.iter().any(|k| t.contains(k))
        && !t.starts_with("interval")
        && !t.starts_with("point")
    {
        "number"
    } else {
        "string"
    };
    if arr {
        format!("{ts}[]")
    } else {
        ts.to_owned()
    }
}

fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cut(s: String, max: Option<usize>) -> String {
    match max {
        Some(m) if m > 0 && s.chars().count() > m => {
            format!("{}…", s.chars().take(m).collect::<String>())
        }
        _ => s,
    }
}

fn is_identifier(s: &str) -> bool {
    let mut cs = s.chars();
    cs.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && cs.all(|c| c.is_alphanumeric() || c == '_')
}

/// `FOREIGN KEY (a) REFERENCES t(b)` → `(a, "t(b)")`, single-column keys only.
fn parse_fk(def: &str) -> Option<(String, String)> {
    let rest = def.strip_prefix("FOREIGN KEY (")?;
    let (cols, rest) = rest.split_once(')')?;
    let rest = rest.strip_prefix(" REFERENCES ")?;
    let open = rest.find('(')?;
    let table = &rest[..open];
    if table.is_empty() || table.contains(char::is_whitespace) {
        return None;
    }
    let (target, _) = rest[open + 1..].split_once(')')?;
    if cols.contains(',') {
        return None;
    }
    Some((
        cols.trim_matches('"').to_owned(),
        format!("{table}({target})"),
    ))
}

/// One table as a compact TypeScript interface: what an agent needs to write a precise SELECT.
#[must_use]
pub fn as_typescript(d: &TableInfo, comment_chars: Option<usize>) -> String {
    use std::fmt::Write;
    let mut fk: Vec<(String, String)> = Vec::new();
    let mut pk: Vec<String> = Vec::new();
    for con in d.constraints.iter().flatten() {
        if con.ty == "fk"
            && let Some(pair) = parse_fk(&con.def)
        {
            fk.push(pair);
        }
    }
    for f in d.foreign_keys.iter().flatten() {
        fk.push((f.column.clone(), f.references.clone()));
    }
    for ix in d.indexes.iter().flatten() {
        if ix.pk == Some(true) || ix.name == "PRIMARY" {
            pk.extend(
                ix.columns
                    .iter()
                    .flat_map(|c| c.split(',').map(str::to_owned)),
            );
        }
    }
    for con in d.constraints.iter().flatten() {
        if con.ty == "pk" {
            let inner = con.def.split_once('(').map_or(con.def.as_str(), |(_, r)| r);
            pk.extend(
                inner
                    .trim_end_matches(')')
                    .split(',')
                    .map(|x| x.trim().trim_matches('"').to_owned()),
            );
        }
    }
    let mut head = d.table.clone();
    if let Some(n) = d.rows_est.filter(|&n| n != 0) {
        let _ = write!(head, " (~{n} rows)");
    }
    let tc = cut(squash(d.comment.as_deref().unwrap_or("")), comment_chars);
    let short = d.table.rsplit('.').next().unwrap_or(&d.table);
    let mut lines = vec![format!(
        "interface {short} {{ // {head}{}",
        if tc.is_empty() {
            String::new()
        } else {
            format!(": {tc}")
        }
    )];
    for col in d.columns.iter().flatten() {
        let opt = if col.null { "?" } else { "" };
        let mut notes: Vec<String> = if TS_PLAIN.contains(&col.ty.to_lowercase().as_str()) {
            vec![]
        } else {
            vec![col.ty.clone()]
        };
        if pk.contains(&col.name)
            || col.pk.is_some_and(|p| p != 0)
            || col.key.as_deref() == Some("PRI")
        {
            notes.insert(0, "pk".into());
        }
        if let Some((_, target)) = fk.iter().rev().find(|(c, _)| *c == col.name) {
            notes.push(format!("→ {target}"));
        }
        if let Some(c) = col.comment.as_deref().filter(|c| !c.is_empty()) {
            notes.push(cut(squash(c), comment_chars));
        }
        let key = if is_identifier(&col.name) {
            col.name.clone()
        } else {
            format!("\"{}\"", col.name)
        };
        let tail = if notes.is_empty() {
            String::new()
        } else {
            format!(" // {}", notes.join(", "))
        };
        lines.push(format!("  {key}{opt}: {};{tail}", ts_type(&col.ty)));
    }
    lines.push("}".into());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_matches_sql_wildcards() {
        assert!(like("Invoice_Items", "%invoice%"));
        assert!(like("tax_id", "%tax%"));
        assert!(like("ab", "a_"));
        assert!(!like("abc", "a_"));
    }

    #[test]
    fn ts_types() {
        assert_eq!(ts_type("integer[]"), "number[]");
        assert_eq!(ts_type("jsonb"), "unknown");
        assert_eq!(ts_type("interval"), "string");
        assert_eq!(ts_type("tinyint(1)"), "boolean");
        assert_eq!(ts_type("timestamp with time zone"), "string");
        assert_eq!(ts_type("numeric(12,2)"), "number");
    }

    #[test]
    fn pg_foreign_keys_and_primary_key_in_typescript() {
        let d = TableInfo {
            table: "public.orders".into(),
            rows_est: Some(10),
            columns: Some(vec![
                Column {
                    name: "id".into(),
                    ty: "integer".into(),
                    null: false,
                    ..Column::default()
                },
                Column {
                    name: "customer id".into(),
                    ty: "bigint".into(),
                    null: true,
                    comment: Some("who\n bought".into()),
                    ..Column::default()
                },
            ]),
            constraints: Some(vec![
                Constraint {
                    name: "p".into(),
                    ty: "pk".into(),
                    def: "PRIMARY KEY (id)".into(),
                },
                Constraint {
                    name: "f".into(),
                    ty: "fk".into(),
                    def: "FOREIGN KEY (\"customer id\") REFERENCES customer(id)".into(),
                },
            ]),
            ..TableInfo::default()
        };
        assert_eq!(
            as_typescript(&d, Some(120)),
            "interface orders { // public.orders (~10 rows)\n  id: number; // pk\n  \
             \"customer id\"?: number; // → customer(id), who bought\n}"
        );
    }
}
