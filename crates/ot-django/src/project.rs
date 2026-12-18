//! Django projects: discovery, the interpreter each one runs in, and its cached introspection.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;

use crate::dump::{self, Doc};
use ot_core::run::{self, Limits};

/// Environment of the introspection: no `.pyc` files in the project, and UTF-8 on stdout whatever
/// the console code page (Windows' default would break non-ASCII names in the dump).
pub const PYTHON_ENV: &[(&str, &str)] = &[("PYTHONDONTWRITEBYTECODE", "1"), ("PYTHONUTF8", "1")];

/// The script, run inside each project's interpreter.
pub const DUMP_SCRIPT: &str = include_str!("django_dump.py");

const LIMITS: Limits = Limits {
    timeout: Duration::from_secs(240),
    cap: 64 << 20,
};
/// Characters of the failing run's output kept in the error.
const FAILURE_TAIL: usize = 1500;
/// Levels below a discovery root searched for `manage.py`.
const MAX_DEPTH: usize = 4;
/// Directories never walked (besides hidden ones).
pub const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "__pycache__",
    "site-packages",
    "build",
    "dist",
    "venv",
    "env",
    "target",
    "htmlcov",
];

static SETTINGS_IN_MANAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"DJANGO_SETTINGS_MODULE['"]\s*,\s*['"]([\w.]+)['"]"#).expect("valid regex")
});

/// Where the newest `.py`/`.env` file changed and how many there are: a new file, a deleted one
/// or an edit changes it.
pub type Stamp = (u128, usize);

#[derive(Debug)]
pub struct Project {
    pub name: String,
    pub path: PathBuf,
    pub settings: Option<String>,
    /// Explicit interpreter command from the config.
    pub python: Option<Vec<String>>,
    /// Directory whose files invalidate the cache: the git work tree, else the project.
    pub top: PathBuf,
    cache: tokio::sync::Mutex<Option<(Stamp, Arc<Doc>)>>,
}

impl Project {
    #[must_use]
    pub fn new(name: String, path: PathBuf) -> Self {
        let manage = std::fs::read_to_string(path.join("manage.py")).unwrap_or_default();
        let settings = SETTINGS_IN_MANAGE
            .captures(&manage)
            .map(|c| c[1].to_owned());
        let top = path
            .ancestors()
            .find(|d| d.join(".git").exists())
            .unwrap_or(&path)
            .to_path_buf();
        Self {
            name,
            path,
            settings,
            python: None,
            top,
            cache: tokio::sync::Mutex::new(None),
        }
    }

    /// The work tree's stamp with the project's `.env` (which may sit in a skipped place).
    #[must_use]
    pub fn stamp(&self, tree: Stamp) -> Stamp {
        let env = mtime(&self.path.join(".env")).unwrap_or(0);
        (tree.0.max(env), tree.1)
    }

    #[must_use]
    pub fn loaded(&self) -> bool {
        self.cache.try_lock().is_ok_and(|c| c.is_some())
    }

    /// The interpreter: the configured command, the project's `.venv`, `uv run` for a uv or
    /// pyproject project, else `python3`.
    #[must_use]
    pub fn interpreter(&self, uv_python: Option<&str>) -> Vec<String> {
        if let Some(cmd) = &self.python {
            let mut cmd = cmd.clone();
            if cmd[0].contains('/') || (cfg!(windows) && cmd[0].contains('\\')) {
                cmd[0] = self.path.join(&cmd[0]).to_string_lossy().into_owned();
            }
            return cmd;
        }
        let venvs: &[&str] = if cfg!(windows) {
            &[".venv/Scripts/python.exe", ".venv/bin/python"]
        } else {
            &[".venv/bin/python"]
        };
        if let Some(venv) = venvs.iter().map(|v| self.path.join(v)).find(|v| v.exists()) {
            return vec![venv.to_string_lossy().into_owned()];
        }
        if self.path.join("uv.lock").exists() || self.path.join("pyproject.toml").exists() {
            let mut cmd: Vec<String> = ["uv", "run", "--quiet", "--project"]
                .map(str::to_owned)
                .into();
            cmd.push(self.path.to_string_lossy().into_owned());
            if let Some(py) = uv_python {
                cmd.extend(["--python".to_owned(), py.to_owned()]);
            }
            cmd.push("python".to_owned());
            return cmd;
        }
        // On Windows `python3` is often the Microsoft Store stub.
        vec![if cfg!(windows) { "python" } else { "python3" }.to_owned()]
    }

