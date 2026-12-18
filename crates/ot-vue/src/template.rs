//! Opening tags of a Vue template: name, attributes and where they are.
//!
//! A small scanner rather than an HTML parser: Vue templates are not HTML (`@click`, `#slot`,
//! `v-for`, `PascalCase` tags, `<` inside quoted expressions) and only opening tags matter here.

use crate::sfc::tag_end;

/// One opening tag.
#[derive(Debug, Clone)]
pub struct Tag<'a> {
    pub name: &'a str,
    /// Byte offset of `<` in the scanned text.
    pub start: usize,
    /// The whole opening tag, `<` to `>`.
    pub raw: &'a str,
    pub attrs: Vec<Attr<'a>>,
}

/// One attribute as written: `name` keeps its prefix (`:size`, `@click`, `v-model`, `#default`).
#[derive(Debug, Clone)]
pub struct Attr<'a> {
    pub name: &'a str,
    pub value: Option<&'a str>,
    /// Byte offset of the value (inside the quotes) in the scanned text.
    pub value_start: usize,
}

impl Attr<'_> {
    /// The prop or directive argument the attribute sets, props in camelCase: `:icon-left` /
    /// `v-bind:iconLeft` / `icon-left` → `iconLeft`, `@click.stop` / `v-on:click` → `@click`,
    /// `v-model:open` → `v-model:open`, `aria-label` stays.
    #[must_use]
    pub fn key(&self) -> String {
        let n = self.name;
        if let Some(rest) = n.strip_prefix("v-on:") {
            return format!("@{}", rest.split('.').next().unwrap_or(rest));
        }
        let prop = n
            .strip_prefix(':')
            .or_else(|| n.strip_prefix("v-bind:"))
            .unwrap_or(n);
        let prop = prop.split('.').next().unwrap_or(prop);
        if prop.starts_with(['@', '#'])
            || prop.starts_with("v-")
            || prop.starts_with("data-")
            || prop.starts_with("aria-")
        {
            return prop.to_owned();
        }
        camel(prop)
    }
}

/// `icon-left` → `iconLeft`.
#[must_use]
pub fn camel(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = false;
    for c in name.chars() {
        if c == '-' {
            upper = true;
        } else if upper {
            out.push(c.to_ascii_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// Every opening tag in `src` (comments must already be blanked).
#[must_use]
pub fn tags(src: &str) -> Vec<Tag<'_>> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(rel) = src[i..].find('<') {
        let start = i + rel;
        i = start + 1;
        if !bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
            continue;
        }
        let name_end = src[i..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')))
            .map_or(src.len(), |e| i + e);
        // `a < b` inside an expression: a tag name is followed by space, `>` or `/`.
        if !bytes
            .get(name_end)
            .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
        {
            continue;
        }
        let Some(end) = tag_end(src, start) else {
            break;
        };
        let name = &src[i..name_end];
        out.push(Tag {
            name,
            start,
            raw: &src[start..=end],
            attrs: attrs(src, name_end, end),
        });
        i = end + 1;
    }
    out
}

fn attrs(src: &str, from: usize, to: usize) -> Vec<Attr<'_>> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = from;
    while i < to {
        while i < to && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= to {
            break;
        }
        let name_start = i;
        while i < to && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'=' | b'/' | b'>') {
            i += 1;
        }
        // A `/` inside a name (`@click.stop`) is not possible; a lone `/` was skipped above.
        let name = &src[name_start..i];
        let mut j = i;
        while j < to && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < to && bytes[j] == b'=' {
            j += 1;
            while j < to && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let (value, value_start, next) = if let Some(&q @ (b'"' | b'\'')) = bytes.get(j) {
                let close = src[j + 1..to].find(q as char).map_or(to, |e| j + 1 + e);
                (&src[j + 1..close], j + 1, (close + 1).min(to))
            } else {
                let end = src[j..to]
                    .find(|c: char| c.is_whitespace())
                    .map_or(to, |e| j + e);
                (&src[j..end], j, end)
            };
            if !name.is_empty() {
                out.push(Attr {
                    name,
                    value: Some(value),
                    value_start,
                });
            }
            i = next;
        } else {
            if !name.is_empty() {
                out.push(Attr {
                    name,
                    value: None,
                    value_start: i,
                });
            }
            if i == name_start {
                i += 1;
            }
        }
    }
    out
}

/// `kebab-case` or `PascalCase` tag name → `PascalCase`.
#[must_use]
pub fn pascal(name: &str) -> String {
    if !name.contains('-') {
        let mut c = name.chars();
        return c
            .next()
            .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
            .unwrap_or_default();
    }
    name.split('-')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let mut c = p.chars();
            c.next()
                .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                .unwrap_or_default()
        })
        .collect()
}
