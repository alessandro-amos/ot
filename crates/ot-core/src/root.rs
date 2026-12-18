use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::deny::{DEFAULT_DENY, Deny};

/// The directory a server answers about, with its deny list. Tool paths are relative to it;
/// results are reported relative to it so agents see short paths.
#[derive(Debug, Clone)]
pub struct Root {
    path: PathBuf,
    deny: Arc<Deny>,
}

impl Root {
    /// A root with the default deny list.
    ///
    /// # Errors
    /// Fails when `dir` does not exist or cannot be canonicalized.
    pub fn new(dir: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = crate::sys::canonicalize(dir)?;
        let deny = Deny::new(&path, DEFAULT_DENY).map_err(std::io::Error::other)?;
        Ok(Self {
            path,
            deny: Arc::new(deny),
        })
    }

    /// Replaces the deny list (gitignore patterns; empty turns it off).
    ///
    /// # Errors
    /// An invalid pattern.
    pub fn with_deny(mut self, patterns: &[impl AsRef<str>]) -> Result<Self, String> {
        self.deny = Arc::new(Deny::new(&self.path, patterns)?);
        Ok(self)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether `file` (as named) is on the deny list. Before reading, use [`Root::check_read`],
    /// which also follows symlinks.
    #[must_use]
    pub fn denies(&self, file: &Path) -> bool {
        self.deny.denies(file)
    }

    /// The one read policy for every tool: `path` may be read when it resolves (symlinks and `..`
    /// followed) inside the root and neither the path as named nor its target is on the deny
    /// list. Returns the resolved path.
    ///
    /// # Errors
    /// A message naming `path` as the agent sees it: unresolvable, outside the project, or withheld.
    pub fn check_read(&self, path: &Path) -> Result<PathBuf, String> {
        let shown = self.display(path);
        let real = crate::sys::canonicalize(path).map_err(|e| format!("{shown}: {e}"))?;
        if !crate::sys::under_root(&real, &self.path) {
            return Err(format!("outside the project: {shown}"));
        }
        if self.deny.denies(path) || self.deny.denies(&real) {
            return Err(format!("contents withheld by the deny list: {shown}"));
        }
        Ok(real)
    }

    /// Policy for files a tool did not choose but reports, such as a language server's results:
    /// inside the root, [`Root::may_read`]; outside it (std, dependencies), anything whose real
    /// path exists and whose file name is not on the deny list.
    #[must_use]
    pub fn may_show(&self, path: &Path) -> bool {
        let Ok(real) = crate::sys::canonicalize(path) else {
            return false;
        };
        if crate::sys::under_root(&real, &self.path) || crate::sys::under_root(path, &self.path) {
            return self.may_read(path);
        }
        [path.file_name(), real.file_name()]
            .into_iter()
            .flatten()
            .all(|n| !self.deny.denies_name(n))
    }

    /// [`Root::check_read`] as a filter.
    #[must_use]
    pub fn may_read(&self, path: &Path) -> bool {
        self.check_read(path).is_ok()
    }

    /// Resolves an optional tool path argument: absent → root, relative → under root.
    #[must_use]
    pub fn resolve(&self, path: Option<&str>) -> PathBuf {
        match path {
            None | Some("" | ".") => self.path.clone(),
            Some(p) => self.path.join(p),
        }
    }

    /// Path shown to the agent: relative to root when inside it, absolute otherwise.
    #[must_use]
    pub fn display(&self, path: &Path) -> String {
        crate::sys::slash(crate::sys::strip_root(path, &self.path).unwrap_or(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn may_show_allows_outside_files_unless_their_name_is_denied() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::sys::canonicalize(tmp.path()).unwrap();
        for f in [
            "p/a.rs",
            "p/.env",
            "dep/lib.rs",
            "dep/.env.local",
            "dep/.env.example",
        ] {
            let f = base.join(f);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "x").unwrap();
        }
        let root = Root::new(base.join("p")).unwrap();
        let show = |f: &str| root.may_show(&base.join(f));
        assert!(show("p/a.rs") && show("dep/lib.rs") && show("dep/.env.example"));
        assert!(!show("p/.env") && !show("dep/.env.local") && !show("dep/missing.rs"));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(base.join("dep/.env.local"), base.join("dep/alias.rs"))
                .unwrap();
            assert!(!show("dep/alias.rs"), "the target's name is checked too");
            assert!(
                !root.may_read(&base.join("dep/lib.rs")),
                "reading stays root-only"
            );
        }
    }
}
