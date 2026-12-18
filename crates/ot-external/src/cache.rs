//! On-disk cache of an external extension's tool list.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rmcp::model::Tool;

use crate::Spec;

/// Cache key: the command, its environment and the program file's size and mtime. A program
/// found through `PATH` is resolved first, so upgrading it invalidates the cache too.
pub fn key(spec: &Spec) -> u64 {
    let mut h = DefaultHasher::new();
    spec.hash(&mut h);
    if let Some(meta) = resolve(&spec.program).and_then(|p| p.metadata().ok()) {
        meta.len().hash(&mut h);
        if let Ok(mtime) = meta.modified() {
            mtime
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .hash(&mut h);
        }
    }
    h.finish()
}

/// `$XDG_CACHE_HOME/ot/<name>-<key>.json`, else `~/.cache/ot/…`.
pub fn file(name: &str, key: u64) -> Option<PathBuf> {
    Some(
        ot_core::sys::cache_dir()?
            .join("ot")
            .join(format!("{name}-{key:016x}.json")),
    )
}

pub fn read(file: &Path) -> Option<Vec<Tool>> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// Best effort: a cache that cannot be written only costs a child start next time.
pub fn write(file: &Path, tools: &[Tool]) {
    let Ok(json) = serde_json::to_vec(tools) else {
        return;
    };
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = file.with_extension("tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(tmp, file);
    }
}

/// The file `program` runs: `PATH` with `PATHEXT` on Windows (`npx` → `npx.cmd`).
fn resolve(program: &Path) -> Option<PathBuf> {
    ot_core::sys::find_program(program)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn spec(program: &Path) -> Spec {
        Spec {
            program: program.into(),
            args: vec!["a".into()],
            env: BTreeMap::new(),
            cwd: "/".into(),
        }
    }

    #[test]
    fn key_changes_with_args_and_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("srv");
        std::fs::write(&bin, "v1").unwrap();
        let k1 = key(&spec(&bin));
        assert_eq!(k1, key(&spec(&bin)));
        let mut other = spec(&bin);
        other.args.push("b".into());
        assert_ne!(k1, key(&other));
        std::fs::write(&bin, "v2 longer").unwrap();
        assert_ne!(k1, key(&spec(&bin)));
    }

    #[test]
    fn bare_names_resolve_through_path() {
        let name = if cfg!(windows) { "cmd" } else { "sh" };
        let found = resolve(Path::new(name)).unwrap();
        assert!(found.is_file(), "{}", found.display());
        #[cfg(windows)]
        assert!(
            found
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
        );
        assert_eq!(resolve(Path::new("ot-no-such-program")), None);
    }

    #[test]
    fn roundtrip_and_garbage() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("ot/x-1.json");
        assert!(read(&file).is_none());
        write(&file, &[]);
        assert_eq!(read(&file).map(|t| t.len()), Some(0));
        std::fs::write(&file, "not json").unwrap();
        assert!(read(&file).is_none());
    }
}
