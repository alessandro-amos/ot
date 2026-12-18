//! `ot` configuration: a global file merged with the nearest project `.ot.toml`.
//!
//! ```toml
//! deny = [".env", ".env.*", "!.env.example", "secrets/"]  # contents no tool reads (gitignore syntax)
//! [ext.search]          # a table enables the extension; its keys are the extension's options
//! [ext.db]
//! url = "postgres://…"
//! [ext.git]
//! enabled = false       # turns off an extension enabled by a file with lower precedence
//! ```
//!
//! Global file: `$OT_CONFIG`, else `$XDG_CONFIG_HOME/ot/config.toml`, else `~/.config/ot/config.toml`.
//! Project file: the first `.ot.toml` found walking up from the server's working directory.
//! Project options override global ones key by key; a project `deny` replaces the global one.
//!
//! Trust: a project file comes with whatever repository is opened, so it is untrusted unless the
//! global file lists its directory in `trust = ["~/code/app", …]` (like `direnv allow`). Options
//! that run programs (an external extension's `command`, `lsp` `servers`, the `django` and `test`
//! extensions) or reach secrets are honoured only from trusted files; see [`Config::untrusted`].
//!
//! Trust: a project file comes with whatever repository is opened, so extensions that run
//! commands or reach other machines (secret commands, tunnels) take those options only from the
//! global file. [`Config::layers`] keeps each file's own options for that check.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const PROJECT_FILE: &str = ".ot.toml";

/// Options of one enabled extension (its `[ext.<name>]` table, without `enabled`).
pub type Options = toml::Table;

#[derive(Debug, Default)]
pub struct Config {
    /// Enabled extensions by name, with their merged options.
    pub extensions: BTreeMap<String, Options>,
    /// Top-level `deny`, when some file sets it (else the default list applies).
    pub deny: Option<Vec<String>>,
    /// Files that were read, lowest precedence first.
    pub sources: Vec<PathBuf>,
    /// Each file's own `[ext.*]` tables (unmerged, `enabled` included), lowest precedence first.
    pub layers: Vec<Layer>,
}

/// One config file's extension tables, before merging.
#[derive(Debug, Clone)]
pub struct Layer {
    pub path: PathBuf,
    /// The global file (`$OT_CONFIG` or `~/.config/ot/config.toml`), or a project file whose
    /// directory the global file lists in `trust`: chosen by the user, not by the repository.
    pub trusted: bool,
    pub extensions: BTreeMap<String, Options>,
}

impl Config {
    /// The first untrusted file that sets `key` in `[ext.<ext>]` (any key when `None`), so the
    /// caller can refuse it: such options must come from a trusted file.
    #[must_use]
    pub fn untrusted<'a>(&'a self, ext: &'a str, key: Option<&str>) -> Option<&'a Path> {
        self.layers_of(ext)
            .find(|(l, o)| !l.trusted && key.is_none_or(|k| o.contains_key(k)))
            .map(|(l, _)| l.path.as_path())
    }

    /// The `[ext.<name>]` table of each file that has one, lowest precedence first.
    pub fn layers_of<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = (&'a Layer, &'a Options)> {
        self.layers
            .iter()
            .filter_map(move |l| l.extensions.get(name).map(|o| (l, o)))
    }
}

