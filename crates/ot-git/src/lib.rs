//! `git` extension, read-only: `changes` (a diff mapped to the definitions it touches, for
//! reviews), `status` and `log`, through the `git` CLI.
//!
//! Symbols come from the tree-sitter grammars ast-grep ships ([`symbols`]): both versions of a
//! file are parsed in-process, including the old one that only exists in git, so no language
//! server has to start. Git runs in the root or in `repo`, a repository below it; paths in and
//! out are root-relative either way (`--relative`, translated pathspecs); pathspecs and revisions
//! from the agent are never read as options. Files on the deny list ([`Root::denies`]) are left
//! out (counted in `errors`): their diff would show their contents.

mod changes;
pub mod cmd;
pub mod diff;
mod repo;
pub mod symbols;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use ot_core::config::Options;
use ot_core::{Extension, Page, PageArgs, Root, Routed, Window};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{Json, tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use changes::SymbolChange;
use cmd::{BLOB_CAP, DIFF_CAP, SMALL_CAP, git, line, pathspecs};
use diff::{FileDiff, Hunk};
use repo::Repo;

/// Bases tried, in order, when `base` is not given.
const BASES: &[&str] = &[
    "origin/HEAD",
    "origin/develop",
    "origin/main",
    "origin/master",
    "main",
    "master",
];
/// A whole-file diff is attached only up to this many changed lines.
const FILE_DIFF_LINES: usize = 120;
/// Files whose blobs are fetched in one batch.
const PREFETCH: usize = 64;
/// Hunk headers kept per file.
const HUNK_HEADERS: usize = 30;

/// Builds the extension (`[ext.git]` takes no options). Runs nothing.
///
/// # Errors
/// Never; the signature is shared by every extension.
pub fn extension(root: Root, _options: &Options) -> Result<Arc<dyn Extension>, String> {
    Ok(Arc::new(Routed::new(Git::new(root), Git::tool_router())))
}

#[derive(Debug, Clone)]
pub struct Git {
    root: Root,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ChangesArgs {
    /// A git repository under the root, when the root is not one
    pub repo: Option<String>,
    /// Default: origin/HEAD, origin/develop, origin/main, origin/master, main or master
    pub base: Option<String>,
    /// Default: the working tree, untracked files included
    pub head: Option<String>,
    /// Pathspecs
    pub paths: Option<Vec<String>>,
    /// Hunk lines per symbol, or per file when it has none (default true)
    pub diff: Option<bool>,
    // -U
    pub context: Option<u32>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Changes {
    pub base: String,
    pub merge_base: String,
    /// A commit, or `WORKTREE`
    pub head: String,
    #[serde(flatten)]
    pub files: Page<FileChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FileChange {
    pub file: String,
    /// `added`, `modified`, `deleted`, `renamed`, `copied`, `type_changed`, `unmerged`, `untracked`
    pub status: &'static str,
    /// Old path of a rename or copy
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
    pub insertions: usize,
    pub deletions: usize,
    /// For files with definitions in a known grammar
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbols: Option<Vec<SymbolChange>>,
    /// Otherwise: git's hunk headers
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hunks: Option<Vec<String>>,
    /// And the whole diff, when small
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct StatusArgs {
    /// A git repository under the root, when the root is not one
    pub repo: Option<String>,
    /// Pathspecs
    pub paths: Option<Vec<String>>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Status {
    /// Absent when detached
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ahead: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behind: Option<u32>,
    #[serde(flatten)]
    pub files: Page<StatusEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct StatusEntry {
    pub file: String,
    /// As `git status --short` (`XY`: index, worktree)
    pub xy: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct LogArgs {
    /// A git repository under the root, when the root is not one
    pub repo: Option<String>,
    /// Default HEAD
    pub rev: Option<String>,
    /// Pathspecs
    pub paths: Option<Vec<String>>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Commit {
    pub commit: String,
    pub date: String,
    pub author: String,
    pub subject: String,
}

#[tool_router]
impl Git {
    #[tool(
        description = "Review helper: what changed since the merge-base of `base` and `head`, per file, mapped to the definitions touched (innermost; tree-sitter). 50 files/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn changes(
        &self,
        Parameters(args): Parameters<ChangesArgs>,
    ) -> Result<Json<Changes>, String> {
        self.changes_page(args).await.map(Json)
    }

    #[tool(
        description = "Branch, upstream and changed files (`git status`). 200/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn status(
        &self,
        Parameters(args): Parameters<StatusArgs>,
    ) -> Result<Json<Status>, String> {
        self.status_page(args).await.map(Json)
    }

    #[tool(
        description = "Commits reachable from `rev`, newest first. 20/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn log(
        &self,
        Parameters(args): Parameters<LogArgs>,
    ) -> Result<Json<Page<Commit>>, String> {
        self.log_page(args).await.map(Json)
    }
}

impl Git {
    #[must_use]
    pub fn new(root: Root) -> Self {
        Self { root }
    }

    /// Whether the policy withholds `file` (root-relative): its name, or what it resolves to.
    fn withheld(&self, file: &str) -> bool {
        let path = self.root.path().join(file);
        if self.root.denies(&path) {
            return true;
        }
        // A symlink's diff is its target path, not the target's contents.
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_file() => !self.root.may_read(&path),
            _ => false,
        }
    }

    /// # Errors
    /// Not a git repository; unknown `base`/`head`; no merge-base; git fails.
    pub async fn changes_page(&self, args: ChangesArgs) -> Result<Changes, String> {
        let repo = Repo::resolve(&self.root, args.repo.as_deref())?;
        let dir = repo.dir.as_path();
        let paths = repo.specs(args.paths.as_deref())?;
        let base = match args.base {
            Some(b) => b,
            None => default_base(dir).await?,
        };
        let base_id = cmd::commit(dir, &base).await?;
        let head_id = match &args.head {
            Some(h) => Some(cmd::commit(dir, h).await?),
            None => None,
        };
        let tip = head_id.clone().unwrap_or(cmd::commit(dir, "HEAD").await?);
        let merge_base = line(dir, &["merge-base", &base_id, &tip])
            .await
            .map_err(|e| {
                format!(
                    "no merge-base of {base} and {}: {e}",
                    args.head.as_deref().unwrap_or("HEAD")
                )
            })?;
        let mut revs = vec![merge_base.as_str()];
        revs.extend(head_id.as_deref());
        let specs = pathspecs(&paths);
        let mut files = diff_files(dir, &revs, &specs, args.context.unwrap_or(2)).await?;
        for f in &mut files {
            f.file = repo.show(&f.file);
            f.from = f.from.as_deref().map(|o| repo.show(o));
        }
        let untracked = match head_id {
            Some(_) => Vec::new(),
            None => untracked(dir, &specs).await?,
        };

        let mut withheld = 0;
        let mut entries: Vec<FileDiff> = Vec::new();
        for f in files {
            if self.withheld(&f.file) || f.from.as_deref().is_some_and(|o| self.withheld(o)) {
                withheld += 1;
            } else {
                entries.push(f);
            }
        }
        for file in untracked.iter().map(|f| repo.show(f)) {
            if self.withheld(&file) {
                withheld += 1;
            } else {
                entries.push(FileDiff {
                    file,
                    from: None,
                    status: "untracked",
                    binary: false,
                    hunks: Vec::new(),
                    old_blob: None,
                    new_blob: None,
                });
            }
        }
        entries.sort_by(|a, b| a.file.cmp(&b.file));

        let mut window = Window::new(args.page, 50);
        if withheld > 0 {
            window.error(format!(
                "{withheld} changed files withheld by the deny list"
            ));
        }
        let built = Built {
            worktree: head_id.is_none(),
            diff: args.diff.unwrap_or(true),
        };
        // Only files on the page are read and parsed; their blobs come in batches.
        let mut texts = HashMap::new();
        let mut fetched = 0;
        for i in 0..entries.len() {
            if window.drops_next(1) {
                window.skip(1);
                continue;
            }
            if i >= fetched {
                fetched = (i + PREFETCH).min(entries.len());
                let ids: Vec<&str> = entries[i..fetched]
                    .iter()
                    .flat_map(|f| built.blobs(f))
                    .collect();
                texts.extend(cmd::blobs(dir, &ids).await?);
            }
            let f = std::mem::take(&mut entries[i]);
            let (item, error) = self.build(f, &texts, built);
            if let Some(e) = error {
                window.error(e);
            }
            window.push(item);
        }
        Ok(Changes {
            base,
            merge_base: merge_base.chars().take(12).collect(),
            head: head_id.map_or_else(|| "WORKTREE".into(), |h| h.chars().take(12).collect()),
            files: window.finish(),
        })
    }

    /// One file of `changes`, reading the versions it needs (`texts`: blobs by id).
    fn build(
        &self,
        mut f: FileDiff,
        texts: &HashMap<String, Vec<u8>>,
        built: Built,
    ) -> (FileChange, Option<String>) {
        let blob = |id: &Option<String>| {
            id.as_ref()
                .and_then(|id| texts.get(id))
                .and_then(|b| text(b.clone()))
        };
        let parse = !f.binary && symbols::language(&f.file).is_some();
        if f.status == "untracked" {
            let src = self.worktree(&f.file);
            let error = src
                .is_none()
                .then(|| format!("{}: not read (binary, too large or unreadable)", f.file));
            let lines = src.as_deref().map_or(0, |s| s.lines().count());
            f.binary = src.is_none();
            f.hunks = vec![Hunk {
                old: 0,
                new: 1,
                header: String::new(),
                lines: vec!["+".to_owned(); lines],
            }];
            return (file_change(f, Some(""), src.as_deref(), false), error);
        }
        let (old, new) = if parse {
            let new = match f.status {
                "deleted" => Some(String::new()),
                _ if built.worktree => self.worktree(&f.file),
                _ => blob(&f.new_blob),
            };
            let old = match f.status {
                "added" => Some(String::new()),
                _ => blob(&f.old_blob),
            };
            (old, new)
        } else {
            (None, None)
        };
        f.hunks.retain(|h| !h.lines.is_empty());
        (
            file_change(f, old.as_deref(), new.as_deref(), built.diff),
            None,
        )
    }

    /// `file` (root-relative) on disk, through the read policy; `None` when it is a symlink, binary,
    /// too large or unreadable.
    fn worktree(&self, file: &str) -> Option<String> {
        let path = self.root.path().join(file);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > BLOB_CAP as u64 {
            return None;
        }
        let path = self.root.check_read(&path).ok()?;
        text(std::fs::read(path).ok()?)
    }

    /// # Errors
    /// Not a git repository; git fails.
    pub async fn status_page(&self, args: StatusArgs) -> Result<Status, String> {
        let repo = Repo::resolve(&self.root, args.repo.as_deref())?;
        let dir = repo.dir.as_path();
        let paths = repo.specs(args.paths.as_deref())?;
        let prefix = line(dir, &["rev-parse", "--show-prefix"]).await?;
        let mut command = vec!["status", "--porcelain=v1", "-z", "--branch"];
        command.extend(pathspecs(&paths));
        let raw = git(dir, &command, SMALL_CAP).await?;
        let mut fields = raw
            .split(|&b| b == 0)
            .map(|f| String::from_utf8_lossy(f).into_owned());
        let mut status = Status {
            branch: None,
            upstream: None,
            ahead: None,
            behind: None,
            files: Page {
                total: 0,
                items: Vec::new(),
                next: None,
                errors: None,
            },
        };
        let mut entries = Vec::new();
        let mut withheld = 0;
        while let Some(field) = fields.next() {
            if let Some(head) = field.strip_prefix("## ") {
                branch_header(head, &mut status);
                continue;
            }
            if field.len() < 4 {
                continue;
            }
            let xy = field[..2].to_owned();
            let path = field[3..].to_owned();
            let from = if xy.contains(['R', 'C']) {
                fields.next()
            } else {
                None
            };
            // Porcelain paths are repository-relative.
            let Some(file) = path.strip_prefix(&prefix).map(|p| repo.show(p)) else {
                continue;
            };
            if self.withheld(&file) {
                withheld += 1;
                continue;
            }
            let from = from.map(|f| repo.show(f.strip_prefix(&prefix).unwrap_or(&f)));
            entries.push(StatusEntry { file, xy, from });
        }
        let mut window = Window::new(args.page, 200);
        if withheld > 0 {
            window.error(format!("{withheld} files withheld by the deny list"));
        }
        window.extend(entries);
        status.files = window.finish();
        Ok(status)
    }

    /// # Errors
    /// Unknown `rev`; git fails.
    pub async fn log_page(&self, args: LogArgs) -> Result<Page<Commit>, String> {
        let repo = Repo::resolve(&self.root, args.repo.as_deref())?;
        let dir = repo.dir.as_path();
        let paths = repo.specs(args.paths.as_deref())?;
        let rev = cmd::commit(dir, args.rev.as_deref().unwrap_or("HEAD")).await?;
        let specs = pathspecs(&paths);
        let mut count = vec!["rev-list", "--count", rev.as_str()];
        count.extend(&specs);
        let total: usize = line(dir, &count)
            .await?
            .parse()
            .map_err(|e| format!("git rev-list: {e}"))?;
        let offset = args.page.offset.unwrap_or(0);
        let limit = match args.page.limit.unwrap_or(20) {
            0 => total.max(1),
            n => n,
        };
        let skip = format!("--skip={offset}");
        let max = format!("--max-count={limit}");
        let mut command = vec![
            "log",
            "--no-color",
            "--format=%H%x1f%aI%x1f%an%x1f%s%x1e",
            &skip,
            &max,
            rev.as_str(),
        ];
        command.extend(&specs);
        let raw = git(dir, &command, SMALL_CAP).await?;
        let commits = String::from_utf8_lossy(&raw)
            .split('\x1e')
            .filter_map(|r| {
                let mut f = r.trim_start_matches('\n').split('\x1f');
                Some(Commit {
                    commit: f.next()?.chars().take(12).collect(),
                    date: f.next()?.to_owned(),
                    author: f.next()?.to_owned(),
                    subject: f.next()?.to_owned(),
                })
            })
            .collect::<Vec<_>>();
        // The byte cap may cut the page further.
        let mut window = Window::new(
            PageArgs {
                offset: None,
                limit: Some(0),
            },
            0,
        );
        window.extend(commits);
        let page = window.finish();
        let end = offset + page.items.len();
        let next = (end < total && !page.items.is_empty()).then_some(end);
        Ok(Page {
            total,
            items: page.items,
            next,
            errors: None,
        })
    }
}

/// Changed files between `revs` with their hunks.
async fn diff_files(
    dir: &Path,
    revs: &[&str],
    specs: &[&str],
    context: u32,
) -> Result<Vec<FileDiff>, String> {
    let mut list = vec!["diff", "-z", "--raw", "--no-abbrev", "-M", "--relative"];
    list.extend(revs);
    list.extend(specs);
    let mut files = diff::raw(&git(dir, &list, SMALL_CAP).await?);
    let context = format!("-U{context}");
    let mut patch = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "-M",
        "--relative",
        &context,
    ];
    patch.extend(revs);
    patch.extend(specs);
    let text = git(dir, &patch, DIFF_CAP).await?;
    diff::attach(&mut files, &String::from_utf8_lossy(&text));
    Ok(files)
}

/// Untracked, not ignored files under `dir`.
async fn untracked(dir: &Path, specs: &[&str]) -> Result<Vec<String>, String> {
    let mut ls = vec!["ls-files", "-z", "--others", "--exclude-standard"];
    ls.extend(specs);
    let raw = git(dir, &ls, SMALL_CAP).await?;
    Ok(raw
        .split(|&b| b == 0)
        .filter(|f| !f.is_empty())
        .map(|f| String::from_utf8_lossy(f).into_owned())
        .collect())
}

/// How `changes` builds files.
#[derive(Debug, Clone, Copy)]
struct Built {
    /// The new side is the working tree
    worktree: bool,
    diff: bool,
}

impl Built {
    /// Blob ids `f` needs for its symbols.
    fn blobs(self, f: &FileDiff) -> Vec<&str> {
        if f.binary || f.status == "untracked" || symbols::language(&f.file).is_none() {
            return Vec::new();
        }
        let mut ids = Vec::new();
        if f.status != "added" {
            ids.extend(f.old_blob.as_deref());
        }
        if !self.worktree && f.status != "deleted" {
            ids.extend(f.new_blob.as_deref());
        }
        ids
    }
}

/// The first of [`BASES`] that exists.
async fn default_base(dir: &Path) -> Result<String, String> {
    for b in BASES {
        if cmd::resolve(dir, b).await?.is_some() {
            return Ok((*b).to_owned());
        }
    }
    Err("no default base (origin/HEAD, origin/develop, origin/main, origin/master, main, master); pass `base`".into())
}

/// Text of a file version; `None` for binary (a NUL in the first 8 KiB).
fn text(bytes: Vec<u8>) -> Option<String> {
    if bytes.iter().take(8 << 10).any(|&b| b == 0) {
        return None;
    }
    Some(
        String::from_utf8(bytes)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
    )
}

/// One file of `changes`: symbols when either version has definitions, hunk headers otherwise.
fn file_change(f: FileDiff, old: Option<&str>, new: Option<&str>, want_diff: bool) -> FileChange {
    let (insertions, deletions) = (f.count('+'), f.count('-'));
    let mut out = FileChange {
        file: f.file.clone(),
        status: f.status,
        from: f.from.clone(),
        binary: f.binary,
        insertions,
        deletions,
        symbols: None,
        hunks: None,
        diff: None,
    };
    if f.binary {
        return out;
    }
    let lang = symbols::language(&f.file);
    let old_lang = f.from.as_deref().map_or(lang, symbols::language);
    let defs = |lang, src: Option<&str>| match (lang, src) {
        (Some(l), Some(s)) => symbols::definitions(l, s),
        _ => Vec::new(),
    };
    let (old_defs, new_defs) = (defs(old_lang, old), defs(lang, new));
    let parsed = old.is_some() && new.is_some();
    if parsed && !(old_defs.is_empty() && new_defs.is_empty()) {
        out.symbols = Some(changes::symbol_changes(&f, &old_defs, &new_defs, want_diff));
        return out;
    }
    let mut headers: Vec<String> = f
        .hunks
        .iter()
        .map(|h| h.header.clone())
        .filter(|h| !h.is_empty())
        .collect();
    headers.sort();
    headers.dedup();
    headers.truncate(HUNK_HEADERS);
    out.hunks = (!headers.is_empty()).then_some(headers);
    if want_diff && insertions + deletions <= FILE_DIFF_LINES && insertions + deletions > 0 {
        let lines: Vec<&str> = f
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .map(String::as_str)
            .collect();
        out.diff = Some(lines.join("\n"));
    }
    out
}

/// `## main...origin/main [ahead 1, behind 2]`, `## HEAD (no branch)`, `## No commits yet on x`.
fn branch_header(head: &str, status: &mut Status) {
    let (names, counts) = match head.split_once(" [") {
        Some((n, c)) => (n, Some(c.trim_end_matches(']'))),
        None => (head, None),
    };
    if names.starts_with("HEAD (no branch)") {
        return;
    }
    let names = names
        .strip_prefix("No commits yet on ")
        .or_else(|| names.strip_prefix("Initial commit on "))
        .unwrap_or(names);
    match names.split_once("...") {
        Some((b, u)) => {
            status.branch = Some(b.to_owned());
            status.upstream = Some(u.to_owned());
        }
        None => status.branch = Some(names.to_owned()),
    }
    for part in counts.unwrap_or("").split(", ") {
        if let Some(n) = part.strip_prefix("ahead ") {
            status.ahead = n.parse().ok();
        } else if let Some(n) = part.strip_prefix("behind ") {
            status.behind = n.parse().ok();
        }
    }
}

#[cfg(test)]
mod tests;
