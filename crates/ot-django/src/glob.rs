//! Shell-style patterns as Python's `fnmatch.fnmatchcase`: `*`, `?`, `[seq]`, `[!seq]`.

use regex::Regex;

#[must_use]
pub fn is_glob(pattern: &str) -> bool {
    pattern.contains(['*', '?', '['])
}

/// Compiles a whole-string, case-sensitive matcher.
///
/// # Errors
/// Never in practice (every character is escaped or translated); kept for the regex builder.
pub fn compile(pattern: &str) -> Result<Regex, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut rx = String::from("(?s)^");
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '*' => rx.push_str(".*"),
            '?' => rx.push('.'),
            '[' => {
                let mut j = i;
                if chars.get(j) == Some(&'!') {
                    j += 1;
                }
                if chars.get(j) == Some(&']') {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j >= chars.len() {
                    rx.push_str(r"\[");
                    continue;
                }
                let mut class: String = chars[i..j].iter().collect();
                i = j + 1;
                let negate = class.starts_with('!');
                if negate {
                    class.remove(0);
                }
                let body: String = class
                    .chars()
                    .map(|ch| match ch {
                        '\\' | '[' | ']' | '^' | '&' | '~' => format!("\\{ch}"),
                        _ => ch.to_string(),
                    })
                    .collect();
                rx.push('[');
                if negate {
                    rx.push('^');
                }
                rx.push_str(&body);
                rx.push(']');
            }
            _ => rx.push_str(&regex::escape(&c.to_string())),
        }
    }
    rx.push('$');
    Regex::new(&rx).map_err(|e| format!("pattern `{pattern}`: {e}"))
}
