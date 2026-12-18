//! `[ext.db]` options: server settings and connections, with where each one came from.
//!
//! ```toml
//! [ext.db]
//! tier = "safe"            # safe | unsafe | dangerously-unsafe (exec/batch exist from unsafe up)
//! max_rows = 200
//! timeout_sec = 30
//! max_cell = 2000
//!
//! [ext.db.connections.app]
//! engine = "postgres"      # postgres | mysql | mssql | sqlite (or implied by `url`)
//! description = "what this database holds"
//! host = "127.0.0.1"       # or url = "postgres://user@host:5432/db"
//! port = 5432
//! user = "app"
//! password = "env:APP_PW"  # env:VAR | keychain:[service/]account | file:path | cmd:shell | literal
//! database = "app"
//! local = true
//! # prod = true           # capped at safe unless max_tier says otherwise
//! # max_tier = "safe"
//! # dotenv = { file = ".env", var = "DATABASE_URL" }
//! # tunnel = { kind = "ssh", host = "bastion", local_port = 15432, target = "10.0.0.5:5432" }
//! ```
//!
//! Trust: a project `.ot.toml` comes with whatever repository is opened, so it may not run
//! commands (`cmd:` secrets, tunnels), read the user's keychain (`keychain:` secrets, which it could
//! otherwise send to a host it chooses), nor change a connection the global file defines (a project
//! could otherwise lift `prod` or `max_tier`). Those come only from the global file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ot_core::config::Layer;
use serde::Deserialize;

use crate::sqlguard::Tier;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Postgres,
    Mysql,
    Mssql,
    Sqlite,
}

impl Engine {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "postgres" | "postgresql" | "pg" => Self::Postgres,
            "mysql" | "mariadb" => Self::Mysql,
            "mssql" | "sqlserver" => Self::Mssql,
            "sqlite" => Self::Sqlite,
            _ => return None,
        })
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
            Self::Mssql => "mssql",
            Self::Sqlite => "sqlite",
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Self::Postgres => 5432,
            Self::Mysql => 3306,
            Self::Mssql => 1433,
            Self::Sqlite => 0,
        }
    }
}

/// Server-wide settings.
#[derive(Debug, Clone)]
pub struct Settings {
    pub tier: Tier,
    pub max_rows: usize,
    pub timeout_sec: u64,
    pub max_cell: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            tier: Tier::Safe,
            max_rows: 200,
            timeout_sec: 30,
            max_cell: 2000,
        }
    }
}

/// One connection as written in config (after merging its files), before secrets are resolved.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    engine: Option<String>,
    description: Option<String>,
    url: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    user: Option<String>,
    password: Option<String>,
    database: Option<String>,
    path: Option<String>,
    dotenv: Option<Dotenv>,
    #[serde(default)]
    local: bool,
    #[serde(default)]
    prod: bool,
    max_tier: Option<String>,
    tunnel: Option<Tunnel>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Dotenv {
    file: Option<String>,
    var: Option<String>,
}

/// How to reach a connection that is not directly reachable; opened on first use.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Tunnel {
    /// `ssh` | `kube` | `command`
    pub kind: String,
    pub local_port: u16,
    /// ssh: `host:port` seen from `host`; kube: the remote port (or `x:port`).
    pub target: Option<String>,
    /// ssh destination (a `~/.ssh/config` alias).
    pub host: Option<String>,
    #[serde(default)]
    pub ssh_args: Vec<String>,
    pub context: Option<String>,
    pub namespace: Option<String>,
    pub resource: Option<String>,
    /// argv of a `command` tunnel.
    #[serde(default)]
    pub command: Vec<String>,
    pub wait_sec: Option<f64>,
}

/// Where a connection's options came from.
#[derive(Debug, Clone)]
pub struct Origin {
    /// Directory of the last file that set it: relative paths resolve against it.
    pub dir: PathBuf,
    pub source: PathBuf,
    /// Every file that set it is trusted (the global file).
    pub trusted: bool,
}

