//! `ast` extension: structural code search with ast-grep, in-process, on any built-in tree-sitter
//! language.
//!
//! Queries use ast-grep's vocabulary (`pattern`, `lang`, `selector`, `strictness`, `rule`,
//! `constraints`); the file scope uses ripgrep's flag names, shared with the `search` extension
//! ([`Scope`]). Files are parsed in parallel and in path order; a first pass only counts matches,
//! so memory follows the page, not the number of matches. Files on the project's deny list
//! ([`Root::denies`]) are never read.

mod group;
mod query;

/// Default page size of `grep`.
const GREP_LIMIT: usize = 50;
/// Smallest serialized match: `{"file":"","line":1,"col":1,"end_col":1,"text":""}`.
const MIN_MATCH_BYTES: usize = 48;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ast_grep_core::language::Language;
use ast_grep_language::SupportLang;
use ot_core::config::Options;
use ot_core::{Extension, Page, PageArgs, Root, Routed, Window, max_bytes};
use ot_search::Scope;
use rayon::prelude::*;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{Json, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

pub use group::{FileMatches, FlatMatch, group};
pub use query::{Compiled, Match, Query, Strictness, snippet};

/// Builds the extension (`[ext.ast]` takes no options).
///
/// # Errors
/// Never; the signature is shared by every extension.
pub fn extension(root: Root, _options: &Options) -> Result<Arc<dyn Extension>, String> {
    Ok(Arc::new(Routed::new(Ast::new(root), Ast::tool_router())))
}

#[derive(Debug, Clone)]
pub struct Ast {
    root: Root,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct GrepArgs {
    #[serde(flatten)]
    pub query: Query,
    #[serde(flatten)]
    pub scope: Scope,
    #[serde(flatten)]
    pub page: PageArgs,
    /// Counts only: `matches` stays empty and pages count files
    pub count: Option<bool>,
}

#[tool_router]
impl Ast {
    #[tool(
        description = "Structural code search (ast-grep). 50/page (200 with `count`).",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn grep(
        &self,
        Parameters(args): Parameters<GrepArgs>,
    ) -> Result<Json<Page<FileMatches>>, String> {
        let ast = self.clone();
        blocking(move || ast.grep_matches(&args)).await
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<Json<T>, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("ast task failed: {e}"))?
        .map(Json)
}

/// Files to parse, each with the query compiled for its language.
struct Plan {
    files: Vec<(PathBuf, usize)>,
    compiled: Vec<Compiled>,
    errors: Vec<String>,
}

impl Plan {
    /// Match count per file, in file order, parsed in parallel.
    fn counts(&self) -> Vec<Result<usize, String>> {
        self.files
            .par_iter()
            .map(|(path, c)| self.compiled[*c].count(path))
            .collect()
    }
}

impl Ast {
    #[must_use]
    pub fn new(root: Root) -> Self {
        Self { root }
    }

    /// Counts every file in parallel, then builds only the matches that can land in the page: a
    /// batch of files at a time (parsed in parallel, fed in path order), each file skipping the
    /// matches before `offset` and stopping where the page's room runs out. At most one page's worth
    /// of matches is built per batch, so memory follows the page, not the number of matches.
    ///
    /// # Errors
    /// See [`Ast::plan`].
    pub fn grep_matches(&self, args: &GrepArgs) -> Result<Page<FileMatches>, String> {
        if args.count == Some(true) {
            return self.count_matches(args);
        }
        let plan = self.plan(&args.query, &args.scope)?;
        let counts = plan.counts();
        let mut window = Window::new(args.page, GREP_LIMIT);
        plan.errors.iter().for_each(|e| window.error(e.clone()));
        let mut hits = Vec::new();
        for ((path, c), count) in plan.files.iter().zip(counts) {
            match count {
                Err(e) => window.error(format!("{}: {e}", self.root.display(path))),
                Ok(0) => {}
                Ok(n) => hits.push((path, &plan.compiled[*c], n)),
            }
        }
        let offset = args.page.offset.unwrap_or(0);
        // Most matches a page can hold: the item limit, and the byte cap over the smallest match.
        let room = match args.page.limit.unwrap_or(GREP_LIMIT) {
            0 => usize::MAX,
            n => n,
        }
        .min(max_bytes() / MIN_MATCH_BYTES + 1);
        let (mut seen, mut pushed) = (0, 0);
        for batch in hits.chunks(rayon::current_num_threads() * 4) {
            // Per file: matches before `offset` to skip, then how many to build. Once the page is
            // full every take is 0, so the rest of the walk only counts.
            let full = seen >= offset && window.drops_next(1);
            let mut left = if full { 0 } else { room.saturating_sub(pushed) };
            let ranges: Vec<(usize, usize)> = batch
                .iter()
                .map(|(_, _, n)| {
                    let skip = offset.saturating_sub(seen).min(*n);
                    let take = (n - skip).min(left);
                    seen += n;
                    left -= take;
                    (skip, take)
                })
                .collect();
            let built: Vec<Result<Vec<Match>, String>> = batch
                .par_iter()
                .zip(&ranges)
                .map(|((path, compiled, _), &(skip, take))| match take {
                    0 => Ok(Vec::new()),
                    _ => compiled.matches(path, skip, take),
                })
                .collect();
            for (((path, compiled, n), (skip, _)), built) in batch.iter().zip(ranges).zip(built) {
                let file = self.root.display(path);
                let mut feed = |matches: Vec<Match>, window: &mut Window<FlatMatch>| {
                    pushed += matches.len();
                    window.extend(matches.into_iter().map(|m| FlatMatch {
                        file: file.clone(),
                        count: *n,
                        m,
                    }));
                };
                let mut done = match built {
                    Ok(matches) => {
                        if skip > 0 {
                            window.skip(skip);
                        }
                        let done = skip + matches.len();
                        feed(matches, &mut window);
                        done
                    }
                    Err(e) => {
                        window.error(format!("{file}: {e}"));
                        continue;
                    }
                };
                // Rare: an earlier file failed after the batch was planned and the page still has
                // room, so build more of this file, serially.
                while done < *n && !window.drops_next(n - done) {
                    match compiled.matches(path, done, room) {
                        Ok(matches) if !matches.is_empty() => {
                            done += matches.len();
                            feed(matches, &mut window);
                        }
                        Ok(_) => break, // the file changed since it was counted
                        Err(e) => {
                            window.error(format!("{file}: {e}"));
                            break;
                        }
                    }
                }
                if done < *n && window.drops_next(n - done) {
                    window.skip(n - done);
                }
            }
        }
        Ok(group(window.finish()))
    }

    /// One item per file with matches, `matches` empty.
    ///
    /// # Errors
    /// See [`Ast::plan`].
    pub fn count_matches(&self, args: &GrepArgs) -> Result<Page<FileMatches>, String> {
        let plan = self.plan(&args.query, &args.scope)?;
        let counts = plan.counts();
        let mut window = Window::new(args.page, 200);
        plan.errors.iter().for_each(|e| window.error(e.clone()));
        for ((path, _), count) in plan.files.iter().zip(counts) {
            match count {
                Err(e) => window.error(format!("{}: {e}", self.root.display(path))),
                Ok(0) => {}
                Ok(count) => window.push(FileMatches {
                    file: self.root.display(path),
                    count,
                    matches: Vec::new(),
                }),
            }
        }
        Ok(window.finish())
    }

    /// Readable files in scope paired with the query compiled for their language.
    ///
    /// With `lang`, only files of that language are searched (a file named as `path` is parsed as
    /// `lang` whatever its extension). Without it, each file's language comes from its extension
    /// and files of unknown languages are skipped; a language the query does not compile for is
    /// reported in `errors` and its files skipped, unless no language compiles.
    ///
    /// # Errors
    /// See [`Scope::walk`]; `path` is a denied file; an unknown `lang`; a query ast-grep rejects;
    /// `path` is a single file of unknown language and no `lang`.
    fn plan(&self, query: &Query, scope: &Scope) -> Result<Plan, String> {
        let lang = query.language()?;
        let walked = scope.readable(&self.root)?;
        let single = scope.path.is_some() && self.root.resolve(scope.path.as_deref()).is_file();
        let mut errors = walked.errors;
        let Some(first) = walked.paths.first() else {
            if let Some(lang) = lang {
                query.compile(lang)?; // report a bad query even when nothing is in scope
            }
            return Ok(Plan {
                files: Vec::new(),
                compiled: Vec::new(),
                errors,
            });
        };
        if let Some(lang) = lang {
            let compiled = query.compile(lang)?;
            errors.extend(compiled.warning.clone());
            let files = walked
                .paths
                .into_iter()
                .filter(|p| single || file_lang(p, Some(lang)) == Some(lang))
                .map(|p| (p, 0))
                .collect();
            return Ok(Plan {
                files,
                compiled: vec![compiled],
                errors,
            });
        }
        if single && file_lang(first, None).is_none() {
            return Err(format!(
                "unknown language for {}; pass `lang`",
                self.root.display(first)
            ));
        }
        // Compile once per language present, in order of first appearance.
        let mut slots: Vec<(SupportLang, Option<usize>)> = Vec::new();
        let mut compiled = Vec::new();
        let mut failures = Vec::new();
        let mut files = Vec::new();
        for path in walked.paths {
            let Some(file_lang) = file_lang(&path, None) else {
                continue;
            };
            let known = slots.iter().find(|(l, _)| *l == file_lang).map(|(_, s)| *s);
            let slot = known.unwrap_or_else(|| {
                let slot = match query.compile(file_lang) {
                    Ok(c) => {
                        failures.extend(c.warning.clone());
                        compiled.push(c);
                        Some(compiled.len() - 1)
                    }
                    Err(e) => {
                        failures.push(format!("query skipped for {file_lang}: {e}"));
                        None
                    }
                };
                slots.push((file_lang, slot));
                slot
            });
            if let Some(slot) = slot {
                files.push((path, slot));
            }
        }
        if compiled.is_empty()
            && let Some(first) = failures.first()
        {
            return Err(first.clone());
        }
        errors.extend(failures);
        Ok(Plan {
            files,
            compiled,
            errors,
        })
    }
}

/// The language of a file from its extension, as ast-grep infers it, except `.h`: C++ (whose
/// grammar extends C's) unless the caller asked for C, so C++ headers parse.
fn file_lang(path: &Path, wanted: Option<SupportLang>) -> Option<SupportLang> {
    if path.extension().is_some_and(|e| e == "h") {
        return Some(match wanted {
            Some(SupportLang::C) => SupportLang::C,
            _ => SupportLang::Cpp,
        });
    }
    SupportLang::from_path(path)
}

#[cfg(test)]
mod tests;
