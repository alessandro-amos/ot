//! The directory git runs in: the root, or a repository below it (`repo`), with the translation
//! between root-relative paths (what agents see) and paths relative to that directory (what git
//! sees).

use std::path::PathBuf;

use ot_core::Root;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// Where git runs (resolved)
    pub dir: PathBuf,
    /// `dir` relative to the root, empty for the root itself
    pub prefix: String,
}

impl Repo {
    /// `repo` (root-relative; absent = the root) under the read policy: it must resolve inside
    /// the root and not be withheld.
    ///
    /// # Errors
    /// Missing, outside the root, withheld, or not a directory.
    pub fn resolve(root: &Root, repo: Option<&str>) -> Result<Self, String> {
        let named = root.resolve(repo);
        let dir = root.check_read(&named)?;
        if !dir.is_dir() {
            return Err(format!("not a directory: {}", root.display(&named)));
        }
        let prefix = root.display(&dir).trim_end_matches('/').to_owned();
        Ok(Self { dir, prefix })
    }

    /// A path git printed (relative to [`Repo::dir`]) as the agent sees it.
    #[must_use]
    pub fn show(&self, path: &str) -> String {
        if self.prefix.is_empty() {
            path.to_owned()
        } else {
            format!("{}/{path}", self.prefix)
        }
    }

    /// Root-relative pathspecs as git sees them from [`Repo::dir`]. Magic (`:!x`, `:(glob)x`)
    /// is kept; `:/`, `:(top)` and `..` are refused, as is anything outside the repo.
    ///
    /// # Errors
    /// A pathspec that leaves the repo.
    pub fn specs(&self, paths: Option<&[String]>) -> Result<Vec<String>, String> {
        paths
            .unwrap_or_default()
            .iter()
            .map(|p| self.spec(p))
            .collect()
    }

    fn spec(&self, spec: &str) -> Result<String, String> {
        let outside = || format!("{spec}: outside {}", self.name());
        let (magic, path) = split_magic(spec);
        if magic.starts_with(":/") || magic.contains("top") {
            return Err(outside());
        }
        let path = path.trim_start_matches("./");
        if path.split('/').any(|c| c == "..") {
            return Err(outside());
        }
        if self.prefix.is_empty() {
            return Ok(format!("{magic}{path}"));
        }
        let rest = match path.strip_prefix(&self.prefix) {
            Some("" | "/") => ".",
            Some(r) if r.starts_with('/') => &r[1..],
            _ => return Err(outside()),
        };
        Ok(format!("{magic}{rest}"))
    }

    fn name(&self) -> String {
        if self.prefix.is_empty() {
            "the root".into()
        } else {
            format!("repo {}", self.prefix)
        }
    }
}

/// `:(glob,icase)x` → (`:(glob,icase)`, `x`); `:!x` → (`:!`, `x`); `:/x` → (`:/`, `x`).
fn split_magic(spec: &str) -> (&str, &str) {
    if !spec.starts_with(':') {
        return ("", spec);
    }
    if spec[1..].starts_with('(') {
        return match spec.find(')') {
            Some(i) => spec.split_at(i + 1),
            None => (spec, ""),
        };
    }
    let end = spec[1..]
        .find(|c: char| !matches!(c, '!' | '^' | '/'))
        .map_or(spec.len(), |i| i + 1);
    let (magic, rest) = spec.split_at(end);
    // `:x` is an empty short magic before the path.
    (magic, rest.strip_prefix(':').unwrap_or(rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(prefix: &str) -> Repo {
        Repo {
            dir: PathBuf::from("/r"),
            prefix: prefix.into(),
        }
    }

    #[test]
    fn specs_are_translated_into_the_repo() {
        let r = repo("mica");
        let ok = |s: &str| r.spec(s).unwrap();
        assert_eq!(ok("mica"), ".");
        assert_eq!(ok("mica/"), ".");
        assert_eq!(ok("./mica/a.py"), "a.py");
        assert_eq!(ok(":!mica/tests"), ":!tests");
        assert_eq!(ok(":(glob)mica/**/*.py"), ":(glob)**/*.py");
        for bad in [
            "micaX/a",
            "meridian/a",
            "*.py",
            "mica/../x",
            ":/mica",
            ":(top)mica",
        ] {
            assert!(
                r.spec(bad).unwrap_err().contains("outside repo mica"),
                "{bad}"
            );
        }
        let root = repo("");
        assert_eq!(root.spec("src/a.rs").unwrap(), "src/a.rs");
        assert_eq!(root.spec(":^x").unwrap(), ":^x");
        assert!(root.spec("../x").is_err());
        assert_eq!(r.show("a.py"), "mica/a.py");
        assert_eq!(root.show("a.py"), "a.py");
    }
}
