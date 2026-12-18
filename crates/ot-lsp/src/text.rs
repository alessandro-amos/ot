//! Conversions between agent-facing values (paths, 1-based character columns, one-line snippets)
//! and LSP ones (`file://` URIs, 0-based UTF-16 positions, markdown hovers).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use lsp_types::SymbolKind;
use ot_core::Root;

/// Chars kept in a location's `text` snippet.
pub const SNIPPET: usize = 100;
/// Chars kept in a symbol's `detail`.
pub const DETAIL: usize = 120;
/// Chars kept in a hover.
pub const HOVER: usize = 1500;

/// `file://` URI of an absolute path (percent-encoded, `/` kept; on Windows `C:\a` →
/// `file:///C:/a`).
#[must_use]
pub fn path_to_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    let text = ot_core::sys::slash(path);
    let keep: &[u8] = if cfg!(windows) {
        if !text.starts_with('/') {
            uri.push('/');
        }
        b"/-._~:"
    } else {
        b"/-._~"
    };
    for &b in text.as_bytes() {
        if b.is_ascii_alphanumeric() || keep.contains(&b) {
            uri.push(char::from(b));
        } else {
            let _ = write!(uri, "%{b:02X}");
        }
    }
    uri
}

/// Path of a `file://` URI; `None` for other schemes.
#[must_use]
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |j: usize| bytes.get(j).and_then(|&b| char::from(b).to_digit(16));
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (hex(i + 1), hex(i + 2))
        {
            out.push(u8::try_from(hi * 16 + lo).unwrap_or(b'?'));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let path = String::from_utf8_lossy(&out).into_owned();
    Some(PathBuf::from(windows_path(path)))
}

/// A path a language server reported. On Windows it is canonicalized when it exists: servers
/// may spell it in another case (`c:\users\…`), and the real spelling is what the root and the
/// deny list are compared with, so it neither shows as absolute nor slips past the deny list.
#[must_use]
pub fn server_path(uri: &str) -> Option<PathBuf> {
    let path = uri_to_path(uri)?;
    if cfg!(windows) {
        return Some(ot_core::sys::canonicalize(&path).unwrap_or(path));
    }
    Some(path)
}

/// `/c:/a/b` → `C:\a\b` on Windows (the drive upper-cased, as canonical paths have it).
fn windows_path(path: String) -> String {
    if !cfg!(windows) {
        return path;
    }
    let b = path.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        let drive = char::from(b[1].to_ascii_uppercase());
        format!("{drive}{}", &path[2..]).replace('/', "\\")
    } else {
        path.replace('/', "\\")
    }
}

/// UTF-16 offset of 1-based character column `col` in `line` (past the end clamps to the end).
#[must_use]
pub fn col_to_utf16(line: &str, col: u32) -> u32 {
    let n = line
        .chars()
        .take(col.saturating_sub(1) as usize)
        .map(char::len_utf16)
        .sum::<usize>();
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// 1-based character column of UTF-16 offset `units` in `line`.
#[must_use]
pub fn utf16_to_col(line: &str, units: u32) -> u32 {
    let mut seen = 0;
    let mut col = 1;
    for c in line.chars() {
        if seen >= units as usize {
            break;
        }
        seen += c.len_utf16();
        col += 1;
    }
    col
}

/// Trimmed, whitespace runs folded, cut at `max` chars with `…`.
#[must_use]
pub fn clip(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, word) in text.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(word);
        if out.len() > max * 4 {
            break;
        }
    }
    match out.char_indices().nth(max) {
        Some((cut, _)) => {
            let cut = out[..cut].char_indices().last().map_or(0, |(i, _)| i);
            format!("{}…", &out[..cut])
        }
        None => out,
    }
}

/// Hover markdown as plain lines: no code fences, rules or blank lines; cut at [`HOVER`] chars.
#[must_use]
pub fn hover_text(markdown: &str) -> String {
    let text = markdown
        .lines()
        .map(str::trim_end)
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with("```") && t != "---"
        })
        .collect::<Vec<_>>()
        .join("\n");
    match text.char_indices().nth(HOVER) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text,
    }
}

