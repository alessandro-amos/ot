//! Environment masking: values of secret-looking variables become `***`, and passwords embedded
//! in URLs (`scheme://user:pw@host`) are replaced in every other value.

use std::collections::BTreeMap;

use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const SECRET_KEY: &str =
    "PASS|SECRET|TOKEN|KEY|CREDENTIAL|PRIVATE|SALT|SIGNING|AUTH|COOKIE|SESSION";
/// URL userinfo: `scheme://` then `user:password@` (user may be empty: `redis://:pw@host`) or
/// a lone `token@`. The password runs to the last `@` before whitespace or a quote, so a password
/// holding `/` or `#` is still covered (over-masking `host:port/path?a@b` is the accepted cost).
const URL_USERINFO: &str = r#"([a-z][a-z0-9+.-]*://)(?:([^:/?#@\s"']*):[^\s"']*|[^:/?#@\s"']+)@"#;
pub const MASK: &str = "***";

/// How environment variables are shown: `masked` replaces secret-looking values with `***`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum EnvMode {
    #[default]
    Masked,
    Keys,
    None,
}

/// Environment as chosen by [`EnvMode`]: values by name, or names only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum Env {
    Values(BTreeMap<String, String>),
    Keys(Vec<String>),
}

#[derive(Debug, Clone)]
pub struct Masker {
    keys: Vec<Regex>,
    userinfo: Regex,
}

impl Masker {
    /// `extra`: more variable-name regexes to mask (case-insensitive).
    ///
    /// # Errors
    /// An invalid regex in `extra`.
    pub fn new<S: AsRef<str>>(extra: &[S]) -> Result<Self, String> {
        let keys = std::iter::once(SECRET_KEY)
            .chain(extra.iter().map(AsRef::as_ref))
            .map(|p| {
                RegexBuilder::new(p)
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| format!("secret pattern `{p}`: {e}"))
            })
            .collect::<Result<_, _>>()?;
        let userinfo = RegexBuilder::new(URL_USERINFO)
            .case_insensitive(true)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { keys, userinfo })
    }

    #[must_use]
    pub fn is_secret(&self, key: &str) -> bool {
        self.keys.iter().any(|r| r.is_match(key))
    }

    #[must_use]
    pub fn value(&self, key: &str, value: &str) -> String {
        if !value.is_empty() && self.is_secret(key) {
            return MASK.to_owned();
        }
        self.urls(value)
    }

    /// Replaces URL credentials in free text: `user:pw@` → `user:***@`, `token@` → `***@`.
    #[must_use]
    pub fn urls(&self, text: &str) -> String {
        self.userinfo
            .replace_all(text, |c: &regex::Captures<'_>| match c.get(2) {
                Some(user) => format!("{}{}:{MASK}@", &c[1], user.as_str()),
                None => format!("{}{MASK}@", &c[1]),
            })
            .into_owned()
    }

    /// Applies `mode` to `NAME=value` pairs; `None` when nothing is left to show.
    pub fn env<'a>(
        &self,
        pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
        mode: EnvMode,
    ) -> Option<Env> {
        let env = match mode {
            EnvMode::None => return None,
            EnvMode::Keys => {
                let mut keys: Vec<String> = pairs.into_iter().map(|(k, _)| k.to_owned()).collect();
                keys.sort();
                Env::Keys(keys)
            }
            EnvMode::Masked => Env::Values(
                pairs
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), self.value(k, v)))
                    .collect(),
            ),
        };
        match &env {
            Env::Keys(k) if k.is_empty() => None,
            Env::Values(v) if v.is_empty() => None,
            _ => Some(env),
        }
    }
}

/// Splits `NAME=value` (a missing `=` means an empty value).
#[must_use]
pub fn split_pair(item: &str) -> (&str, &str) {
    item.split_once('=').unwrap_or((item, ""))
}
