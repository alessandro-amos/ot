//! Which files `docker compose config` may read, decided before it runs.
//!
//! Compose searches parent directories for a compose file and follows `include`, `extends.file`,
//! `env_file` and the project's `.env` wherever they point. Here every file is named explicitly
//! (`--project-directory` + `-f`), and the files it would follow are read first (YAML only, to
//! list those references) and checked with [`Root::check_read`]:
//!
//! - a compose, `include` or `extends` file outside the project or withheld → the call fails
//!   (its services cannot be summarized without reading it);
//! - a withheld `env_file` → compose runs with `--no-env-resolution` (no service env file is read)
//!   and the summary says so in `errors`;
//! - a withheld `.env` in the project directory → compose interpolates without it (`--env-file
//!   /dev/null`), also reported.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use ot_core::Root;
use serde_json::Value;

/// Compose's default file names, in its order of preference.
const NAMES: [&str; 4] = [
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Project directory (`--project-directory`, and the working directory).
    pub dir: PathBuf,
    /// Compose files in `-f` order.
    pub files: Vec<PathBuf>,
    /// Pass `--env-file /dev/null`: the project's `.env` is withheld.
    pub skip_dotenv: bool,
    /// Pass `--no-env-resolution`: some service `env_file` may not be read.
    pub skip_env_files: bool,
    /// What was left out, for the summary.
    pub errors: Vec<String>,
}

impl Plan {
    /// Arguments after `docker`.
    #[must_use]
    pub fn args(&self) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> =
            vec!["compose".into(), "--project-directory".into()];
        args.push(self.dir.clone().into());
        for f in &self.files {
            args.push("--file".into());
            args.push(f.clone().into());
        }
        if self.skip_dotenv {
            args.extend(["--env-file".into(), "/dev/null".into()]);
        }
        args.extend(["config".into(), "--format".into(), "json".into()]);
        if self.skip_env_files {
            args.push("--no-env-resolution".into());
        }
        args
    }
}

/// Plans the run for `path` (a compose file or the directory holding one).
///
/// # Errors
/// `path` or a file compose would merge is missing, outside the project or withheld; no compose
/// file in the directory; a compose file that is not valid YAML.
pub fn plan(root: &Root, path: &Path) -> Result<Plan, String> {
    let real = root.check_read(path)?;
    let (dir, main) = if real.is_file() {
        let dir = real.parent().unwrap_or(Path::new("/")).to_path_buf();
        (dir, real)
    } else {
        let found = NAMES
            .iter()
            .map(|n| real.join(n))
            .find(|p| p.is_file())
            .ok_or_else(|| {
                format!(
                    "no compose file in {} ({})",
                    shown(root, &real),
                    NAMES.join(", ")
                )
            })?;
        (real, root.check_read(&found)?)
    };
    let mut plan = Plan {
        dir,
        files: vec![main.clone()],
        ..Plan::default()
    };
    if let Some(over) = override_of(&main) {
        plan.files.push(root.check_read(&over)?);
    }
    let dotenv = plan.dir.join(".env");
    if dotenv.exists()
        && let Err(e) = root.check_read(&dotenv)
    {
        plan.skip_dotenv = true;
        plan.errors
            .push(format!("{e}: variables were interpolated without it"));
    }
    let mut seen = BTreeSet::new();
    for file in plan.files.clone() {
        scan(root, &file, &mut seen, &mut plan)?;
    }
    if plan.skip_env_files {
        plan.errors
            .push("env_file contents left out for every service".to_owned());
    }
    Ok(plan)
}

/// `compose.override.yaml` next to `compose.yaml` (either extension), as compose loads it.
fn override_of(main: &Path) -> Option<PathBuf> {
    let name = main.file_name()?.to_str()?;
    let stem = name.rsplit_once('.')?.0;
    let dir = main.parent()?;
    ["yaml", "yml"]
        .iter()
        .map(|ext| dir.join(format!("{stem}.override.{ext}")))
        .find(|p| p.is_file())
}

fn shown(root: &Root, path: &Path) -> String {
    match root.display(path) {
        s if s.is_empty() => ".".to_owned(),
        s => s,
    }
}

/// Checks the files `file` makes compose read, then scans the compose files among them.
fn scan(
    root: &Root,
    file: &Path,
    seen: &mut BTreeSet<PathBuf>,
    plan: &mut Plan,
) -> Result<(), String> {
    if !seen.insert(file.to_path_buf()) {
        return Ok(());
    }
    let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", shown(root, file)))?;
    let doc: Value = serde_saphyr::from_str(&text)
        .map_err(|e| format!("{}: not valid YAML: {e}", shown(root, file)))?;
    let base = file.parent().unwrap_or(Path::new("/"));
    let mut nested = Vec::new();
    for entry in list(doc.get("include")) {
        let (paths, env_files) = match entry {
            Value::String(p) => (vec![p.clone()], Vec::new()),
            Value::Object(m) => (strings(m.get("path")), strings(m.get("env_file"))),
            _ => continue,
        };
        for p in &env_files {
            merged(root, base, p, "include env_file")?;
        }
        for p in &paths {
            nested.push(merged(root, base, p, "include")?);
        }
    }
    let services = doc.get("services").and_then(Value::as_object);
    for (name, service) in services.into_iter().flatten() {
        if let Some(file) = service
            .get("extends")
            .and_then(|e| e.get("file"))
            .and_then(Value::as_str)
        {
            nested.push(merged(root, base, file, "extends")?);
        }
        for env_file in list(service.get("env_file")) {
            let path = match env_file {
                Value::String(p) => p.as_str(),
                Value::Object(m) => match m.get("path").and_then(Value::as_str) {
                    Some(p) => p,
                    None => continue,
                },
                _ => continue,
            };
            let target = base.join(path);
            if !target.exists() {
                continue; // compose reports a missing required file itself
            }
            if let Err(e) = root.check_read(&target) {
                plan.skip_env_files = true;
                plan.errors.push(format!("service {name}: env_file {e}"));
            }
        }
    }
    for file in nested {
        scan(root, &file, seen, plan)?;
    }
    Ok(())
}

/// A file compose merges into the result: it must be readable under the project policy.
fn merged(root: &Root, base: &Path, path: &str, what: &str) -> Result<PathBuf, String> {
    if path.contains('$') {
        return Err(format!(
            "{what} {path}: interpolated paths are not followed"
        ));
    }
    root.check_read(&base.join(path))
        .map_err(|e| format!("{what} refused: {e}"))
}

fn list(v: Option<&Value>) -> Vec<&Value> {
    match v {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(other @ (Value::String(_) | Value::Object(_))) => vec![other],
        _ => Vec::new(),
    }
}

fn strings(v: Option<&Value>) -> Vec<String> {
    list(v)
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}