/// Short kind name. Rust gets its own words (`fn`, `trait`, `impl`, …); other languages keep the
/// LSP names.
#[must_use]
pub fn kind_name(kind: SymbolKind, rust: bool) -> &'static str {
    let lsp = match kind {
        SymbolKind::FILE => "file",
        SymbolKind::MODULE => "module",
        SymbolKind::NAMESPACE => "namespace",
        SymbolKind::PACKAGE => "package",
        SymbolKind::CLASS => "class",
        SymbolKind::METHOD => "method",
        SymbolKind::PROPERTY => "property",
        SymbolKind::FIELD => "field",
        SymbolKind::CONSTRUCTOR => "constructor",
        SymbolKind::ENUM => "enum",
        SymbolKind::INTERFACE => "interface",
        SymbolKind::FUNCTION => "function",
        SymbolKind::VARIABLE => "variable",
        SymbolKind::CONSTANT => "constant",
        SymbolKind::STRING => "string",
        SymbolKind::NUMBER => "number",
        SymbolKind::BOOLEAN => "boolean",
        SymbolKind::ARRAY => "array",
        SymbolKind::OBJECT => "object",
        SymbolKind::KEY => "key",
        SymbolKind::NULL => "null",
        SymbolKind::ENUM_MEMBER => "enum_member",
        SymbolKind::STRUCT => "struct",
        SymbolKind::EVENT => "event",
        SymbolKind::OPERATOR => "operator",
        SymbolKind::TYPE_PARAMETER => "type_parameter",
        _ => "unknown",
    };
    if !rust {
        return lsp;
    }
    match lsp {
        "function" | "method" => "fn",
        "constant" => "const",
        "enum_member" => "variant",
        "module" => "mod",
        "type_parameter" | "class" => "type",
        "variable" => "let",
        "interface" => "trait",
        "object" => "impl",
        other => other,
    }
}

/// Short owner name of a container: `impl<R: Read> Foo for Package<R>` → `Package`,
/// `a::b::tests` → `tests`.
#[must_use]
pub fn owner(container: &str) -> &str {
    let last = container.rsplit("::").next().unwrap_or(container).trim();
    let ty = if last.starts_with("impl") {
        let ty = last.rsplit(" for ").next().unwrap_or(last);
        ty.split_whitespace().last().unwrap_or(ty)
    } else {
        last
    };
    ty.split('<').next().unwrap_or(ty)
}

/// Lines of files named in one result, each file checked and read once. Files the read policy
/// withholds ([`Root::may_show`]) are never read.
pub struct Lines<'r> {
    root: &'r Root,
    files: HashMap<PathBuf, File>,
}

enum File {
    Withheld,
    Unreadable,
    Read(Vec<String>),
}

impl<'r> Lines<'r> {
    #[must_use]
    pub fn new(root: &'r Root) -> Self {
        Self {
            root,
            files: HashMap::new(),
        }
    }

    fn file(&mut self, path: &Path) -> &File {
        let root = self.root;
        self.files.entry(path.to_owned()).or_insert_with(|| {
            if !root.may_show(path) {
                return File::Withheld;
            }
            std::fs::read_to_string(path).map_or(File::Unreadable, |t| {
                File::Read(t.lines().map(str::to_owned).collect())
            })
        })
    }

    /// Whether results in `path` may be shown.
    pub fn shown(&mut self, path: &Path) -> bool {
        !matches!(self.file(path), File::Withheld)
    }

    /// Line `line` (0-based) of `path`; `None` when withheld, unreadable or out of range.
    pub fn get(&mut self, path: &Path, line: u32) -> Option<&str> {
        match self.file(path) {
            File::Read(lines) => lines.get(line as usize).map(String::as_str),
            File::Withheld | File::Unreadable => None,
        }
    }
}
