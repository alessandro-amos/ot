//! Raw UI where the design system has a component or a token.
//!
//! Rules (all on by default, `check = [...]` picks some):
//! - `native`: a raw element from the `replace` table (`<button>`, `<input>`…), with the component
//!   to use and its import line. `<input type="hidden">` draws nothing and is not reported.
//! - `hex`: a hexadecimal color (3, 4, 6 or 8 digits) in a template, script or style. A slot
//!   shorthand (`<template #add>`), an HTML entity (`&#123;`), a URL anchor and a private field
//!   (`this.#abc`) are not colors.
//! - `arbitrary`: a Tailwind arbitrary value (`w-[320px]`, `md:bg-[#fff]`). An arbitrary variant
//!   (`data-[state=open]:`, `group-[.on]:`) selects a state and is not reported; the class after
//!   it is checked on its own.
//! - `inline-style`: `style`/`:style` that sets a color, background, border (radius included),
//!   outline, shadow, fill or stroke. Position and size stay free.
//!
//! Comments never count (HTML, block and line comments are blanked first, positions kept).

use std::sync::LazyLock;

use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::sfc::{self, BlockKind, Lines, clip};
use crate::template;

/// Longest `text` of a violation.
const TEXT_MAX: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Rule {
    Native,
    Hex,
    Arbitrary,
    InlineStyle,
}

impl Rule {
    pub const ALL: [Self; 4] = [Self::Native, Self::Hex, Self::Arbitrary, Self::InlineStyle];
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Violation {
    pub file: String,
    pub line: usize,
    pub rule: Rule,
    pub text: String,
    /// The component to use and its import line
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggest: Option<String>,
}

/// A violation before its file is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub line: usize,
    pub rule: Rule,
    pub text: String,
    pub suggest: Option<String>,
}

/// What to check and how to suggest.
pub struct Checker<'a> {
    pub rules: &'a [Rule],
    /// Raw element → suggestion (component name, with its import line when known).
    pub replace: &'a [(String, String)],
}

static ARBITRARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:[\w-]+:)*!?-?[a-z][a-z0-9]*(?:-[a-z0-9]+)*-\[[^\]\s'"`]+\](?:/[\w.]+)?"#)
        .expect("valid regex")
});
static VISUAL_STYLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:^|[^\w-])(?:color|background[\w-]*|border[\w-]*|outline[\w-]*|box-shadow|boxshadow|fill|stroke)\s*['"]?\s*:"#,
    )
    .expect("valid regex")
});

