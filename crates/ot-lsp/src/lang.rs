//! Which language server handles which file, from `[ext.lsp]` options over built-in defaults.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use ot_core::config::Options;
use serde_json::{Map, Value, json};

/// `(language, extensions with their LSP languageId, default server command)`.
type Builtin = (
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static [&'static str],
);

const BUILTIN: &[Builtin] = &[
    ("rust", &[("rs", "rust")], &["rust-analyzer"]),
    (
        "python",
        &[("py", "python"), ("pyi", "python")],
        &["pyright-langserver", "--stdio"],
    ),
    (
        "typescript",
        &[
            ("ts", "typescript"),
            ("mts", "typescript"),
            ("cts", "typescript"),
            ("tsx", "typescriptreact"),
            ("js", "javascript"),
            ("mjs", "javascript"),
            ("cjs", "javascript"),
            ("jsx", "javascriptreact"),
        ],
        &["typescript-language-server", "--stdio"],
    ),
    ("go", &[("go", "go")], &["gopls"]),
    (
        "cpp",
        &[
            ("c", "c"),
            ("h", "c"),
            ("cc", "cpp"),
            ("cpp", "cpp"),
            ("cxx", "cpp"),
            ("hh", "cpp"),
            ("hpp", "cpp"),
            ("hxx", "cpp"),
        ],
        &["clangd"],
    ),
];

const DEFAULT_READY_TIMEOUT: u64 = 120;
const DEFAULT_REQUEST_TIMEOUT: u64 = 60;

/// rust-analyzer kept quiet: no `cargo check`, build scripts, proc-macro expansion or diagnostics;
/// files are watched by the server because other agents edit them while it runs.
fn rust_analyzer_defaults() -> Value {
    json!({
        "checkOnSave": false,
        "cargo": {"buildScripts": {"enable": false}, "autoreload": true},
        "procMacro": {"enable": false},
        "cachePriming": {"enable": true, "numThreads": 2},
        "diagnostics": {"enable": false},
        "files": {"watcher": "server", "excludeDirs": ["target"]},
    })
}

#[derive(Debug, Clone)]
pub struct Language {
    pub name: String,
    pub command: Vec<String>,
    /// `initializationOptions`, also the answer to `workspace/configuration`.
    pub settings: Value,
    /// The `workspace/configuration` section that receives all of `settings`.
    pub section: Option<String>,
    /// Signals readiness with `experimental/serverStatus` (rust-analyzer).
    pub reports_status: bool,
}

impl Language {
    /// Answer to one `workspace/configuration` item.
    #[must_use]
    pub fn configuration(&self, section: Option<&str>) -> Value {
        match section {
            None => self.settings.clone(),
            Some(s) if Some(s) == self.section.as_deref() => self.settings.clone(),
            Some(s) => s
                .split('.')
                .try_fold(&self.settings, |v, key| v.get(key))
                .cloned()
                .unwrap_or(Value::Null),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Languages {
    list: Vec<Language>,
    /// extension → (index in `list`, languageId)
    by_ext: BTreeMap<String, (usize, String)>,
    default: String,
    pub ready_timeout: Duration,
    pub request_timeout: Duration,
}

impl Languages {
    /// ```toml
    /// [ext.lsp]
    /// servers = { rust = ["rust-analyzer"], python = ["pyright-langserver", "--stdio"] }
    /// extensions = { vue = "vue" }            # extra file extension → language
    /// init.rust = { files = { excludeDirs = ["target", "vendor"] } }   # merged over defaults
    /// default = "rust"                        # language of `symbols` queries without `lang`
    /// ready_timeout = 120                     # seconds to wait for indexing
    /// request_timeout = 60
    /// ```
    ///
    /// # Errors
    /// An option with the wrong shape.
    pub fn from_options(options: &Options) -> Result<Self, String> {
        let mut languages: Vec<Language> = BUILTIN
            .iter()
            .map(|(name, _, command)| builtin(name, command))
            .collect();
        let mut by_ext = BTreeMap::new();
        for (i, (_, exts, _)) in BUILTIN.iter().enumerate() {
            for (ext, id) in *exts {
                by_ext.insert((*ext).to_owned(), (i, (*id).to_owned()));
            }
        }
        for (name, value) in table(options, "servers")? {
            let command = argv(value).ok_or_else(|| {
                format!("`servers.{name}` must be a command: an array of strings")
            })?;
            match languages.iter_mut().find(|l| l.name == *name) {
                Some(lang) => lang.command = command,
                None => languages.push(Language {
                    name: name.clone(),
                    command,
                    settings: Value::Object(Map::new()),
                    section: None,
                    reports_status: false,
                }),
            }
        }
        for (ext, value) in table(options, "extensions")? {
            let lang = value
                .as_str()
                .and_then(|l| languages.iter().position(|x| x.name == l))
                .ok_or_else(|| format!("`extensions.{ext}` must name a language in `servers`"))?;
            let id = languages[lang].name.clone();
            by_ext.insert(ext.trim_start_matches('.').to_owned(), (lang, id));
        }
        for (name, value) in table(options, "init")? {
            let lang = languages
                .iter_mut()
                .find(|l| l.name == *name)
                .ok_or_else(|| format!("`init.{name}`: unknown language"))?;
            let toml::Value::Table(_) = value else {
                return Err(format!("`init.{name}` must be a table"));
            };
            let value = serde_json::to_value(value).map_err(|e| e.to_string())?;
            merge(&mut lang.settings, value);
        }
        let default = match options.get("default") {
            None => "rust".to_owned(),
            Some(toml::Value::String(s)) if languages.iter().any(|l| l.name == *s) => s.clone(),
            Some(_) => return Err("`default` must name a language".into()),
        };
        Ok(Self {
            list: languages,
            by_ext,
            default,
            ready_timeout: seconds(options, "ready_timeout", DEFAULT_READY_TIMEOUT)?,
            request_timeout: seconds(options, "request_timeout", DEFAULT_REQUEST_TIMEOUT)?,
        })
    }

    /// The language of `path` and the languageId to open it with.
    ///
    /// # Errors
    /// No language handles the file's extension.
    pub fn for_file(&self, path: &Path) -> Result<(&Language, &str), String> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        self.by_ext
            .get(ext)
            .map(|(i, id)| (&self.list[*i], id.as_str()))
            .ok_or_else(|| {
                format!("no language server for `.{ext}` files (see [ext.lsp] servers/extensions)")
            })
    }

    /// The named language, or the default one.
    ///
    /// # Errors
    /// Unknown language name.
    pub fn named(&self, name: Option<&str>) -> Result<&Language, String> {
        let name = name.unwrap_or(&self.default);
        self.list.iter().find(|l| l.name == name).ok_or_else(|| {
            let known: Vec<_> = self.list.iter().map(|l| l.name.as_str()).collect();
            format!("unknown language `{name}`; known: {}", known.join(", "))
        })
    }
}

fn builtin(name: &str, command: &[&str]) -> Language {
    let rust = name == "rust";
    Language {
        name: name.to_owned(),
        command: command.iter().map(|&s| s.to_owned()).collect(),
        settings: if rust {
            rust_analyzer_defaults()
        } else {
            Value::Object(Map::new())
        },
        section: rust.then(|| "rust-analyzer".to_owned()),
        reports_status: rust,
    }
}

fn table<'a>(options: &'a Options, key: &str) -> Result<&'a toml::Table, String> {
    static EMPTY: std::sync::OnceLock<toml::Table> = std::sync::OnceLock::new();
    match options.get(key) {
        None => Ok(EMPTY.get_or_init(toml::Table::new)),
        Some(toml::Value::Table(t)) => Ok(t),
        Some(_) => Err(format!("`{key}` must be a table")),
    }
}

fn argv(value: &toml::Value) -> Option<Vec<String>> {
    let argv: Option<Vec<String>> = match value {
        toml::Value::String(s) => Some(vec![s.clone()]),
        toml::Value::Array(a) => a.iter().map(|v| v.as_str().map(str::to_owned)).collect(),
        _ => None,
    };
    argv.filter(|a| !a.is_empty())
}

fn seconds(options: &Options, key: &str, default: u64) -> Result<Duration, String> {
    match options.get(key) {
        None => Ok(Duration::from_secs(default)),
        Some(toml::Value::Integer(n)) if *n > 0 => Ok(Duration::from_secs(n.unsigned_abs())),
        Some(_) => Err(format!("`{key}` must be a positive number of seconds")),
    }
}

/// Deep-merges `over` into `base`: objects key by key, anything else replaced.
pub fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (k, v) in over {
                merge(base.entry(k).or_insert(Value::Null), v);
            }
        }
        (base, over) => *base = over,
    }
}
