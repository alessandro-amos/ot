//! Files whose contents no tool reads, whatever `hidden`/`no_ignore` say.
//!
//! Agent clients guard secrets on their own read tools (`OpenCode` asks before reading `*.env`), but
//! those rules do not apply to MCP tools, so `ot` carries the same default. Names may stay visible
//! (as they are to the client's glob tool); only contents are withheld. Configured once per project
//! with a top-level `deny = [...]` in `.ot.toml` and enforced by every built-in extension through
//! [`Root::denies`](crate::Root::denies). External servers read files on their own and are not covered.

use std::path::Path;

use ignore::gitignore::{Gitignore, GitignoreBuilder};

/// Gitignore syntax, matched under the project root.
pub const DEFAULT_DENY: &[&str] = &[".env", ".env.*", "!.env.example"];

#[derive(Debug, Clone)]
pub struct Deny(Gitignore);

impl Deny {
    /// # Errors
    /// An invalid pattern.
    pub fn new(root: &Path, patterns: &[impl AsRef<str>]) -> Result<Self, String> {
        let mut builder = GitignoreBuilder::new(root);
        // NTFS names are case-insensitive: `.ENV` is the same file as `.env`.
        builder
            .case_insensitive(cfg!(windows))
            .map_err(|e| format!("deny: {e}"))?;
        for p in patterns {
            builder
                .add_line(None, p.as_ref())
                .map_err(|e| format!("deny: {e}"))?;
        }
        builder.build().map(Self).map_err(|e| format!("deny: {e}"))
    }

    /// Whether a file named `name` (no directories) would match the list anywhere, for files
    /// outside the root that a tool reports but did not choose (e.g. a dependency a language server
    /// points to). Patterns anchored to a directory cannot match a bare name.
    #[must_use]
    pub fn denies_name(&self, name: &std::ffi::OsStr) -> bool {
        self.0.matched(Path::new(name), false).is_ignore()
    }

    /// Whether `file` matches the list. Paths outside the root never match (the matcher would
    /// panic on them); [`Root::check_read`](crate::Root::check_read) refuses those separately.
    #[must_use]
    pub fn denies(&self, file: &Path) -> bool {
        // On Windows the root may be spelled in another case (`c:\repo`); match under the
        // root as the matcher spells it.
        let Some(rel) = crate::sys::strip_root(file, self.0.path()) else {
            return false;
        };
        let file = self.0.path().join(rel);
        self.0
            .matched_path_or_any_parents(&file, file.is_dir())
            .is_ignore()
    }
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn names_ignore_case_on_windows() {
        let deny = super::Deny::new(std::path::Path::new(r"C:\p"), super::DEFAULT_DENY).unwrap();
        assert!(deny.denies_name(".ENV".as_ref()));
        assert!(deny.denies(std::path::Path::new(r"C:\p\sub\.Env.Local")));
        assert!(deny.denies(std::path::Path::new(r"c:\P\sub\.env")));
    }
}