/// A ready-to-use connection description (secrets still unresolved: they are read on connect).
#[derive(Debug, Clone)]
pub struct Conn {
    pub name: String,
    pub engine: Engine,
    pub description: Option<String>,
    pub local: bool,
    pub prod: bool,
    pub max_tier: Option<Tier>,
    pub tunnel: Option<Tunnel>,
    /// sqlite only.
    pub path: Option<PathBuf>,
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub database: Option<String>,
    password: Option<String>,
    pub origin: Origin,
}

/// Every connection by name; one that cannot be built keeps its error.
pub type Connections = BTreeMap<String, Result<Conn, String>>;

/// Reads `[ext.db]` from each config file.
///
/// # Errors
/// Invalid server settings (a bad connection only fails that connection).
pub fn load(layers: &[(&Layer, &toml::Table)]) -> Result<(Settings, Connections), String> {
    let mut settings = Settings::default();
    let mut items: BTreeMap<String, (toml::Table, Origin, bool)> = BTreeMap::new();
    for (layer, opts) in layers {
        let dir = layer
            .path
            .parent()
            .map_or_else(PathBuf::new, Path::to_path_buf);
        for (key, value) in *opts {
            let bad = |what: &str| format!("{}: `ext.db.{key}` {what}", layer.path.display());
            match key.as_str() {
                "enabled" => {}
                "tier" => {
                    let s = value.as_str().ok_or_else(|| bad("must be a string"))?;
                    settings.tier = Tier::parse(s).map_err(|e| bad(&e))?;
                }
                "max_rows" | "timeout_sec" | "max_cell" => {
                    let n = value
                        .as_integer()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|&n| n > 0)
                        .ok_or_else(|| bad("must be a positive integer"))?;
                    match key.as_str() {
                        "max_rows" => settings.max_rows = n,
                        "timeout_sec" => settings.timeout_sec = n as u64,
                        _ => settings.max_cell = n,
                    }
                }
                "connections" => {
                    let table = value.as_table().ok_or_else(|| bad("must be a table"))?;
                    for (name, item) in table {
                        let Some(item) = item.as_table() else {
                            return Err(bad(&format!("`{name}` must be a table")));
                        };
                        let entry = items.entry(name.clone()).or_insert_with(|| {
                            let origin = Origin {
                                dir: dir.clone(),
                                source: layer.path.clone(),
                                trusted: true,
                            };
                            (toml::Table::new(), origin, false)
                        });
                        if !layer.trusted && entry.2 {
                            // Defined by the global file: keep it as the user wrote it.
                            entry.1.trusted = false;
                            entry.1.source.clone_from(&layer.path);
                            entry.0.insert("__tampered".into(), true.into());
                            continue;
                        }
                        deep_merge(&mut entry.0, item);
                        entry.1.dir.clone_from(&dir);
                        entry.1.source.clone_from(&layer.path);
                        entry.1.trusted &= layer.trusted;
                        entry.2 |= layer.trusted;
                    }
                }
                _ => {
                    return Err(bad(
                        "is unknown (tier, max_rows, timeout_sec, max_cell, connections)",
                    ));
                }
            }
        }
    }
    let conns = items
        .into_iter()
        .map(|(name, (table, origin, _))| {
            let conn = if table.contains_key("__tampered") {
                Err(format!(
                    "{name}: defined in the global config; a project file ({}) cannot change it",
                    origin.source.display()
                ))
            } else {
                Conn::build(&name, table, origin)
            };
            (name, conn)
        })
        .collect();
    Ok((settings, conns))
}

fn deep_merge(into: &mut toml::Table, from: &toml::Table) {
    for (k, v) in from {
        match (into.get_mut(k), v) {
            (Some(toml::Value::Table(a)), toml::Value::Table(b)) => deep_merge(a, b),
            _ => {
                into.insert(k.clone(), v.clone());
            }
        }
    }
}

