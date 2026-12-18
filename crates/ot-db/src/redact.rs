//! Secrets out of messages and the audit log: URL passwords and every credential value known.

use std::sync::RwLock;

/// Secrets shorter than this are not searched for (they would hide ordinary words).
const MIN_SECRET: usize = 4;

/// `scheme://user:password@host` with the password replaced by `***`.
#[must_use]
pub fn url_passwords(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        // the authority ends at the first character a URL host part cannot hold unencoded
        let end = tail
            .find(|c: char| matches!(c, '/' | '?' | '#' | '\'' | '"' | '`') || c.is_whitespace())
            .unwrap_or(tail.len());
        let authority = &tail[..end];
        match (authority.rfind('@'), authority.find(':')) {
            (Some(at), Some(colon)) if colon < at => {
                out.push_str(&authority[..=colon]);
                out.push_str("***");
                out.push_str(&authority[at..]);
            }
            _ => out.push_str(authority),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Credential values read so far, replaced by `***` wherever they appear.
#[derive(Debug, Default)]
pub struct Redactor {
    secrets: RwLock<Vec<String>>,
}

impl Redactor {
    pub fn remember(&self, values: impl IntoIterator<Item = String>) {
        if let Ok(mut known) = self.secrets.write() {
            for v in values {
                if v.chars().count() >= MIN_SECRET && !known.contains(&v) {
                    known.push(v);
                }
            }
            // longest first, so a secret containing another is replaced whole
            known.sort_by_key(|s| std::cmp::Reverse(s.len()));
        }
    }

    #[must_use]
    pub fn clean(&self, s: &str) -> String {
        let mut out = url_passwords(s);
        if let Ok(known) = self.secrets.read() {
            for secret in known.iter() {
                if out.contains(secret.as_str()) {
                    out = out.replace(secret.as_str(), "***");
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_passwords_are_hidden() {
        assert_eq!(
            url_passwords("select 'postgres://user:FAKEPASS@host/db'"),
            "select 'postgres://user:***@host/db'"
        );
        assert_eq!(
            url_passwords("a mysql://u:p:w@h x http://h:80/p s3://bucket/k"),
            "a mysql://u:***@h x http://h:80/p s3://bucket/k"
        );
    }

    #[test]
    fn known_secrets_are_hidden() {
        let r = Redactor::default();
        r.remember(["s3cretvalue".to_owned(), "ab".to_owned()]);
        assert_eq!(
            r.clean("auth failed: s3cretvalue (ab)"),
            "auth failed: *** (ab)"
        );
    }
}
