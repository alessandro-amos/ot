//! `[ext.test]` options: the suites, each a runner (which parser reads its output), a directory and
//! a fixed argv. Labels from the agent are appended to the argv, never parsed by a shell.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use ot_core::Root;
use ot_core::config::Options;
use schemars::JsonSchema;
use serde::Serialize;

use crate::store::SavedFailure;

/// Seconds a run may take unless the suite or the call says otherwise.
pub const DEFAULT_TIMEOUT: u64 = 600;
/// No call may ask for more.
pub const MAX_TIMEOUT: u64 = 4 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Runner {
    /// `manage.py test` (unittest's text output).
    Django,
    Pytest,
    Vitest,
    Cargo,
}

#[derive(Debug, Clone)]
pub struct Suite {
    pub name: String,
    pub runner: Runner,
    pub dir: PathBuf,
    pub command: Vec<String>,
    pub timeout: u64,
    pub env: BTreeMap<String, String>,
    /// Prints the labels affected by the current change.
    pub changed: Option<Vec<String>>,
    /// Labels a whole-suite run passes (`apps`); replaced by any labels the call selects.
    pub default_labels: Vec<String>,
    pub description: Option<String>,
}

impl Runner {
    fn from_name(name: &str) -> Result<Self, String> {
        match name {
            "django" => Ok(Self::Django),
            "pytest" => Ok(Self::Pytest),
            "vitest" => Ok(Self::Vitest),
            "cargo" => Ok(Self::Cargo),
            other => Err(format!(
                "unknown runner `{other}` (django, pytest, vitest, cargo)"
            )),
        }
    }

    /// Arguments the parser relies on: pytest's short summary, vitest's JSON report in `report`.
    #[must_use]
    pub fn report_args(self, report: &Path) -> Vec<String> {
        match self {
            Self::Pytest => vec!["-rfE".into()],
            Self::Vitest => vec![
                "--reporter=json".into(),
                format!("--outputFile={}", report.display()),
            ],
            Self::Django | Self::Cargo => Vec::new(),
        }
    }

    /// Stop at the first failure. cargo already stops after the first failing test binary unless
    /// `--no-fail-fast` is given, so that flag is removed.
    pub fn failfast(self, argv: &mut Vec<String>) {
        match self {
            Self::Django => argv.push("--failfast".into()),
            Self::Pytest => argv.push("-x".into()),
            Self::Vitest => argv.push("--bail=1".into()),
            Self::Cargo => argv.retain(|a| a != "--no-fail-fast"),
        }
    }

    /// Appends labels: test filters after `--` for cargo (`--exact` with `exact`), positional
    /// labels for the others.
    pub fn push_labels(self, argv: &mut Vec<String>, labels: &[String], exact: bool) {
        if labels.is_empty() {
            return;
        }
        if self == Self::Cargo && !argv.iter().any(|a| a == "--") {
            argv.push("--".into());
        }
        argv.extend(labels.iter().cloned());
        if self == Self::Cargo && exact {
            argv.push("--exact".into());
        }
    }

    /// Labels that run again exactly the tests that failed (vitest: their files and one `-t`
    /// pattern on their full names).
    #[must_use]
    pub fn rerun_labels(self, failures: &[SavedFailure]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let add = |s: String, out: &mut Vec<String>| {
            if !out.contains(&s) {
                out.push(s);
            }
        };
        if self != Self::Vitest {
            for f in failures {
                add(f.failure.id.clone(), &mut out);
            }
            return out;
        }
        let mut names = Vec::new();
        for f in failures {
            match f.failure.id.split_once(" > ") {
                Some((file, name)) => {
                    add(file.to_owned(), &mut out);
                    names.push(regex::escape(&name.replace(" > ", " ")));
                }
                None => add(f.failure.id.clone(), &mut out),
            }
        }
        if !names.is_empty() {
            names.dedup();
            out.push("-t".into());
            out.push(format!("^(?:{})$", names.join("|")));
        }
        out
    }
}

/// A label from the agent or a `changed` command: a test path or name, never a flag.
///
/// # Errors
/// Empty, starts with `-`, has whitespace or control characters, is an absolute path (`/x`,
/// `C:x`) or has a `..` component.
pub fn check_label(label: &str) -> Result<(), String> {
    if label.is_empty() || label.len() > 500 {
        return Err("labels must have 1 to 500 characters".into());
    }
    if label.starts_with('-') {
        return Err(format!(
            "label `{label}` looks like a flag; labels name tests"
        ));
    }
    if label.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "label `{label}` has whitespace or control characters"
        ));
    }
    let bytes = label.as_bytes();
    // `C:` but not a one-letter Rust module (`t::name`).
    let drive = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes.get(2) != Some(&b':');
    if label.starts_with(['/', '\\']) || drive {
        return Err(format!(
            "label `{label}` is an absolute path; use one relative to the suite"
        ));
    }
    // `..::test` and `../x::t` name a path before the `::`.
    if label
        .split(['/', '\\'])
        .flat_map(|c| c.split("::"))
        .any(|c| c == "..")
    {
        return Err(format!("label `{label}` leaves the suite with `..`"));
    }
    Ok(())
}