impl Conn {
    fn build(name: &str, table: toml::Table, origin: Origin) -> Result<Self, String> {
        let item: Item = toml::Value::Table(table)
            .try_into()
            .map_err(|e: toml::de::Error| format!("{name}: {}", e.message()))?;
        let max_tier = match &item.max_tier {
            Some(t) => Some(Tier::parse(t).map_err(|e| format!("{name}: {e}"))?),
            None => item.prod.then_some(Tier::Safe),
        };
        for spec in [&item.password, &item.user].into_iter().flatten() {
            check_secret_trust(spec, &origin)?;
        }
        let mut url = item.url.clone();
        if let Some(de) = &item.dotenv {
            let path = resolve_path(&origin.dir, de.file.as_deref().unwrap_or(".env"));
            let values = read_dotenv(&path).map_err(|e| format!("{name}: {e}"))?;
            let var = de.var.as_deref().unwrap_or("DATABASE_URL");
            url = Some(
                values
                    .get(var)
                    .cloned()
                    .ok_or_else(|| format!("{name}: {var} not found in {}", path.display()))?,
            );
        }
        let parts = url
            .as_deref()
            .map(|u| url::Url::parse(u).map_err(|e| format!("{name}: bad url: {e}")))
            .transpose()?;
        let engine = item
            .engine
            .as_deref()
            .or_else(|| {
                parts
                    .as_ref()
                    .map(|p| p.scheme().split('+').next().unwrap_or(""))
            })
            .and_then(Engine::parse)
            .ok_or_else(|| format!("{name}: set engine (postgres|mysql|mssql|sqlite)"))?;
        let mut conn = Self {
            name: name.to_owned(),
            engine,
            description: item.description.filter(|d| !d.is_empty()),
            local: item.local,
            prod: item.prod,
            max_tier,
            tunnel: item.tunnel,
            path: None,
            host: String::new(),
            port: 0,
            user: None,
            database: None,
            password: None,
            origin,
        };
        if engine == Engine::Sqlite {
            let raw = sqlite_path(item.path.as_deref(), parts.as_ref());
            if raw.is_empty() {
                return Err(format!("{name}: sqlite needs `path`"));
            }
            conn.path = Some(resolve_path(&conn.origin.dir, &raw));
            return Ok(conn);
        }
        let p = parts.as_ref();
        conn.host = item
            .host
            .or_else(|| {
                p.and_then(|u| u.host_str())
                    .filter(|h| !h.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "127.0.0.1".into());
        conn.port = item
            .port
            .filter(|&n| n != 0)
            .or_else(|| p.and_then(url::Url::port))
            .unwrap_or_else(|| engine.default_port());
        conn.user = match item.user.filter(|u| !u.is_empty()) {
            Some(spec) => {
                resolve_secret(&spec, &conn.origin).map_err(|e| format!("{name}: {e}"))?
            }
            None => p.map(|u| decode(u.username())).filter(|u| !u.is_empty()),
        };
        conn.database = item.database.or_else(|| {
            p.map(|u| decode(u.path().trim_start_matches('/')))
                .filter(|d| !d.is_empty())
        });
        conn.password = item
            .password
            .or_else(|| p.and_then(url::Url::password).map(decode));
        if let Some(t) = &conn.tunnel {
            if !conn.origin.trusted {
                return Err(format!(
                    "{name}: tunnels are only allowed in the global config ({})",
                    conn.origin.source.display()
                ));
            }
            conn.host = "127.0.0.1".into();
            conn.port = t.local_port;
        }
        Ok(conn)
    }

    /// The password, resolving `env:`/`keychain:`/`file:`/`cmd:` now.
    ///
    /// # Errors
    /// The secret cannot be read.
    pub fn password(&self) -> Result<Option<String>, String> {
        match self.password.as_deref() {
            None | Some("") => Ok(self.password.clone()),
            Some(spec) => resolve_secret(spec, &self.origin),
        }
    }

    /// This connection's ceiling under a server at `server`.
    #[must_use]
    pub fn tier(&self, server: Tier) -> Tier {
        self.max_tier.map_or(server, |m| m.min(server))
    }
}

/// `path`, else the URL's: `sqlite:///relative` | `sqlite:////absolute`.
fn sqlite_path(path: Option<&str>, url: Option<&url::Url>) -> String {
    match (path, url) {
        (Some(p), _) => p.to_owned(),
        (None, Some(u)) => {
            let p = decode(u.path());
            if p.starts_with("//") {
                format!("/{}", p.trim_start_matches('/'))
            } else {
                p.trim_start_matches('/').to_owned()
            }
        }
        (None, None) => String::new(),
    }
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(b) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `~`, `$VAR` and `${VAR}` expanded (unset variables stay as written); relative to `dir`.
#[must_use]
pub fn resolve_path(dir: &Path, value: &str) -> PathBuf {
    let mut s = String::new();
    let mut rest = value;
    while let Some(i) = rest.find('$') {
        s.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let (name, len) = if let Some(inner) = after.strip_prefix('{') {
            match inner.find('}') {
                Some(j) => (&inner[..j], j + 2),
                None => ("", 0),
            }
        } else {
            let j = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..j], j)
        };
        match std::env::var(name).ok().filter(|_| !name.is_empty()) {
            Some(v) => s.push_str(&v),
            None => s.push_str(&rest[i..=i + len]),
        }
        rest = &rest[(i + 1 + len).min(rest.len())..];
    }
    s.push_str(rest);
    if let Some(tail) = s
        .strip_prefix("~/")
        .or(if s == "~" { Some("") } else { None })
        && let Some(home) = std::env::var_os("HOME")
    {
        s = PathBuf::from(home)
            .join(tail)
            .to_string_lossy()
            .into_owned();
    }
    let p = PathBuf::from(s);
    if p.is_absolute() { p } else { dir.join(p) }
}

const SECRET_KINDS: &[&str] = &["env", "keychain", "file", "cmd"];
/// Secret kinds only the global file may use.
const TRUSTED_ONLY: &[&str] = &["keychain", "cmd"];
const KEYCHAIN_SERVICE: &str = "ot";

fn check_secret_trust(spec: &str, origin: &Origin) -> Result<(), String> {
    match spec.split_once(':') {
        Some((kind, _)) if TRUSTED_ONLY.contains(&kind) && !origin.trusted => Err(format!(
            "`{kind}:` secrets are not allowed in project config ({})",
            origin.source.display()
        )),
        _ => Ok(()),
    }
}

/// `env:VAR | keychain:[service/]account | file:path | cmd:shell | literal`.
///
/// # Errors
/// A missing variable, keychain entry or file, a failing command, or a trusted-only kind from a
/// project file.
pub fn resolve_secret(spec: &str, origin: &Origin) -> Result<Option<String>, String> {
    let Some((kind, rest)) = spec
        .split_once(':')
        .filter(|(k, _)| SECRET_KINDS.contains(k))
    else {
        return Ok(Some(spec.to_owned()));
    };
    check_secret_trust(spec, origin)?;
    match kind {
        "env" => std::env::var(rest)
            .map(Some)
            .map_err(|_| format!("environment variable {rest} is not set")),
        "keychain" => keychain_get(rest).map(Some),
        "file" => std::fs::read_to_string(resolve_path(&origin.dir, rest))
            .map(|s| Some(s.trim().to_owned()))
            .map_err(|e| format!("secret file {rest}: {e}")),
        _ => {
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", rest])
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("secret command: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                return Err(format!(
                    "secret command failed: {}",
                    err.trim().chars().take(300).collect::<String>()
                ));
            }
            Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned()))
        }
    }
}

