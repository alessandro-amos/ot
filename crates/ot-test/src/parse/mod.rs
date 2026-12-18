//! Output parsers, one per runner. Each turns a run's output into [`Parsed`]: counts and every
//! failure with its frames (innermost last), first useful message line and full text. `None`
//! means the output has no summary the parser recognizes (the run broke before tests ran).

pub mod cargo;
pub mod django;
pub mod pytest;
pub mod vitest;

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// An assertion failed.
    Fail,
    /// The test raised, or could not be imported, collected or set up.
    Error,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Counts {
    pub passed: usize,
    pub failed: usize,
    pub errors: usize,
    pub skipped: usize,
    pub total: usize,
}

impl Counts {
    /// Sets `total` to the sum of the others.
    #[must_use]
    pub fn summed(mut self) -> Self {
        self.total = self.passed + self.failed + self.errors + self.skipped;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub counts: Counts,
    pub failures: Vec<Found>,
}

/// One failure as the runner printed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// What the runner calls the test (Django `mod.Class.test`, pytest node id, vitest
    /// `file > describe > test`, cargo test name).
    pub id: String,
    pub kind: Kind,
    /// `(path, line)` locations named in the failure, innermost last; paths as printed.
    pub frames: Vec<(String, u32)>,
    pub message: String,
    pub detail: String,
    /// The test module failed to import (Django): the id is the module, taken from its file.
    pub module: bool,
}

static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").unwrap());
static PY_FRAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^\s*File "([^"]+)", line (\d+)"#).unwrap());

/// `text` without terminal color codes.
/// Lines without their end, `\n`, `\r\n` or `\r\r\n` (Windows text-mode output written
/// through another text-mode stream).
fn lines(text: &str) -> Vec<&str> {
    text.lines().map(|l| l.trim_end_matches('\r')).collect()
}

#[must_use]
pub fn strip_ansi(text: &str) -> Cow<'_, str> {
    ANSI.replace_all(text, "")
}

/// Python traceback frames in `lines`, outermost first.
fn python_frames(lines: &[&str]) -> Vec<(String, u32)> {
    lines
        .iter()
        .filter_map(|l| {
            let c = PY_FRAME.captures(l)?;
            Some((c[1].to_owned(), c[2].parse().ok()?))
        })
        .collect()
}

/// The exception line of a Python traceback: the first unindented line after the last frame
/// (its source lines and carets are indented); without frames, the first non-blank line.
fn python_exception(lines: &[&str]) -> String {
    let start = lines
        .iter()
        .rposition(|l| PY_FRAME.is_match(l))
        .map_or(0, |i| i + 1);
    lines[start..]
        .iter()
        .find(|l| !l.trim().is_empty() && !l.starts_with(char::is_whitespace))
        .or_else(|| lines.iter().find(|l| !l.trim().is_empty()))
        .map_or_else(String::new, |l| l.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exception_line_skips_source_and_carets() {
        let tb = [
            "Traceback (most recent call last):",
            "  File \"/p/a.py\", line 3, in f",
            "    x[1]",
            "    ~^^^",
            "IndexError: list index out of range",
            "more",
        ];
        assert_eq!(python_exception(&tb), "IndexError: list index out of range");
        assert_eq!(python_frames(&tb), [("/p/a.py".to_owned(), 3)]);
        assert_eq!(python_exception(&["", "  boom"]), "boom");
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
    }
}