/// Labels for a program that runs through `cmd.exe` (a `.cmd`/`.bat` file, such as npm's
/// `vitest.cmd` shim on Windows): `%` and `"` cannot pass it intact, so such a label (a vitest
/// `-t` pattern built from test names, typically) is refused with a way out instead of the
/// spawn failing.
///
/// # Errors
/// A label with `%` or `"` for a batch file.
pub fn check_batch_labels(program: &Path, labels: &[String]) -> Result<(), String> {
    let batch = program
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    if let Some(bad) = labels.iter().find(|l| batch && l.contains(['%', '"'])) {
        let name = program.file_name().unwrap_or_default().to_string_lossy();
        return Err(format!(
            "label `{bad}` has `%` or `\"`, which cannot pass through {name} (run by cmd.exe); \
             rerun the failed files with `labels` instead, or point `command` at the runner's \
             own executable (e.g. `node node_modules/vitest/vitest.mjs`)"
        ));
    }
    Ok(())
}

/// Suites from `[ext.test]`.
///
/// # Errors
/// Unknown or ill-typed options, a `dir` outside the root, an empty `command`.
pub fn from_options(root: &Root, options: &Options) -> Result<BTreeMap<String, Suite>, String> {
    let mut suites = BTreeMap::new();
    for (key, value) in options {
        match (key.as_str(), value) {
            ("suites", toml::Value::Table(table)) => {
                for (name, spec) in table {
                    let spec = spec
                        .as_table()
                        .ok_or_else(|| format!("`suites.{name}` must be a table"))?;
                    let suite =
                        suite(root, name, spec).map_err(|e| format!("suites.{name}: {e}"))?;
                    suites.insert(name.clone(), suite);
                }
            }
            ("suites", _) => return Err("`suites` must be a table of suites".into()),
            (other, _) => return Err(format!("[ext.test]: unknown option `{other}`")),
        }
    }
    Ok(suites)
}

fn suite(root: &Root, name: &str, spec: &toml::Table) -> Result<Suite, String> {
    if name.is_empty()
        || name.starts_with('.')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err("suite names use letters, digits, `_`, `-` and `.`".into());
    }
    let mut suite = Suite {
        name: name.to_owned(),
        runner: Runner::Django,
        dir: root.path().to_path_buf(),
        command: Vec::new(),
        timeout: DEFAULT_TIMEOUT,
        env: BTreeMap::new(),
        changed: None,
        default_labels: Vec::new(),
        description: None,
    };
    let mut runner = None;
    for (key, value) in spec {
        match key.as_str() {
            "runner" => runner = Some(Runner::from_name(text(value, key)?)?),
            "dir" => suite.dir = inside(root, text(value, key)?)?,
            "command" => suite.command = strings(value, key)?,
            "changed" => suite.changed = Some(strings(value, key)?),
            "default_labels" => suite.default_labels = strings(value, key)?,
            "description" => suite.description = Some(text(value, key)?.to_owned()),
            "timeout_sec" => {
                suite.timeout = value
                    .as_integer()
                    .and_then(|n| u64::try_from(n).ok())
                    .filter(|n| (1..=MAX_TIMEOUT).contains(n))
                    .ok_or_else(|| format!("`timeout_sec` must be 1 to {MAX_TIMEOUT}"))?;
            }
            "env" => {
                let table = value.as_table().ok_or("`env` must be a table of strings")?;
                for (k, v) in table {
                    let v = v
                        .as_str()
                        .ok_or_else(|| format!("`env.{k}` must be a string"))?;
                    suite.env.insert(k.clone(), v.to_owned());
                }
            }
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    suite.runner = runner.ok_or("`runner` is required (django, pytest, vitest, cargo)")?;
    if suite.command.is_empty() {
        return Err("`command` is required: the argv that runs the suite".into());
    }
    if suite.changed.as_ref().is_some_and(Vec::is_empty) {
        return Err("`changed` must not be empty".into());
    }
    if !suite.dir.is_dir() {
        return Err(format!(
            "`dir` is not a directory: {}",
            root.display(&suite.dir)
        ));
    }
    Ok(suite)
}

/// `root/rel`, refused unless it stays inside the root lexically and once symlinks are followed.
fn inside(root: &Root, rel: &str) -> Result<PathBuf, String> {
    let joined = lexical(&root.path().join(rel));
    let resolved = ot_core::sys::canonicalize(&joined).unwrap_or_else(|_| joined.clone());
    if joined.starts_with(root.path()) && resolved.starts_with(root.path()) {
        Ok(joined)
    } else {
        Err(format!("`dir` must be inside the project: {rel}"))
    }
}

/// `path` with `.` and `..` resolved without touching the disk.
#[must_use]
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn text<'a>(value: &'a toml::Value, key: &str) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| format!("`{key}` must be a string"))
}

fn strings(value: &toml::Value, key: &str) -> Result<Vec<String>, String> {
    value
        .as_array()
        .and_then(|a| a.iter().map(|v| v.as_str().map(str::to_owned)).collect())
        .ok_or_else(|| format!("`{key}` must be a list of strings (an argv, no shell)"))
}
