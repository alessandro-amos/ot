//! Line matching on ripgrep's engine.
//!
//! A hit is one matching line, in both normal and multiline mode (a match spanning three lines is
//! three hits), so `total`, `count` and `rg -c` agree. Counting is cheap and parallel; hits are
//! only built for the files that land in the requested page.

use std::collections::VecDeque;
use std::path::Path;

use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{
    BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkMatch,
};
use rayon::prelude::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Longest text kept per line; longer lines end with `…`.
pub const TEXT_MAX: usize = 200;

/// Field names and meaning follow ripgrep's flags.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct Pattern {
    /// Rust regex (literal with `fixed_strings`)
    pub pattern: String,
    pub fixed_strings: Option<bool>,
    pub ignore_case: Option<bool>,
    // Ignore case unless the pattern has an uppercase letter (rg -S)
    pub smart_case: Option<bool>,
    // Whole words only (rg -w)
    pub word: Option<bool>,
    /// Each spanned line is a hit
    pub multiline: Option<bool>,
}

/// One matching line, as returned inside [`FileHits`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Line {
    pub line: u64,
    /// Trimmed, ≤200 chars
    pub text: String,
    // Up to `context` lines before (matching lines included)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Vec<String>>,
    // Up to `context` lines after (matching lines included)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Vec<String>>,
}

/// Matching lines of one file: the path is written once per file, not once per line.
#[derive(Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FileHits {
    pub file: String,
    /// Matching lines in the whole file
    pub count: usize,
    pub lines: Vec<Line>,
}

/// A matching line with its file: the unit that is counted and paged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hit {
    pub file: String,
    /// Matching lines in the whole file (set by the caller, which counted them first).
    #[serde(skip)]
    pub count: usize,
    #[serde(flatten)]
    pub line: Line,
}

/// Groups consecutive hits of the same file (hits arrive in path order, so each file appears
/// once per page; a file split across pages starts the next page again).
#[must_use]
pub fn group(hits: Vec<Hit>) -> Vec<FileHits> {
    let mut out: Vec<FileHits> = Vec::new();
    for hit in hits {
        match out.last_mut() {
            Some(last) if last.file == hit.file => last.lines.push(hit.line),
            _ => out.push(FileHits {
                file: hit.file,
                count: hit.count,
                lines: vec![hit.line],
            }),
        }
    }
    out
}

/// A compiled [`Pattern`].
pub struct Matcher {
    regex: RegexMatcher,
    multiline: bool,
}

impl Pattern {
    /// # Errors
    /// An invalid pattern.
    pub fn compile(&self) -> Result<Matcher, String> {
        let multiline = self.multiline.unwrap_or(false);
        let regex = RegexMatcherBuilder::new()
            .case_insensitive(self.ignore_case.unwrap_or(false))
            .case_smart(self.smart_case.unwrap_or(false))
            .fixed_strings(self.fixed_strings.unwrap_or(false))
            .word(self.word.unwrap_or(false))
            .multi_line(multiline)
            .build(&self.pattern)
            .map_err(|e| e.to_string())?;
        Ok(Matcher { regex, multiline })
    }
}

impl Matcher {
    fn searcher(&self, context: usize) -> Searcher {
        SearcherBuilder::new()
            .line_number(true)
            .multi_line(self.multiline)
            .before_context(context)
            .after_context(context)
            .binary_detection(BinaryDetection::quit(0))
            .build()
    }

    /// Matching-line count per file, in the order of `files`, searched in parallel.
    pub fn counts(&self, files: &[impl AsRef<Path> + Sync]) -> Vec<Result<usize, String>> {
        files
            .par_iter()
            .map_init(
                || self.searcher(0),
                |searcher, path| {
                    let mut count = Count(0);
                    searcher
                        .search_path(&self.regex, path.as_ref(), &mut count)
                        .map(|()| count.0)
                        .map_err(|e| e.to_string())
                },
            )
            .collect()
    }

    /// Hits of one file, with `context` lines attached.
    ///
    /// # Errors
    /// The file cannot be read.
    pub fn hits(&self, path: &Path, file: &str, context: usize) -> Result<Vec<Hit>, String> {
        let mut collect = Collect::new(file, context);
        self.searcher(context)
            .search_path(&self.regex, path, &mut collect)
            .map_err(|e| e.to_string())?;
        Ok(collect.hits)
    }
}

/// Lines of a sink chunk (a multiline match can hold several).
fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split_inclusive(|b| *b == b'\n')
}

struct Count(usize);

impl Sink for &mut Count {
    type Error = std::io::Error;

    fn matched(&mut self, _: &Searcher, m: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        self.0 += lines(m.bytes()).count();
        Ok(true)
    }
}

/// Builds hits. `recent` keeps the last `context` lines seen (context or matching) for `before`;
/// `open` are hits still collecting `after` lines. The searcher reports a line shared by two
/// contexts only once, so both lists are fed from every line, not from context events alone.
struct Collect<'a> {
    file: &'a str,
    context: usize,
    hits: Vec<Hit>,
    recent: VecDeque<(u64, String)>,
    open: Vec<usize>,
}

impl<'a> Collect<'a> {
    fn new(file: &'a str, context: usize) -> Self {
        Self {
            file,
            context,
            hits: Vec::new(),
            recent: VecDeque::new(),
            open: Vec::new(),
        }
    }

    fn line(&mut self, number: u64, bytes: &[u8], is_match: bool) {
        let text = clip(&String::from_utf8_lossy(bytes));
        let ctx = self.context as u64;
        if ctx > 0 {
            let hits = &mut self.hits;
            self.open.retain(|&i| {
                let hit = &mut hits[i].line;
                if number > hit.line && number <= hit.line + ctx {
                    hit.after.get_or_insert_with(Vec::new).push(text.clone());
                }
                number < hit.line + ctx
            });
        }
        if is_match {
            let before = (ctx > 0).then(|| {
                self.recent
                    .iter()
                    .filter(|(n, _)| *n < number && *n + ctx >= number)
                    .map(|(_, t)| t.clone())
                    .collect()
            });
            self.hits.push(Hit {
                file: self.file.to_owned(),
                count: 0,
                line: Line {
                    line: number,
                    text: text.clone(),
                    before,
                    after: (ctx > 0).then(Vec::new),
                },
            });
            if ctx > 0 {
                self.open.push(self.hits.len() - 1);
            }
        }
        if ctx > 0 {
            self.recent.push_back((number, text));
            if self.recent.len() > self.context {
                self.recent.pop_front();
            }
        }
    }
}

impl Sink for &mut Collect<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, _: &Searcher, m: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        let first = m.line_number().unwrap_or(0);
        for (i, line) in (0u64..).zip(lines(m.bytes())) {
            self.line(first + i, line, true);
        }
        Ok(true)
    }

    fn context(&mut self, _: &Searcher, c: &SinkContext<'_>) -> Result<bool, Self::Error> {
        if matches!(c.kind(), SinkContextKind::Before | SinkContextKind::After) {
            let first = c.line_number().unwrap_or(0);
            for (i, line) in (0u64..).zip(lines(c.bytes())) {
                self.line(first + i, line, false);
            }
        }
        Ok(true)
    }
}

/// Trims and cuts a line at [`TEXT_MAX`] chars (on a char boundary), marking the cut with `…`.
#[must_use]
pub fn clip(line: &str) -> String {
    let line = line.trim();
    match line.char_indices().nth(TEXT_MAX) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_owned(),
    }
}