impl Checker<'_> {
    fn on(&self, rule: Rule) -> bool {
        self.rules.contains(&rule)
    }

    /// Violations in one file's text; `ext` picks how it is read (`vue`, or a script).
    #[must_use]
    pub fn check(&self, text: &str, ext: &str) -> Vec<Found> {
        let lines = Lines::new(text);
        let mut out = Vec::new();
        if ext == "vue" {
            for b in sfc::blocks(text) {
                match b.kind {
                    BlockKind::Template => {
                        let clean = sfc::strip_html_comments(b.content);
                        self.markup(&clean, b.start, &lines, &mut out);
                    }
                    BlockKind::Script => {
                        let clean = sfc::strip_js_comments(b.content, true);
                        if matches!(b.lang(), "tsx" | "jsx") {
                            self.markup(&clean, b.start, &lines, &mut out);
                        } else {
                            self.text(&clean, b.start, &lines, &mut out);
                        }
                    }
                    BlockKind::Style => {
                        let clean = sfc::strip_js_comments(b.content, b.lang() != "css");
                        self.text(&clean, b.start, &lines, &mut out);
                    }
                }
            }
        } else {
            let clean = sfc::strip_js_comments(text, true);
            if matches!(ext, "tsx" | "jsx") {
                self.markup(&clean, 0, &lines, &mut out);
            } else {
                self.text(&clean, 0, &lines, &mut out);
            }
        }
        out.sort_by_key(|f| f.line);
        out.dedup();
        out
    }

    /// A template (or JSX): tags for `native` and `inline-style`, then the text rules with slot
    /// shorthands left out.
    fn markup(&self, src: &str, base: usize, lines: &Lines, out: &mut Vec<Found>) {
        let mut slot_names = Vec::new();
        for tag in template::tags(src) {
            let line = lines.line(base + tag.start);
            if self.on(Rule::Native)
                && let Some((_, suggest)) = self.replace.iter().find(|(raw, _)| raw == tag.name)
            {
                let hidden = tag.name == "input"
                    && tag
                        .attrs
                        .iter()
                        .any(|a| a.name == "type" && a.value == Some("hidden"));
                if !hidden {
                    out.push(Found {
                        line,
                        rule: Rule::Native,
                        text: clip(tag.raw, TEXT_MAX),
                        suggest: Some(suggest.clone()),
                    });
                }
            }
            for a in &tag.attrs {
                if a.name.starts_with('#') {
                    slot_names.push(a.name.as_ptr() as usize - src.as_ptr() as usize);
                }
                let is_style = matches!(a.name, "style" | ":style" | "v-bind:style");
                if is_style
                    && self.on(Rule::InlineStyle)
                    && a.value.is_some_and(|v| VISUAL_STYLE.is_match(v))
                {
                    out.push(Found {
                        line: lines.line(base + a.value_start),
                        rule: Rule::InlineStyle,
                        text: clip(
                            &format!("{}=\"{}\"", a.name, a.value.unwrap_or("")),
                            TEXT_MAX,
                        ),
                        suggest: None,
                    });
                }
            }
        }
        self.scan(src, base, lines, &slot_names, out);
    }

    fn text(&self, src: &str, base: usize, lines: &Lines, out: &mut Vec<Found>) {
        self.scan(src, base, lines, &[], out);
    }

    /// `arbitrary` and `hex` over text; a hex color inside a reported arbitrary value is not
    /// reported again.
    fn scan(&self, src: &str, base: usize, lines: &Lines, skip: &[usize], out: &mut Vec<Found>) {
        let mut spans = Vec::new();
        if self.on(Rule::Arbitrary) {
            for m in ARBITRARY.find_iter(src) {
                let prev = src[..m.start()].chars().next_back();
                let next = src[m.end()..].chars().next();
                if prev.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
                    || next == Some(':')
                {
                    continue;
                }
                spans.push(m.range());
                out.push(Found {
                    line: lines.line(base + m.start()),
                    rule: Rule::Arbitrary,
                    text: clip(m.as_str(), TEXT_MAX),
                    suggest: None,
                });
            }
        }
        if self.on(Rule::Hex) {
            for (at, _) in hex_colors(src) {
                if skip.contains(&at) || spans.iter().any(|s| s.contains(&at)) {
                    continue;
                }
                let start = src[..at].rfind('\n').map_or(0, |n| n + 1);
                let end = src[at..].find('\n').map_or(src.len(), |n| at + n);
                out.push(Found {
                    line: lines.line(base + at),
                    rule: Rule::Hex,
                    text: clip(&src[start..end], TEXT_MAX),
                    suggest: None,
                });
            }
        }
    }
}

/// `(offset, length)` of each hexadecimal color.
#[must_use]
pub fn hex_colors(src: &str) -> Vec<(usize, usize)> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    for (i, _) in src.match_indices('#') {
        let prev = i.checked_sub(1).map(|p| bytes[p]);
        if prev.is_some_and(|p| p.is_ascii_alphanumeric() || matches!(p, b'_' | b'&' | b'/' | b'.'))
        {
            continue;
        }
        let run = bytes[i + 1..]
            .iter()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        let next = bytes.get(i + 1 + run);
        if matches!(run, 3 | 4 | 6 | 8)
            && !next.is_some_and(|n| n.is_ascii_alphanumeric() || matches!(n, b'_' | b'-'))
        {
            out.push((i, run + 1));
        }
    }
    out
}
