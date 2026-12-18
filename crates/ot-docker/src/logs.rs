//! Log filtering: ANSI stripping, level and regex filters, collapsing of repeated lines.

use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("valid regex"));
static LEVEL: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"\b(TRACE|DEBUG|INFO|NOTICE|WARN(?:ING)?|ERROR|CRITICAL|FATAL|PANIC|EXCEPTION|Traceback)\b",
    )
    .case_insensitive(true)
    .build()
    .expect("valid regex")
});

/// Minimum level of the lines kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Trace,
    Debug,
    Info,
    #[serde(alias = "warning")]
    Warn,
    Error,
    #[serde(alias = "fatal")]
    Critical,
}

/// Level named by a line, from the first level word in it.
fn line_level(line: &str) -> Option<Level> {
    let word = LEVEL.captures(line)?.get(1)?.as_str().to_ascii_lowercase();
    Some(match word.as_str() {
        "trace" => Level::Trace,
        "debug" => Level::Debug,
        "info" | "notice" => Level::Info,
        "warn" | "warning" => Level::Warn,
        "error" | "exception" | "traceback" => Level::Error,
        _ => Level::Critical,
    })
}

#[derive(Debug, Default)]
pub struct Filter {
    pub grep: Option<Regex>,
    pub level: Option<Level>,
    /// Newest lines kept after collapsing; 0 = all.
    pub max_lines: usize,
    /// Longer lines are cut; 0 = no cut.
    pub max_line_chars: usize,
}

/// Logs of one container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ContainerLogs {
    pub container: String,
    // Lines read
    pub read: usize,
    // Lines that passed the filters, before collapsing
    pub matched: usize,
    /// Newest last; repeats collapsed as `line  [×N]`, long lines cut as `…(+N)`
    pub lines: Vec<String>,
}

impl Filter {
    /// Applies the filters to the raw output of `docker logs`.
    #[must_use]
    pub fn apply(&self, container: String, raw: &str) -> ContainerLogs {
        let raw: Vec<String> = raw
            .lines()
            .flat_map(|l| l.split('\r'))
            .map(|l| ANSI.replace_all(l, "").trim_end().to_owned())
            .collect();
        let kept = self.keep(&raw);
        let matched = kept.len();
        let mut lines = collapse(&kept);
        if self.max_lines > 0 && lines.len() > self.max_lines {
            lines.drain(..lines.len() - self.max_lines);
        }
        if self.max_line_chars > 0 {
            for line in &mut lines {
                cut(line, self.max_line_chars);
            }
        }
        ContainerLogs {
            container,
            read: raw.len(),
            matched,
            lines,
        }
    }

    /// With a `level`, lines without a level word are kept only as continuations (indented, or a
    /// traceback header) of a kept entry.
    fn keep<'a>(&self, raw: &'a [String]) -> Vec<&'a str> {
        let mut kept = Vec::new();
        let mut in_entry = false;
        for line in raw.iter().map(String::as_str).filter(|l| !l.is_empty()) {
            if let Some(min) = self.level {
                match line_level(line) {
                    None => {
                        let continues = line.starts_with(char::is_whitespace)
                            || line.starts_with("Traceback")
                            || line.starts_with("During handling");
                        if !(in_entry && continues) {
                            continue;
                        }
                    }
                    Some(level) if level < min => {
                        in_entry = false;
                        continue;
                    }
                    Some(_) => in_entry = true,
                }
            }
            if self.grep.as_ref().is_some_and(|rx| !rx.is_match(line)) {
                continue;
            }
            kept.push(line);
        }
        kept
    }
}

fn collapse(lines: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut run = 0;
    for (i, line) in lines.iter().enumerate() {
        run += 1;
        if lines.get(i + 1) == Some(line) {
            continue;
        }
        out.push(if run == 1 {
            (*line).to_owned()
        } else {
            format!("{line}  [×{run}]")
        });
        run = 0;
    }
    out
}

fn cut(line: &mut String, width: usize) {
    let chars = line.chars().count();
    if chars <= width {
        return;
    }
    let end = line
        .char_indices()
        .nth(width)
        .map_or(line.len(), |(i, _)| i);
    line.truncate(end);
    let _ = write!(line, "…(+{})", chars - width);
}
