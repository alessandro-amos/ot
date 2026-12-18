//! Names whose values are secrets (environment variables, settings), shared by every extension
//! that masks values: one default list, plus project patterns from a `secret_patterns` option.

use regex::{Regex, RegexBuilder};

/// Words that mark a secret anywhere in a name, case-insensitively (English and Portuguese).
pub const SECRET_WORDS: &[&str] = &[
    "PASS",
    "PWD",
    "SECRET",
    "TOKEN",
    "KEY",
    "CREDENTIAL",
    "PRIVATE",
    "SALT",
    "SIGNING",
    "DSN",
    "SENHA",
    "SEGREDO",
    "CHAVE",
    "CREDENCIA",
    "PRIVAD",
];

/// Matches secret names. A pattern with `*` or `?` is a glob on the whole name; anything else is a
/// regex found anywhere in it (a plain word is a substring). Matching ignores case.
#[derive(Debug, Clone)]
pub struct SecretNames {
    sources: Vec<String>,
    matchers: Vec<Regex>,
}

impl SecretNames {
    /// [`SECRET_WORDS`], then `extra`.
    ///
    /// # Errors
    /// An invalid pattern in `extra`.
    pub fn new<S: AsRef<str>>(extra: &[S]) -> Result<Self, String> {
        let mut sources: Vec<String> = SECRET_WORDS.iter().map(|w| (*w).to_owned()).collect();
        for p in extra {
            sources.push(source(p.as_ref()));
        }
        let matchers = sources
            .iter()
            .map(|s| {
                RegexBuilder::new(s)
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| format!("secret pattern `{s}`: {e}"))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { sources, matchers })
    }

    /// Reads a `secret_patterns = ["…"]` option value.
    ///
    /// # Errors
    /// Not a list of strings, or an invalid pattern.
    pub fn from_option(value: Option<&toml::Value>) -> Result<Self, String> {
        let extra: Vec<&str> = match value {
            None => Vec::new(),
            Some(toml::Value::Array(items)) => items
                .iter()
                .map(|v| v.as_str().ok_or("`secret_patterns` items must be strings"))
                .collect::<Result<_, _>>()?,
            Some(_) => return Err("`secret_patterns` must be a list of strings".into()),
        };
        Self::new(&extra)
    }

    #[must_use]
    pub fn is_secret(&self, name: &str) -> bool {
        self.matchers.iter().any(|r| r.is_match(name))
    }

    /// The regexes, for a matcher in another language (globs already translated; only `^`, `$`,
    /// `.*`, `.` and escapes are added, which Python's `re` reads the same way).
    #[must_use]
    pub fn sources(&self) -> &[String] {
        &self.sources
    }
}

/// A glob as an anchored regex; any other pattern unchanged.
fn source(pattern: &str) -> String {
    if !pattern.contains(['*', '?']) {
        return pattern.to_owned();
    }
    let mut rx = String::from("^");
    for c in pattern.chars() {
        match c {
            '*' => rx.push_str(".*"),
            '?' => rx.push('.'),
            c => rx.push_str(&regex::escape(&c.to_string())),
        }
    }
    rx.push('$');
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_cover_english_and_portuguese() {
        let s = SecretNames::new::<&str>(&[]).unwrap();
        for name in [
            "DB_PASSWORD",
            "pwd",
            "SENHA_BANCO",
            "CONVERSAS_HELPDESK_SEGREDO",
            "chave_api",
            "CREDENCIAIS",
            "chave_privada",
            "SENTRY_DSN",
        ] {
            assert!(s.is_secret(name), "{name}");
        }
        for name in ["TIME_ZONE", "AUTH_USER_MODEL", "DEBUG"] {
            assert!(!s.is_secret(name), "{name}");
        }
    }

    #[test]
    fn extra_globs_and_regexes() {
        let s = SecretNames::new(&["*_WEBHOOK", "^STRIPE_", "hash?d"]).unwrap();
        assert!(s.is_secret("slack_webhook"));
        assert!(!s.is_secret("SLACK_WEBHOOK_NAME"));
        assert!(s.is_secret("stripe_live"));
        assert!(s.is_secret("HASHED"));
        assert_eq!(
            &s.sources()[SECRET_WORDS.len()..],
            ["^.*_WEBHOOK$", "^STRIPE_", "^hash.d$"]
        );
        assert!(SecretNames::new(&["("]).is_err());
        let opt: toml::Value = toml::Value::Array(vec!["X".into()]);
        assert!(
            SecretNames::from_option(Some(&opt))
                .unwrap()
                .is_secret("x_y")
        );
        assert!(SecretNames::from_option(Some(&toml::Value::from("x"))).is_err());
    }
}
