//! `source`: the text of symbols, cut from the file at the ranges the server's outline gives
//! (whatever the server counts as part of the symbol: attributes, doc comments, decorators).

use lsp_types::{Position, Range, SymbolKind};
use ot_core::{Page, PageArgs, Window, max_bytes};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Lsp, Ranged, text};

/// Room kept around one item for the page envelope.
const ENVELOPE: usize = 1024;

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SourceArgs {
    pub file: String,
    /// As `symbols` names them, the bare name, or any `Owner.name` suffix; each match is returned
    pub names: Option<Vec<String>>,
    /// Instead of `names`: the innermost symbol around this line (and `col`)
    pub line: Option<u32>,
    pub col: Option<u32>,
    /// Per symbol, 1 = its first line
    pub from_line: Option<usize>,
    /// Per symbol; 0 = to the end
    pub lines: Option<usize>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Source {
    /// As `symbols` names it
    pub name: String,
    pub kind: String,
    /// First and last line of the symbol in the file
    pub line: u32,
    pub end: u32,
    pub src: String,
    /// `from_line` for the rest
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_line: Option<usize>,
}

impl Lsp {
    /// # Errors
    /// See [`Lsp::open`]; neither `names` nor `line`; `line` outside the file.
    pub async fn source_page(&self, args: SourceArgs) -> Result<Page<Source>, String> {
        let (symbols, text) = self.ranged_symbols(&args.file).await?;
        let lines: Vec<&str> = text.lines().collect();
        let mut window = Window::new(args.page, 0);
        let chosen: Vec<&Ranged> = match (&args.names, args.line) {
            (Some(names), _) if !names.is_empty() => {
                let sep = if self.separator_is_colons(&args.file) {
                    "::"
                } else {
                    "."
                };
                for name in names {
                    if !symbols.iter().any(|s| matches(s, name, sep)) {
                        window.error(format!("{name}: no such symbol in {}", args.file));
                    }
                }
                symbols
                    .iter()
                    .filter(|s| names.iter().any(|n| matches(s, n, sep)))
                    .collect()
            }
            (_, Some(line)) => {
                if line == 0 || line as usize > lines.len().max(1) {
                    return Err(format!(
                        "line {line} out of range (1..{})",
                        lines.len().max(1)
                    ));
                }
                let row = line - 1;
                let at = args.col.map(|c| Position {
                    line: row,
                    character: text::col_to_utf16(lines.get(row as usize).unwrap_or(&""), c),
                });
                let found = around(&symbols, row, at);
                if found.is_none() {
                    window.error(format!("no symbol around {}:{line}", args.file));
                }
                found.into_iter().collect()
            }
            _ => return Err("pass `names` or `line`".into()),
        };
        let budget = max_bytes().saturating_sub(ENVELOPE).max(1);
        let from = args.from_line.unwrap_or(1);
        let count = args.lines.unwrap_or(0);
        window.extend(
            chosen
                .into_iter()
                .map(|s| cut(s, &lines, from, count, budget)),
        );
        Ok(window.finish())
    }

    fn separator_is_colons(&self, file: &str) -> bool {
        let path = self.root.resolve(Some(file));
        self.languages
            .for_file(&path)
            .is_ok_and(|(l, _)| l.name == "rust" || l.name == "cpp")
    }
}

/// `name` is the symbol's outline name, its bare name, or a suffix of its owner chain at a
/// separator.
fn matches(s: &Ranged, name: &str, sep: &str) -> bool {
    s.symbol.name == name
        || s.path == name
        || s.path
            .strip_suffix(name)
            .is_some_and(|head| head.ends_with(sep))
}

/// Lines `[first, last]` (0-based) of a range; an end at column 0 of the next line is exclusive.
fn span(r: Range) -> (u32, u32) {
    let last = if r.end.character == 0 && r.end.line > r.start.line {
        r.end.line - 1
    } else {
        r.end.line
    };
    (r.start.line, last.max(r.start.line))
}

fn contains(r: Range, row: u32, at: Option<Position>) -> bool {
    if let Some(p) = at {
        r.start <= p && p <= r.end
    } else {
        let (first, last) = span(r);
        first <= row && row <= last
    }
}

/// Kinds that are values, not definitions with a body: chosen around a position only when the
/// position is on their name or nothing else contains it.
fn is_value(kind: SymbolKind) -> bool {
    [
        SymbolKind::VARIABLE,
        SymbolKind::CONSTANT,
        SymbolKind::FIELD,
        SymbolKind::PROPERTY,
        SymbolKind::ENUM_MEMBER,
        SymbolKind::TYPE_PARAMETER,
        SymbolKind::KEY,
        SymbolKind::STRING,
        SymbolKind::NUMBER,
        SymbolKind::BOOLEAN,
        SymbolKind::ARRAY,
        SymbolKind::NULL,
        SymbolKind::EVENT,
        SymbolKind::OPERATOR,
    ]
    .contains(&kind)
}

/// The innermost symbol around `row` (or `at`): one named there first, then a definition with a
/// body, then any.
fn around(symbols: &[Ranged], row: u32, at: Option<Position>) -> Option<&Ranged> {
    let innermost = |pick: &dyn Fn(&Ranged) -> bool| {
        symbols
            .iter()
            .filter(|s| contains(s.range, row, at) && pick(s))
            .max_by_key(|s| {
                let (first, last) = span(s.range);
                (first, std::cmp::Reverse(last), s.range.start.character)
            })
    };
    let named = |s: &Ranged| match at {
        Some(_) => contains(s.selection, row, at),
        None => s.selection.start.line == row,
    };
    innermost(&named)
        .or_else(|| innermost(&|s: &Ranged| !is_value(s.kind)))
        .or_else(|| innermost(&|_| true))
}

/// The symbol's lines `[from, from + count)` (1-based within the symbol; `count` 0 = to the end),
/// cut at a line so the item stays within `budget` bytes, at least one line.
fn cut(s: &Ranged, lines: &[&str], from: usize, count: usize, budget: usize) -> Source {
    let (first, last) = span(s.range);
    let body = lines
        .get(first as usize..=(last as usize).min(lines.len().saturating_sub(1)))
        .unwrap_or_default();
    let total = body.len();
    let mut item = Source {
        name: s.symbol.name.clone(),
        kind: s.symbol.kind.clone(),
        line: first + 1,
        end: last + 1,
        src: String::new(),
        next_line: Some(total),
    };
    let room = budget.saturating_sub(json_len(&item));
    let start = from.max(1) - 1;
    let stop = if count == 0 {
        total
    } else {
        start.saturating_add(count).min(total)
    };
    let mut shown: Vec<&str> = Vec::new();
    let mut used = 0;
    for line in body.get(start..stop).unwrap_or_default() {
        let size = json_len(line); // the quotes pay for the `\n` escape
        if !shown.is_empty() && used + size > room {
            break;
        }
        used += size;
        shown.push(line);
    }
    let end = start + shown.len();
    item.src = shown.join("\n");
    item.next_line = (end < total && start < total).then_some(end + 1);
    item
}

fn json_len(value: &(impl Serialize + ?Sized)) -> usize {
    serde_json::to_vec(value).map_or(0, |v| v.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Symbol;

    fn sym(name: &str, path: &str, kind: SymbolKind, range: (u32, u32), sel: u32) -> Ranged {
        let r = |a: u32, b: u32| Range {
            start: Position {
                line: a,
                character: 0,
            },
            end: Position {
                line: b,
                character: 3,
            },
        };
        Ranged {
            symbol: Symbol {
                line: sel + 1,
                col: 1,
                kind: "fn".into(),
                name: name.into(),
                detail: None,
            },
            path: path.into(),
            kind,
            range: r(range.0, range.1),
            selection: r(sel, sel),
        }
    }

    #[test]
    fn names_match_outline_name_bare_name_or_chain_suffix() {
        let s = sym(
            "Inner.run",
            "Outer.Inner.run",
            SymbolKind::METHOD,
            (2, 4),
            2,
        );
        for name in ["Inner.run", "run", "Outer.Inner.run"] {
            assert!(matches(&s, name, "."), "{name}");
        }
        for name in ["un", "Outer.run", "r", "nner.run"] {
            assert!(!matches(&s, name, "."), "{name}");
        }
    }

    #[test]
    fn around_prefers_the_named_symbol_then_a_body_then_any() {
        let symbols = [
            sym("C", "C", SymbolKind::CLASS, (0, 9), 0),
            sym("C.m", "C.m", SymbolKind::METHOD, (2, 6), 2),
            sym("C.m.x", "C.m.x", SymbolKind::VARIABLE, (3, 3), 3),
            sym("K", "K", SymbolKind::CONSTANT, (11, 13), 11),
        ];
        let name = |row| around(&symbols, row, None).map(|s| s.path.as_str());
        assert_eq!(name(3), Some("C.m.x"), "on its name");
        assert_eq!(name(4), Some("C.m"), "inside the method body");
        assert_eq!(name(8), Some("C"));
        assert_eq!(name(12), Some("K"), "only a value contains it");
        assert_eq!(name(10), None);
    }

    #[test]
    fn cut_windows_lines_and_bytes() {
        let lines = ["a", "def f():", "    one", "    two", "    three", "b"];
        let s = sym("f", "f", SymbolKind::FUNCTION, (1, 4), 1);
        let all = cut(&s, &lines, 1, 0, 10_000);
        assert_eq!((all.line, all.end, all.next_line), (2, 5, None));
        assert_eq!(all.src, "def f():\n    one\n    two\n    three");
        let mid = cut(&s, &lines, 2, 2, 10_000);
        assert_eq!(
            (mid.src.as_str(), mid.next_line),
            ("    one\n    two", Some(4))
        );
        // Room for the header (with `next_line`) and the first three lines (10 + 9 + 9 bytes).
        let header = json_len(&Source {
            src: String::new(),
            next_line: Some(4),
            ..all.clone()
        });
        let tight = cut(&s, &lines, 1, 0, header + 30);
        assert_eq!(
            (tight.src.as_str(), tight.next_line),
            ("def f():\n    one\n    two", Some(4))
        );
        let tiny = cut(&s, &lines, 1, 0, 1);
        assert_eq!((tiny.src.as_str(), tiny.next_line), ("def f():", Some(2)));
    }

    #[test]
    fn an_end_at_column_zero_excludes_that_line() {
        let r = Range {
            start: Position {
                line: 1,
                character: 0,
            },
            end: Position {
                line: 4,
                character: 0,
            },
        };
        assert_eq!(span(r), (1, 3));
    }
}
