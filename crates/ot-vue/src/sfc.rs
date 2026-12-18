//! Single-file components cut into blocks, and comments blanked out in place.
//!
//! Blocks keep their byte offset in the file so a line found in one maps back to the file's line.
//! Blanking replaces every comment character but `\n` with a space, so offsets and lines survive.

/// A top-level `<template>`, `<script>` or `<style>` block: its opening tag's attributes and the
/// content between the tags.
#[derive(Debug, Clone)]
pub struct Block<'a> {
    pub kind: BlockKind,
    pub attrs: &'a str,
    pub content: &'a str,
    /// Byte offset of `content` in the file.
    pub start: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Template,
    Script,
    Style,
}

impl Block<'_> {
    #[must_use]
    pub fn is_setup(&self) -> bool {
        self.attrs.split_whitespace().any(|a| a == "setup")
    }

    /// `ts`, `tsx`, `js`… from `lang="…"` (default `js`).
    #[must_use]
    pub fn lang(&self) -> &str {
        attr_value(self.attrs, "lang").unwrap_or("js")
    }
}

/// Top-level blocks in file order. A `<template>` block ends at its matching `</template>` (nested
/// `<template #slot>` tags are counted); `<script>`/`<style>` end at the first closing tag. Text
/// between blocks (an HTML comment on top) is not a block.
#[must_use]
pub fn blocks(src: &str) -> Vec<Block<'_>> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(rel) = src[at..].find('<') {
        let open = at + rel;
        let rest = &src[open..];
        if rest.starts_with("<!--") {
            at = rest.find("-->").map_or(src.len(), |e| open + e + 3);
            continue;
        }
        let kind = if tag_at(rest, "template") {
            BlockKind::Template
        } else if tag_at(rest, "script") {
            BlockKind::Script
        } else if tag_at(rest, "style") {
            BlockKind::Style
        } else {
            at = open + 1;
            continue;
        };
        let Some(gt) = tag_end(src, open) else { break };
        let name_len = match kind {
            BlockKind::Template => 9,
            BlockKind::Script => 7,
            BlockKind::Style => 6,
        };
        let attrs = src[open + name_len..gt].trim_end_matches('/');
        let start = gt + 1;
        if src[..gt].ends_with('/') {
            at = start;
            continue;
        }
        let end = match kind {
            BlockKind::Template => template_end(src, start),
            BlockKind::Script => src[start..].find("</script").map(|e| start + e),
            BlockKind::Style => src[start..].find("</style").map(|e| start + e),
        }
        .unwrap_or(src.len());
        out.push(Block {
            kind,
            attrs,
            content: &src[start..end],
            start,
        });
        at = src[end..].find('>').map_or(src.len(), |e| end + e + 1);
    }
    out
}

/// Whether `rest` starts with `<name` followed by whitespace, `>` or `/`.
fn tag_at(rest: &str, name: &str) -> bool {
    rest.len() > name.len()
        && rest[1..].starts_with(name)
        && rest[1 + name.len()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '>' || c == '/')
}

/// Index of the `>` closing the tag that opens at `open`, skipping quoted attribute values.
#[must_use]
pub fn tag_end(src: &str, open: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut quote = None;
    for (i, &b) in bytes.iter().enumerate().skip(open + 1) {
        match (quote, b) {
            (Some(q), _) if b == q => quote = None,
            (None, b'"' | b'\'') => quote = Some(b),
            (None, b'>') => return Some(i),
            _ => {}
        }
    }
    None
}

fn template_end(src: &str, start: usize) -> Option<usize> {
    let mut depth = 1;
    let mut at = start;
    loop {
        let rel = src[at..].find("template")?;
        let pos = at + rel;
        at = pos + 8;
        let before = &src[..pos];
        if before.ends_with("</") {
            depth -= 1;
            if depth == 0 {
                return Some(pos - 2);
            }
        } else if before.ends_with('<')
            && tag_at(&src[pos - 1..], "template")
            && let Some(gt) = tag_end(src, pos - 1)
            && !src[..gt].ends_with('/')
        {
            depth += 1;
        }
    }
}

/// The value of `name="…"` (or `'…'`, or bare) in an attribute string.
#[must_use]
pub fn attr_value<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let mut at = 0;
    while let Some(rel) = attrs[at..].find(name) {
        let pos = at + rel;
        at = pos + name.len();
        let boundary = attrs[..pos]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace);
        let rest = attrs[at..].trim_start();
        if !boundary || !rest.starts_with('=') {
            continue;
        }
        let rest = rest[1..].trim_start();
        return Some(match rest.chars().next() {
            Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or(""),
            _ => rest
                .split(|c: char| c.is_whitespace() || c == '>')
                .next()
                .unwrap_or(""),
        });
    }
    None
}

fn blank(out: &mut [u8], range: std::ops::Range<usize>) {
    for b in &mut out[range] {
        if *b != b'\n' {
            *b = b' ';
        }
    }
}

fn into_string(bytes: Vec<u8>, original: &str) -> String {
    // Only ASCII bytes are written and whole comments are blanked (a comment never ends inside a
    // multi-byte character), so this never fails; fall back to the original just in case.
    String::from_utf8(bytes).unwrap_or_else(|_| original.to_owned())
}

/// `<!-- … -->` blanked.
#[must_use]
pub fn strip_html_comments(src: &str) -> String {
    let mut out = src.as_bytes().to_vec();
    let mut at = 0;
    while let Some(rel) = src[at..].find("<!--") {
        let start = at + rel;
        let end = src[start + 4..]
            .find("-->")
            .map_or(src.len(), |e| start + 4 + e + 3);
        blank(&mut out, start..end);
        at = end;
    }
    into_string(out, src)
}

/// `/* … */` and `// …` blanked, outside strings and template literals. `line_comments` is off for
/// CSS (where `//` is not a comment, as in `url(//cdn…)`).
#[must_use]
pub fn strip_js_comments(src: &str, line_comments: bool) -> String {
    let bytes = src.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q || (b == b'\n' && q != b'`') {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => quote = Some(b),
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = src[i + 2..].find("*/").map_or(src.len(), |e| i + 2 + e + 2);
                blank(&mut out, i..end);
                i = end;
                continue;
            }
            b'/' if line_comments && bytes.get(i + 1) == Some(&b'/') => {
                // `https://…` outside a string (a CSS url, a bare URL in prose) is not a comment.
                if i > 0 && bytes[i - 1] == b':' {
                    i += 2;
                    continue;
                }
                let end = src[i..].find('\n').map_or(src.len(), |e| i + e);
                blank(&mut out, i..end);
                i = end;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    into_string(out, src)
}

/// Start offset of every line, for repeated [`line_of`] lookups.
#[derive(Debug)]
pub struct Lines(Vec<usize>);

impl Lines {
    #[must_use]
    pub fn new(src: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(
            src.bytes()
                .enumerate()
                .filter(|&(_, b)| b == b'\n')
                .map(|(i, _)| i + 1),
        );
        Self(starts)
    }

    /// 1-based line of byte `offset`.
    #[must_use]
    pub fn line(&self, offset: usize) -> usize {
        self.0.partition_point(|&s| s <= offset)
    }
}

/// Whitespace collapsed and cut to `max` characters (with `…`).
#[must_use]
pub fn clip(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}