fn keychain_get(reference: &str) -> Result<String, String> {
    let (service, account) = match reference.rsplit_once('/') {
        Some((s, a)) if !s.is_empty() => (s, a),
        Some((_, a)) => (KEYCHAIN_SERVICE, a),
        None => (KEYCHAIN_SERVICE, reference),
    };
    let out = if cfg!(target_os = "macos") {
        std::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", service, "-a", account, "-w"])
            .output()
    } else {
        std::process::Command::new("secret-tool")
            .args(["lookup", "service", service, "account", account])
            .output()
    };
    match out {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout)
            .trim_end_matches('\n')
            .to_owned()),
        _ => Err(format!(
            "secret {service}/{account} not found in the keychain"
        )),
    }
}

/// `KEY=value` lines; `export `, quotes and ` #` comments handled like shells do.
///
/// # Errors
/// The file cannot be read.
pub fn read_dotenv(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || !line.contains('=') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (k, v) = line.split_once('=').unwrap_or((line, ""));
        let mut v = v.trim();
        let b = v.as_bytes();
        if b.len() >= 2 && b[0] == b[b.len() - 1] && matches!(b[0], b'\'' | b'"') {
            v = &v[1..v.len() - 1];
        } else if let Some((head, _)) = v.split_once(" #") {
            v = head.trim_end();
        }
        out.insert(k.trim().to_owned(), v.to_owned());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(path: &str, trusted: bool, text: &str) -> (Layer, toml::Table) {
        let opts: toml::Table = text.parse().unwrap();
        let l = Layer {
            path: PathBuf::from(path),
            trusted,
            extensions: BTreeMap::new(),
        };
        (l, opts)
    }

    fn load_layers(ls: &[(Layer, toml::Table)]) -> (Settings, Connections) {
        let refs: Vec<_> = ls.iter().map(|(l, o)| (l, o)).collect();
        load(&refs).unwrap()
    }

    #[test]
    fn project_files_cannot_run_commands_tunnel_or_touch_global_connections() {
        let (s, conns) = load_layers(&[
            layer(
                "/home/u/.config/ot/config.toml",
                true,
                r#"max_rows = 5
                [connections.a]
                engine = "sqlite"
                path = "a.db"
                [connections.prod]
                engine = "postgres"
                password = "keychain:svc/prod"
                prod = true
                tunnel = { kind = "ssh", host = "h", local_port = 15432, target = "x:5432" }"#,
            ),
            layer(
                "/repo/.ot.toml",
                false,
                r#"tier = "unsafe"
                [connections.b]
                engine = "postgres"
                password = "cmd:echo hi"
                [connections.c]
                engine = "postgres"
                tunnel = { kind = "ssh", host = "h", local_port = 1, target = "x:1" }
                [connections.d]
                engine = "postgres"
                password = "keychain:svc/prod"
                [connections.e]
                engine = "postgres"
                password = "env:CMT_T_PW"
                [connections.prod]
                max_tier = "dangerously-unsafe""#,
            ),
        ]);
        assert_eq!(s.max_rows, 5);
        assert_eq!(s.tier, Tier::Unsafe);
        let a = conns["a"].as_ref().unwrap();
        assert_eq!(
            a.path.as_deref(),
            Some(Path::new("/home/u/.config/ot/a.db"))
        );
        assert!(a.origin.trusted);
        let err = |n: &str| conns[n].as_ref().unwrap_err().clone();
        assert!(
            err("b").contains("`cmd:` secrets are not allowed"),
            "{}",
            err("b")
        );
        assert!(err("c").contains("tunnels are only allowed in the global config"));
        assert!(err("d").contains("`keychain:` secrets are not allowed"));
        assert!(err("prod").contains("cannot change it"), "{}", err("prod"));
        let e = conns["e"].as_ref().unwrap();
        assert!(!e.origin.trusted);
        assert_eq!(e.password, Some("env:CMT_T_PW".into()));
        assert!(resolve_secret("cmd:echo hi", &e.origin).is_err());
        assert_eq!(
            resolve_secret("plain", &e.origin).unwrap().as_deref(),
            Some("plain")
        );
    }

    #[test]
    fn global_connection_keeps_tunnel_and_prod_cap() {
        let (_, conns) = load_layers(&[layer(
            "/g/config.toml",
            true,
            r#"tier = "dangerously-unsafe"
            [connections.prod]
            url = "postgres://readonly@db.internal:5432/app"
            prod = true
            tunnel = { kind = "ssh", host = "bastion", local_port = 15432, target = "10.0.0.5:5432" }"#,
        )]);
        let c = conns["prod"].as_ref().unwrap();
        assert_eq!((c.host.as_str(), c.port), ("127.0.0.1", 15432));
        assert_eq!(c.tier(Tier::Dangerous), Tier::Safe, "prod caps at safe");
        assert_eq!(c.user.as_deref(), Some("readonly"));
        assert_eq!(c.database.as_deref(), Some("app"));
    }

    #[test]
    fn url_dotenv_and_sqlite_urls() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join(".env"),
            "# x\nDATABASE_URL=\"postgres://u:p%40ss@db.local:6543/app\"\n",
        )
        .unwrap();
        let cfg = d.path().join(".ot.toml");
        let (_, conns) = load_layers(&[layer(
            cfg.to_str().unwrap(),
            false,
            r#"[connections.x]
            dotenv = {}
            [connections.p]
            url = "mysql://r@h/db"
            prod = true
            [connections.s]
            url = "sqlite:////tmp/abs.db"
            [connections.r]
            url = "sqlite:///rel.db""#,
        )]);
        let x = conns["x"].as_ref().unwrap();
        assert_eq!(
            (
                x.engine,
                x.host.as_str(),
                x.port,
                x.user.as_deref(),
                x.database.as_deref()
            ),
            (Engine::Postgres, "db.local", 6543, Some("u"), Some("app"))
        );
        assert_eq!(x.password().unwrap().as_deref(), Some("p@ss"));
        let p = conns["p"].as_ref().unwrap();
        assert_eq!(
            (p.engine, p.port, p.max_tier),
            (Engine::Mysql, 3306, Some(Tier::Safe))
        );
        assert_eq!(
            conns["s"].as_ref().unwrap().path.as_deref(),
            Some(Path::new("/tmp/abs.db"))
        );
        assert_eq!(
            conns["r"].as_ref().unwrap().path.as_deref(),
            Some(d.path().join("rel.db").as_path())
        );
    }

    #[test]
    fn unknown_keys_and_bad_values_are_reported() {
        let (_, conns) = load_layers(&[layer(
            "/g.toml",
            true,
            "[connections.a]\nengine = \"postgres\"\nprdo = true\n[connections.b]\nengine = \"oracle\"",
        )]);
        assert!(conns["a"].as_ref().unwrap_err().contains("prdo"));
        assert!(conns["b"].as_ref().unwrap_err().contains("set engine"));
        let (l, o) = layer("/g.toml", true, "tier = \"root\"");
        assert!(load(&[(&l, &o)]).unwrap_err().contains("unknown tier"));
        let (l, o) = layer("/g.toml", true, "maxRows = 3");
        assert!(load(&[(&l, &o)]).unwrap_err().contains("unknown"));
    }

    #[test]
    fn paths_expand_home_and_vars() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            resolve_path(Path::new("/x"), "~/a"),
            PathBuf::from(&home).join("a")
        );
        assert_eq!(
            resolve_path(Path::new("/x"), "$HOME/b"),
            PathBuf::from(format!("{home}/b"))
        );
        assert_eq!(
            resolve_path(Path::new("/x"), "${OT_SURELY_UNSET}/c"),
            PathBuf::from("/x/${OT_SURELY_UNSET}/c")
        );
        assert_eq!(
            resolve_path(Path::new("/x"), "rel"),
            PathBuf::from("/x/rel")
        );
    }
}