    /// The project's introspection, reused while `stamp` is unchanged and `refresh` is off.
    ///
    /// # Errors
    /// The interpreter cannot run the script, it times out or fails, or `django.setup()` fails.
    pub async fn load(
        &self,
        stamp: Stamp,
        refresh: bool,
        script: &Path,
        uv_python: Option<&str>,
        secret_names: &str,
    ) -> Result<Arc<Doc>, String> {
        let mut cache = self.cache.lock().await;
        if let Some((cached, doc)) = cache.as_ref()
            && !refresh
            && *cached == stamp
        {
            return Ok(Arc::clone(doc));
        }
        let argv = self.interpreter(uv_python);
        let mut cmd = ot_core::sys::command(&argv[0]);
        cmd.args(&argv[1..])
            .arg(script)
            .current_dir(&self.path)
            .envs(PYTHON_ENV.iter().copied())
            .env("OT_SECRET_NAMES", secret_names)
            .env_remove("VIRTUAL_ENV");
        if let Some(settings) = &self.settings {
            cmd.env("DJANGO_SETTINGS_MODULE", settings);
        }
        let out = run::run(cmd, LIMITS)
            .await
            .map_err(|e| format!("introspection failed: {e}"))?;
        if !out.status.success() || !out.stdout.contains(dump::MARK) {
            let text = if out.stderr.trim().is_empty() {
                &out.stdout
            } else {
                &out.stderr
            };
            return Err(format!(
                "introspection failed ({}):\n{}",
                out.status,
                run::tail(text.trim(), FAILURE_TAIL)
            ));
        }
        let doc = Arc::new(dump::parse(&out.stdout)?);
        *cache = Some((stamp, Arc::clone(&doc)));
        Ok(doc)
    }
}

fn skipped(name: &str, skip_dirs: &BTreeSet<String>) -> bool {
    name.starts_with('.') || SKIP_DIRS.contains(&name) || skip_dirs.contains(name)
}

/// Modification time in nanoseconds since the epoch.
#[must_use]
pub fn mtime(path: &Path) -> Option<u128> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(
        modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos(),
    )
}

/// Newest modification time and count of `.py` and `.env` files under `top` (hidden and skipped
/// directories excluded). A project adds its own `.env` (see [`Project::stamp`]).
#[must_use]
pub fn fingerprint(top: &Path, skip_dirs: &BTreeSet<String>) -> Stamp {
    let (mut newest, mut count) = (0, 0);
    let mut stack = vec![top.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !skipped(&name, skip_dirs) {
                    stack.push(entry.path());
                }
            } else if name.ends_with(".py") || name.ends_with(".env") {
                newest = newest.max(mtime(&entry.path()).unwrap_or(0));
                count += 1;
            }
        }
    }
    (newest, count)
}

/// Every directory holding a `manage.py` under `root`, at most [`MAX_DEPTH`] levels down, sorted.
/// A name already taken becomes the path relative to `root` with `/` as `-`.
pub fn discover(
    root: &Path,
    skip_dirs: &BTreeSet<String>,
    into: &mut BTreeMap<String, Arc<Project>>,
) {
    fn walk(dir: &Path, depth: usize, skip: &BTreeSet<String>, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut dirs = Vec::new();
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            if kind.is_file() && name == "manage.py" {
                found.push(dir.to_path_buf());
            } else if kind.is_dir() && depth < MAX_DEPTH && !skipped(&name.to_string_lossy(), skip)
            {
                dirs.push(entry.path());
            }
        }
        dirs.sort();
        for d in dirs {
            walk(&d, depth + 1, skip, found);
        }
    }
    let mut found = Vec::new();
    walk(root, 0, skip_dirs, &mut found);
    for path in found {
        let base = path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let name = if base.is_empty() || into.contains_key(&base) {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            ot_core::sys::slash(rel).replace('/', "-")
        } else {
            base
        };
        let project = Project::new(name.clone(), path);
        into.insert(name, Arc::new(project));
    }
}

/// Writes the script to `dir` under a name that changes with its content (written once, then
/// reused; concurrent `ot` processes write the same bytes through a rename).
///
/// # Errors
/// The directory cannot be created or written.
pub fn install_script(dir: &Path) -> Result<PathBuf, String> {
    let hash = DUMP_SCRIPT.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    let path = dir.join(format!("django_dump-{hash:016x}.py"));
    if std::fs::read_to_string(&path).is_ok_and(|s| s == DUMP_SCRIPT) {
        return Ok(path);
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!(
        ".django_dump-{hash:016x}.{}.tmp",
        std::process::id()
    ));
    std::fs::write(&tmp, DUMP_SCRIPT).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// `$XDG_CACHE_HOME/ot/django`, else `~/.cache/ot/django`.
#[must_use]
pub fn cache_dir() -> Option<PathBuf> {
    Some(ot_core::sys::cache_dir()?.join("ot").join("django"))
}

/// `base/rel` with `.` and `..` resolved lexically.
#[must_use]
pub fn join_lexical(base: &Path, rel: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for part in base.join(rel).components() {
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
