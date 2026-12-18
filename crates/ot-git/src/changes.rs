//! Diff lines → the definitions they fall in (innermost), with added / removed / modified.

use std::fmt::Write as _;

use schemars::JsonSchema;
use serde::Serialize;

use crate::diff::FileDiff;
use crate::symbols::Def;

/// Hunk lines kept per symbol.
const SYMBOL_DIFF_LINES: usize = 200;
/// Name of lines outside every definition.
pub const TOP: &str = "<module>";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct SymbolChange {
    /// Qualified by its owners; `<module>` for lines outside every definition
    pub name: String,
    pub kind: String,
    /// added | removed | modified
    pub change: &'static str,
    /// Span in the new version (absent when removed)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<u32>,
    pub insertions: usize,
    pub deletions: usize,
    /// Its hunk lines; an enclosing symbol gets only lines outside its children
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
}

/// The innermost definition containing `line` (the one starting last).
fn innermost(defs: &[Def], line: u32) -> Option<&Def> {
    defs.iter()
        .filter(|d| d.line <= line && line <= d.end)
        .max_by_key(|d| (d.line, std::cmp::Reverse(d.end)))
}

/// Changed symbols of one file, by first line in the new version (removed ones first).
#[must_use]
pub fn symbol_changes(
    file: &FileDiff,
    old: &[Def],
    new: &[Def],
    with_diff: bool,
) -> Vec<SymbolChange> {
    struct Touched<'a> {
        name: String,
        kind: &'a str,
        lines: Vec<&'a str>,
    }
    let mut touched: Vec<Touched<'_>> = Vec::new();
    for hunk in &file.hunks {
        let (mut o, mut n) = (hunk.old, hunk.new);
        for line in &hunk.lines {
            let def = match line.as_bytes().first() {
                Some(b'+') => {
                    n += 1;
                    innermost(new, n - 1)
                }
                Some(b'-') => {
                    o += 1;
                    let was = innermost(old, o - 1);
                    was.and_then(|w| new.iter().find(|d| d.name == w.name))
                        .or(was)
                }
                Some(b' ') => {
                    o += 1;
                    n += 1;
                    continue;
                }
                _ => continue,
            };
            let (name, kind) = def.map_or((TOP, "module"), |d| (d.name.as_str(), d.kind));
            match touched.iter_mut().find(|t| t.name == name) {
                Some(t) => t.lines.push(line),
                None => touched.push(Touched {
                    name: name.to_owned(),
                    kind,
                    lines: vec![line],
                }),
            }
        }
    }
    let mut out: Vec<SymbolChange> = touched
        .into_iter()
        .map(|t| {
            let in_old = old.iter().any(|d| d.name == t.name);
            let now = new.iter().find(|d| d.name == t.name);
            let change = match (t.name == TOP, in_old, now.is_some()) {
                (false, false, _) => "added",
                (false, true, false) => "removed",
                _ => "modified",
            };
            let count = |m: char| t.lines.iter().filter(|l| l.starts_with(m)).count();
            let diff = with_diff.then(|| {
                let mut text = t
                    .lines
                    .iter()
                    .take(SYMBOL_DIFF_LINES)
                    .copied()
                    .collect::<Vec<_>>()
                    .join("\n");
                if t.lines.len() > SYMBOL_DIFF_LINES {
                    let _ = write!(text, "\n… {} more lines", t.lines.len() - SYMBOL_DIFF_LINES);
                }
                text
            });
            SymbolChange {
                name: t.name.clone(),
                kind: t.kind.to_owned(),
                change,
                line: now.map(|d| d.line),
                end: now.map(|d| d.end),
                insertions: count('+'),
                deletions: count('-'),
                diff,
            }
        })
        .collect();
    out.sort_by_key(|s| s.line.unwrap_or(0));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{FileDiff, Hunk};

    fn def(name: &str, kind: &'static str, line: u32, end: u32) -> Def {
        Def {
            name: name.into(),
            kind,
            line,
            end,
        }
    }

    #[test]
    fn lines_go_to_the_innermost_symbol_and_changes_are_classified() {
        // old: class A (1-6) { f (2-3), g (5-6) }; new: class A (1-5) { f (2-4), h (6-7) } at 1-7
        let old = [
            def("A", "class", 1, 6),
            def("A.f", "method", 2, 3),
            def("A.g", "method", 5, 6),
        ];
        let new = [
            def("A", "class", 1, 7),
            def("A.f", "method", 2, 4),
            def("A.h", "method", 6, 7),
        ];
        let file = FileDiff {
            file: "a.py".into(),
            from: None,
            status: "modified",
            binary: false,
            hunks: vec![Hunk {
                old: 2,
                new: 2,
                header: String::new(),
                lines: [
                    "     def f(self):",
                    "+        x = 1",
                    "         return 1",
                    " ",
                    "-    def g(self):",
                    "-        pass",
                    "+    def h(self):",
                    "+        pass",
                    "+Z = 1",
                ]
                .map(String::from)
                .to_vec(),
            }],
            ..FileDiff::default()
        };
        let got: Vec<_> = symbol_changes(&file, &old, &new, true)
            .into_iter()
            .map(|s| (s.name, s.change, s.line, s.insertions, s.deletions))
            .collect();
        assert_eq!(
            got,
            [
                ("A.g".into(), "removed", None, 0, 2),
                (TOP.into(), "modified", None, 1, 0),
                ("A.f".into(), "modified", Some(2), 1, 0),
                ("A.h".into(), "added", Some(6), 2, 0),
            ]
        );
    }
}
