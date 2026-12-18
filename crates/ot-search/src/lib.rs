//! `search` extension: `find`, `grep` and `grep_count` in-process on ripgrep's crates.
//!
//! Arguments use ripgrep's flag names, so agents already know them and the schemas need few
//! docs. Walks honor `.gitignore` and skip hidden files unless asked (`no_ignore`, `hidden`);
//! `grep` never reads files on the project's deny list ([`Root::denies`]). Every tool is read-only.

mod grep;
mod scope;

use std::sync::Arc;

use ot_core::config::Options;
use ot_core::{Extension, Page, PageArgs, Root, Routed, Window};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{Json, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

pub use grep::{FileHits, Hit, Line, Matcher, Pattern, TEXT_MAX, clip, group};
pub use scope::{Kind, OneOrMany, Scope, Walked};

/// Builds the extension (`[ext.search]` takes no options).
///
/// # Errors
/// Never; the signature is shared by every extension.
pub fn extension(root: Root, _options: &Options) -> Result<Arc<dyn Extension>, String> {
    Ok(Arc::new(Routed::new(
        Search::new(root),
        Search::tool_router(),
    )))
}

#[derive(Debug, Clone)]
pub struct Search {
    root: Root,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct FindArgs {
    #[serde(flatten)]
    pub scope: Scope,
    /// List directories instead of files
    pub dirs: Option<bool>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct GrepArgs {
    #[serde(flatten)]
    pub pattern: Pattern,
    // Lines of context before and after each hit (rg -C)
    pub context: Option<usize>,
    /// Counts only (rg -c): `lines` stays empty and pages count files
    pub count: Option<bool>,
    #[serde(flatten)]
    pub scope: Scope,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[tool_router]
impl Search {
    #[tool(
        description = "Paths, sorted. 200/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn find(
        &self,
        Parameters(args): Parameters<FindArgs>,
    ) -> Result<Json<Page<String>>, String> {
        let search = self.clone();
        blocking(move || search.find_paths(&args)).await
    }

    #[tool(
        description = "Matching lines grouped by file, sorted. 100/page (200 with `count`).",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn grep(
        &self,
        Parameters(args): Parameters<GrepArgs>,
    ) -> Result<Json<Page<FileHits>>, String> {
        let search = self.clone();
        blocking(move || search.grep_lines(&args)).await
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<Json<T>, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("search task failed: {e}"))?
        .map(Json)
}

impl Search {
    #[must_use]
    pub fn new(root: Root) -> Self {
        Self { root }
    }

    /// # Errors
    /// See [`Scope::walk`].
    pub fn find_paths(&self, args: &FindArgs) -> Result<Page<String>, String> {
        let kind = if args.dirs.unwrap_or(false) {
            Kind::Dir
        } else {
            Kind::File
        };
        let walked = args.scope.walk(&self.root, kind)?;
        let mut window = Window::new(args.page, 200);
        walked.errors.into_iter().for_each(|e| window.error(e));
        window.extend(walked.paths.iter().map(|p| self.root.display(p)));
        Ok(window.finish())
    }

    /// Counts every file in parallel, then builds hits only for files that land in the page, so
    /// memory follows the page size, not the number of matches.
    ///
    /// # Errors
    /// See [`Scope::readable`]; an invalid pattern.
    pub fn grep_lines(&self, args: &GrepArgs) -> Result<Page<FileHits>, String> {
        if args.count == Some(true) {
            return self.count_lines(args);
        }
        let matcher = args.pattern.compile()?;
        let walked = args.scope.readable(&self.root)?;
        let counts = matcher.counts(&walked.paths);
        let mut window = Window::new(args.page, 100);
        walked.errors.into_iter().for_each(|e| window.error(e));
        for (path, count) in walked.paths.iter().zip(counts) {
            let file = self.root.display(path);
            match count {
                Err(e) => window.error(format!("{file}: {e}")),
                Ok(0) => {}
                Ok(n) if window.drops_next(n) => window.skip(n),
                Ok(n) => match matcher.hits(path, &file, args.context.unwrap_or(0)) {
                    Ok(hits) => window.extend(hits.into_iter().map(|h| Hit { count: n, ..h })),
                    Err(e) => window.error(format!("{file}: {e}")),
                },
            }
        }
        let page = window.finish();
        Ok(Page {
            total: page.total,
            items: group(page.items),
            next: page.next,
            errors: page.errors,
        })
    }

    /// One item per file with matches, `lines` empty.
    ///
    /// # Errors
    /// See [`Scope::readable`]; an invalid pattern.
    pub fn count_lines(&self, args: &GrepArgs) -> Result<Page<FileHits>, String> {
        let matcher = args.pattern.compile()?;
        let walked = args.scope.readable(&self.root)?;
        let counts = matcher.counts(&walked.paths);
        let mut window = Window::new(args.page, 200);
        walked.errors.into_iter().for_each(|e| window.error(e));
        for (path, count) in walked.paths.iter().zip(counts) {
            match count {
                Err(e) => window.error(format!("{}: {e}", self.root.display(path))),
                Ok(0) => {}
                Ok(count) => window.push(FileHits {
                    file: self.root.display(path),
                    count,
                    lines: Vec::new(),
                }),
            }
        }
        Ok(window.finish())
    }
}

#[cfg(test)]
mod tests;