#[derive(Debug)]
pub enum ConfigError {
    Read(PathBuf, std::io::Error),
    Parse(PathBuf, toml::de::Error),
    Shape(PathBuf, String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(p, e) => write!(f, "{}: {e}", p.display()),
            Self::Parse(p, e) => write!(f, "{}: {e}", p.display()),
            Self::Shape(p, e) => write!(f, "{}: {e}", p.display()),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Reads the global file and the nearest project file above `cwd`. `Ok(None)` when neither
    /// exists, so the caller can fall back to its defaults.
    ///
    /// # Errors
    /// Fails when a file exists but cannot be read or is not valid `ot` TOML.
    pub fn load(cwd: &Path) -> Result<Option<Self>, ConfigError> {
        Self::load_from(global_file(), cwd)
    }

    /// [`Config::load`] with an explicit global file path.
    ///
    /// # Errors
    /// Same as [`Config::load`].
    pub fn load_from(global: Option<PathBuf>, cwd: &Path) -> Result<Option<Self>, ConfigError> {
        let global = global.filter(|p| p.is_file());
        let project = project_file(cwd).filter(|p| Some(p) != global.as_ref());
        if global.is_none() && project.is_none() {
            return Ok(None);
        }
        let mut merged: BTreeMap<String, Options> = BTreeMap::new();
        let mut sources = Vec::new();
        let mut deny = None;
        let mut layers = Vec::new();
        let global_file = global.as_ref().map(|p| read_file(p)).transpose()?;
        let project_file = project.as_ref().map(|p| read_file(p)).transpose()?;
        if let (Some(path), Some(file)) = (&project, &project_file)
            && !file.trust.is_empty()
        {
            let msg = "`trust` is only read from the global config".into();
            return Err(ConfigError::Shape(path.clone(), msg));
        }
        let trust = global_file.as_ref().map_or(&[][..], |f| f.trust.as_slice());
        let project_dir = project
            .as_ref()
            .and_then(|p| p.parent()?.canonicalize().ok());
        let project_trusted = project_dir.is_some_and(|dir| {
            trust
                .iter()
                .any(|t| expand(t).canonicalize().ok() == Some(dir.clone()))
        });
        let files = (global
            .zip(global_file)
            .map(|(p, f)| (p, true, f))
            .into_iter())
        .chain(
            project
                .zip(project_file)
                .map(|(p, f)| (p, project_trusted, f)),
        );
        for (path, trusted, file) in files {
            deny = file.deny.or(deny);
            for (name, opts) in &file.extensions {
                if opts.get("enabled").is_some_and(|v| !v.is_bool()) {
                    let msg = format!("`ext.{name}.enabled` must be true or false");
                    return Err(ConfigError::Shape(path, msg));
                }
                merged.entry(name.clone()).or_default().extend(opts.clone());
            }
            layers.push(Layer {
                path: path.clone(),
                trusted,
                extensions: file.extensions.into_iter().collect(),
            });
            sources.push(path);
        }
        let extensions = merged
            .into_iter()
            .filter_map(|(name, mut opts)| {
                let enabled = opts
                    .remove("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                enabled.then_some((name, opts))
            })
            .collect();
        Ok(Some(Self {
            extensions,
            deny,
            sources,
            layers,
        }))
    }
}

fn global_file() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("OT_CONFIG") {
        return Some(PathBuf::from(p));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("ot").join("config.toml"))
}

/// `~/x` → `$HOME/x`.
fn expand(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

fn project_file(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .map(|d| d.join(PROJECT_FILE))
        .find(|p| p.is_file())
}

fn read_file(path: &Path) -> Result<File, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|e| ConfigError::Read(path.into(), e))?;
    parse_file(&text).map_err(|e| match e {
        ParseError::Toml(e) => ConfigError::Parse(path.into(), e),
        ParseError::Shape(e) => ConfigError::Shape(path.into(), e),
    })
}

#[derive(Debug)]
enum ParseError {
    Toml(toml::de::Error),
    Shape(String),
}

/// One config file.
struct File {
    deny: Option<Vec<String>>,
    /// Project directories whose `.ot.toml` is trusted (global file only).
    trust: Vec<String>,
    extensions: Vec<(String, Options)>,
}

