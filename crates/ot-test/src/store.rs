//! The last run of each suite, on disk: `<cache>/<project>/<suite>/last.json` (status, counts,
//! every failure with its full text) and `last.log` (the raw output). `<cache>` is
//! `$XDG_CACHE_HOME/ot/test`, else `~/.cache/ot/test`, else the temp directory; `<project>` is the
//! root's name and a hash of its path.

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::parse::{Counts, Kind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    /// The run broke before or outside the tests (no summary, crash, missing program).
    Error,
    Timeout,
    NoTests,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Failure {
    pub id: String,
    pub kind: Kind,
    /// Innermost location inside the project, root-relative
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// First useful line, cut
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedFailure {
    #[serde(flatten)]
    pub failure: Failure,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub suite: String,
    pub run_id: String,
    pub status: Status,
    pub counts: Counts,
    pub ms: u64,
    pub labels: Vec<String>,
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub tail: Option<String>,
    pub failures: Vec<SavedFailure>,
}

/// Where runs of the project at `root` are kept.
#[must_use]
pub fn project_dir(root: &Path) -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let hash = root
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    let name = root
        .file_name()
        .map_or_else(|| "root".into(), |n| n.to_string_lossy().into_owned());
    base.join("ot")
        .join("test")
        .join(format!("{name}-{hash:016x}"))
}

/// Writes `last.json` and `last.log` of `saved.suite` under `dir`.
///
/// # Errors
/// The cache cannot be written.
pub fn save(dir: &Path, saved: &Saved, raw: &str) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| cache_error(dir, &e))?;
    let json = serde_json::to_string(saved).map_err(|e| e.to_string())?;
    write(&dir.join("last.json"), &json)?;
    write(&dir.join("last.log"), raw)
}

/// The suite's last run, if one was saved.
///
/// # Errors
/// The file exists but cannot be read.
pub fn load(dir: &Path) -> Result<Option<Saved>, String> {
    let path = dir.join("last.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| cache_error(&path, &e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(cache_error(&path, &e)),
    }
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| cache_error(&tmp, &e))?;
    std::fs::rename(&tmp, path).map_err(|e| cache_error(path, &e))
}

/// An error naming only the file inside the cache, not the cache's absolute path.
fn cache_error(path: &Path, e: &dyn std::fmt::Display) -> String {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| format!(" {}", n.to_string_lossy()));
    format!("test cache{name}: {e}")
}
