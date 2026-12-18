//! Matches grouped by file: the path is written once per file, while `offset`, `limit`, `total` and
//! `next` count matches, so a file's matches may continue on the next page.
//!
//! Paging itself is [`ot_core::Window`] over flat matches; the page is regrouped afterwards. The byte
//! budget then counts the path once per match, which only makes pages slightly smaller.

use ot_core::Page;
use schemars::JsonSchema;
use serde::Serialize;

use crate::Match;

#[derive(Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FileMatches {
    pub file: String,
    /// Matches in the whole file
    pub count: usize,
    pub matches: Vec<Match>,
}

/// One match with its file, as paged by `Window` before grouping.
#[derive(Debug, Serialize)]
pub struct FlatMatch {
    pub file: String,
    /// Matches in the whole file.
    #[serde(skip)]
    pub count: usize,
    #[serde(flatten)]
    pub m: Match,
}

/// Groups consecutive matches of the same file.
#[must_use]
pub fn group(page: Page<FlatMatch>) -> Page<FileMatches> {
    let mut items: Vec<FileMatches> = Vec::new();
    for FlatMatch { file, count, m } in page.items {
        match items.last_mut() {
            Some(last) if last.file == file => last.matches.push(m),
            _ => items.push(FileMatches {
                file,
                count,
                matches: vec![m],
            }),
        }
    }
    Page {
        total: page.total,
        items,
        next: page.next,
        errors: page.errors,
    }
}
