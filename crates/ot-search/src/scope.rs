//! Which files a call looks at: ripgrep's walk rules and flag names (`-g`, `-t`, `--hidden`,
//! `--no-ignore`, `-L`, `--max-depth`). The walk is sorted by path so `offset` paging is stable,
//! never enters `.git`, and never leaves the project root (symlinks included).

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use ignore::WalkBuilder;
use ignore::overrides::{Override, OverrideBuilder};
use ignore::types::TypesBuilder;
use ot_core::Root;
use schemars::JsonSchema;
use serde::Deserialize;

/// One value or a list of them.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn iter(&self) -> impl Iterator<Item = &str> {
        let items: &[String] = match self {
            Self::One(s) => std::slice::from_ref(s),
            Self::Many(v) => v,
        };
        items.iter().map(String::as_str)
    }
}

/// Field names and meaning follow ripgrep's flags, so most fields carry no doc (plain `//`
/// comments stay out of the schema).
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct Scope {
    // Dir or file under the project root (default: root)
    pub path: Option<String>,
    /// `*.rs` at any depth, `src/**/*.rs` anchored at `path`, `!` excludes
    pub glob: Option<OneOrMany>,
    /// rust, py, ts, …; `!rust` excludes
    #[serde(rename = "type")]
    pub file_type: Option<OneOrMany>,
    pub hidden: Option<bool>,
    // Also search files ignored by .gitignore/.ignore/.rgignore (rg --no-ignore)
    pub no_ignore: Option<bool>,
    pub follow: Option<bool>,
    pub max_depth: Option<usize>,
}

/// What to list: files (default) or directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
}

/// Paths in scope plus the entries that could not be walked.
#[derive(Debug, Default)]
pub struct Walked {
    pub paths: Vec<PathBuf>,
    pub errors: Vec<String>,
}

impl Scope {
    /// Files in scope that [`Root::check_read`] allows (deny list and containment, symlinks
    /// followed). Naming a refused file as `path` is an error; refused files met during a walk are
    /// skipped silently (they are policy, not failures).
    ///
    /// # Errors
    /// See [`Scope::walk`]; `path` is a refused file.
    pub fn readable(&self, root: &Root) -> Result<Walked, String> {
        // The walk starts from the resolved path, so check the path as named first: a denied
        // symlink (file or directory) must not open what it points to.
        if let Some(named) = self.path.as_deref()
            && root.denies(&root.resolve(Some(named)))
        {
            return Err(format!("contents withheld by the deny list: {named}"));
        }
        let mut walked = self.walk(root, Kind::File)?;
        if let [only] = walked.paths.as_slice()
            && self.path.is_some()
            && root.resolve(self.path.as_deref()).is_file()
        {
            root.check_read(only)?;
        }
        walked.paths.retain(|p| root.may_read(p));
        Ok(walked)
    }

    /// # Errors
    /// `path` missing, outside the project or inside `.git`; a bad glob; an unknown file type.
    pub fn walk(&self, root: &Root, kind: Kind) -> Result<Walked, String> {
        let base = self.base(root)?;
        let all = self.no_ignore.unwrap_or(false);
        // Symlinks (files or directories) that resolve outside the root are pruned and reported.
        let escaped: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
        let (root_path, escaped_in) = (root.path().to_path_buf(), Arc::clone(&escaped));
        let mut walk = WalkBuilder::new(&base);
        walk.hidden(!self.hidden.unwrap_or(false))
            .ignore(!all)
            .git_ignore(!all)
            .git_global(!all)
            .git_exclude(!all)
            .parents(!all)
            .follow_links(self.follow.unwrap_or(false))
            .max_depth(self.max_depth)
            .filter_entry(move |e| {
                if ot_core::sys::is_git_dir(e.file_name()) {
                    return false;
                }
                let leaves = e.path_is_symlink()
                    && !ot_core::sys::canonicalize(e.path())
                        .is_ok_and(|p| ot_core::sys::under_root(&p, &root_path));
                if leaves {
                    escaped_in
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(e.path().to_path_buf());
                }
                !leaves
            })
            .sort_by_file_path(Ord::cmp);
        if !all {
            walk.add_custom_ignore_filename(".rgignore");
        }
        let overrides = self.overrides(&base)?;
        if let Some(o) = &overrides {
            walk.overrides(o.clone());
        }
        if let Some(types) = &self.file_type {
            let mut builder = TypesBuilder::new();
            builder.add_defaults();
            for t in types.iter() {
                match t.strip_prefix('!') {
                    Some(name) => builder.negate(name),
                    None => builder.select(t),
                };
            }
            walk.types(builder.build().map_err(|e| e.to_string())?);
        }

        let mut out = Walked::default();
        for entry in walk.build() {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    out.errors.push(e.to_string());
                    continue;
                }
            };
            let Some(ft) = entry.file_type() else {
                continue;
            };
            let wanted = match kind {
                // The starting directory is not listed; a starting file is.
                Kind::File => ft.is_file(),
                Kind::Dir => ft.is_dir() && entry.depth() > 0,
            };
            if !wanted {
                continue;
            }
            if entry.path_is_symlink() && !inside(root, entry.path()) {
                out.errors.push(format!(
                    "{}: symlink leaves the project",
                    root.display(entry.path())
                ));
                continue;
            }
            // Positive globs prune files during the walk but not directories: filter them here.
            if kind == Kind::Dir
                && overrides
                    .as_ref()
                    .is_some_and(|o| !dir_selected(o, entry.path()))
            {
                continue;
            }
            out.paths.push(entry.into_path());
        }
        let escaped = escaped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        out.errors.extend(
            escaped
                .iter()
                .map(|p| format!("{}: symlink leaves the project", root.display(p))),
        );
        Ok(out)
    }

    /// The starting path: must exist, stay inside the root (after resolving symlinks) and not be
    /// in `.git`.
    fn base(&self, root: &Root) -> Result<PathBuf, String> {
        let joined = root.resolve(self.path.as_deref());
        let shown = self.path.as_deref().unwrap_or(".");
        let base =
            ot_core::sys::canonicalize(&joined).map_err(|_| format!("no such path: {shown}"))?;
        let rel = ot_core::sys::strip_root(&base, root.path())
            .ok_or_else(|| format!("path outside the project: {shown}"))?;
        if rel
            .components()
            .any(|c| matches!(c, Component::Normal(n) if ot_core::sys::is_git_dir(n)))
        {
            return Err(format!("path inside .git: {shown}"));
        }
        Ok(base)
    }

    fn overrides(&self, base: &Path) -> Result<Option<Override>, String> {
        let Some(globs) = &self.glob else {
            return Ok(None);
        };
        let mut builder = OverrideBuilder::new(base);
        for g in globs.iter() {
            builder.add(g).map_err(|e| e.to_string())?;
        }
        builder.build().map(Some).map_err(|e| e.to_string())
    }
}

fn inside(root: &Root, path: &Path) -> bool {
    ot_core::sys::canonicalize(path).is_ok_and(|p| ot_core::sys::under_root(&p, root.path()))
}

fn dir_selected(overrides: &Override, dir: &Path) -> bool {
    let m = overrides.matched(dir, true);
    !m.is_ignore() && (overrides.num_whitelists() == 0 || m.is_whitelist())
}