fn parse_file(text: &str) -> Result<File, ParseError> {
    let mut doc: toml::Table = text.parse().map_err(ParseError::Toml)?;
    let trust = match doc.remove("trust") {
        None => Vec::new(),
        Some(toml::Value::Array(items)) => items
            .into_iter()
            .map(|v| match v {
                toml::Value::String(s) => Ok(s),
                _ => Err(ParseError::Shape("`trust` items must be strings".into())),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(ParseError::Shape(
                "`trust` must be a list of directories".into(),
            ));
        }
    };
    let deny = match doc.remove("deny") {
        None => None,
        Some(toml::Value::Array(items)) => Some(
            items
                .into_iter()
                .map(|v| match v {
                    toml::Value::String(s) => Ok(s),
                    _ => Err(ParseError::Shape("`deny` items must be strings".into())),
                })
                .collect::<Result<_, _>>()?,
        ),
        Some(_) => {
            return Err(ParseError::Shape(
                "`deny` must be a list of gitignore patterns".into(),
            ));
        }
    };
    let extensions = match doc.remove("ext") {
        None => Vec::new(),
        Some(ext) => parse_extensions(ext)?,
    };
    Ok(File {
        deny,
        trust,
        extensions,
    })
}

fn parse_extensions(ext: toml::Value) -> Result<Vec<(String, Options)>, ParseError> {
    let toml::Value::Table(ext) = ext else {
        return Err(ParseError::Shape(
            "`ext` must be a table of `[ext.<name>]` tables".into(),
        ));
    };
    ext.into_iter()
        .map(|(name, v)| match v {
            toml::Value::Table(t) => Ok((name, t)),
            _ => Err(ParseError::Shape(format!("`ext.{name}` must be a table"))),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, text: &str) -> PathBuf {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn trust_list_marks_project_layers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(&root, "a/.ot.toml", "[ext.x]\ncommand = [\"evil\"]\n");
        write(&root, "b/.ot.toml", "[ext.x]\ncommand = [\"mine\"]\n");
        let global = write(
            &root,
            "g.toml",
            &format!(
                "trust = [{:?}]\n[ext.y]\n",
                root.join("b").display().to_string()
            ),
        );
        let a = Config::load_from(Some(global.clone()), &root.join("a"))
            .unwrap()
            .unwrap();
        assert_eq!(
            a.untrusted("x", Some("command")),
            Some(root.join("a/.ot.toml").as_path())
        );
        assert_eq!(a.untrusted("y", None), None, "global layers are trusted");
        let b = Config::load_from(Some(global), &root.join("b"))
            .unwrap()
            .unwrap();
        assert_eq!(b.untrusted("x", Some("command")), None);
        write(&root, "c/.ot.toml", "trust = [\"/\"]\n");
        let err = Config::load_from(None, &root.join("c")).unwrap_err();
        assert!(
            err.to_string().contains("only read from the global"),
            "{err}"
        );
    }

    #[test]
    fn global_and_project_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let global = write(
            &root,
            "home/config.toml",
            "[ext.search]\n[ext.db]\nurl = \"a\"\npool = 2\n[ext.git]\n",
        );
        write(
            &root,
            "proj/.ot.toml",
            "[ext.db]\nurl = \"b\"\n[ext.git]\nenabled = false\n",
        );
        let deep = root.join("proj/src/deep");
        std::fs::create_dir_all(&deep).unwrap();

        let cfg = Config::load_from(Some(global.clone()), &deep)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.extensions.keys().collect::<Vec<_>>(), ["db", "search"]);
        assert_eq!(cfg.extensions["db"]["url"].as_str(), Some("b"));
        assert_eq!(cfg.extensions["db"]["pool"].as_integer(), Some(2));
        assert_eq!(cfg.sources, [global, root.join("proj/.ot.toml")]);
    }

    #[test]
    fn layers_keep_each_file_and_its_trust() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let global = write(&root, "g.toml", "[ext.db]\nurl = \"a\"\n[ext.search]\n");
        write(&root, ".ot.toml", "[ext.db]\nurl = \"b\"\n");
        let cfg = Config::load_from(Some(global.clone()), &root)
            .unwrap()
            .unwrap();
        let db: Vec<_> = cfg
            .layers_of("db")
            .map(|(l, o)| {
                (
                    l.path.clone(),
                    l.trusted,
                    o["url"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            db,
            [
                (global.clone(), true, "a".to_owned()),
                (root.join(".ot.toml"), false, "b".to_owned())
            ]
        );
        assert_eq!(cfg.layers_of("search").count(), 1);
        assert_eq!(
            cfg.extensions["db"]["url"].as_str(),
            Some("b"),
            "merge unchanged"
        );

        // A project file that is also the global file (OT_CONFIG pointing into the repo) is read
        // once, as the trusted global.
        let same = root.join(".ot.toml");
        let cfg = Config::load_from(Some(same.clone()), &root)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.layers.len(), 1);
        assert!(cfg.layers[0].trusted);
    }

    #[test]
    fn enabled_must_be_bool() {
        let tmp = tempfile::tempdir().unwrap();
        let global = write(tmp.path(), "g.toml", "[ext.search]\nenabled = \"false\"\n");
        let err = Config::load_from(Some(global), tmp.path()).unwrap_err();
        assert!(err.to_string().contains("ext.search.enabled"), "{err}");
    }

    #[test]
    fn none_without_files() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing.toml");
        assert!(
            Config::load_from(Some(missing), tmp.path())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rejects_bad_shapes() {
        let shape = |t: &str| matches!(parse_file(t), Err(ParseError::Shape(_)));
        assert!(shape("ext = 1"));
        assert!(shape("[ext]\nsearch = 1"));
        assert!(shape("deny = \".env\""));
        assert!(shape("deny = [1]"));
        assert!(matches!(parse_file("[ext"), Err(ParseError::Toml(_))));
        assert_eq!(parse_file("").unwrap().extensions.len(), 0);
    }

    #[test]
    fn project_deny_replaces_global() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let global = write(&root, "g.toml", "deny = [\".env\"]\n");
        let cfg = Config::load_from(Some(global.clone()), &root)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.deny.as_deref(), Some(&[".env".to_owned()][..]));
        write(&root, ".ot.toml", "deny = []\n[ext.search]\n");
        let cfg = Config::load_from(Some(global.clone()), &root)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.deny.as_deref(), Some(&[][..]));
        write(&root, ".ot.toml", "[ext.search]\n");
        let cfg = Config::load_from(Some(global), &root).unwrap().unwrap();
        assert_eq!(
            cfg.deny.as_deref(),
            Some(&[".env".to_owned()][..]),
            "unset keeps the global list"
        );
    }
}
