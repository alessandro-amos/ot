//! A query (pattern and/or rule) compiled for one language, and matching it against files.
//!
//! Every query goes through ast-grep's own rule engine (`SerializableRuleCore` → `RuleCore`), so
//! `pattern`, `selector`, `strictness`, `rule` and `constraints` mean exactly what they mean in an
//! ast-grep YAML rule. A plain pattern also yields its longest literal token, used to skip files
//! that cannot match without parsing them.

use std::collections::BTreeMap;
use std::path::Path;

use ast_grep_config::{DeserializeEnv, RuleCore, SerializableRuleCore};
use ast_grep_core::language::Language as _;
use ast_grep_core::matcher::Pattern;
use ast_grep_core::source::Doc as _;
use ast_grep_core::tree_sitter::StrDoc;
use ast_grep_core::{Node, NodeMatch};
use ast_grep_language::{LanguageExt, SupportLang};
use ot_search::TEXT_MAX;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Names follow ast-grep (`sg run` flags and YAML rule keys).
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct Query {
    /// Code with metavariables: `$X` one node, `$$$` / `$$$X` zero or more, `$_` uncaptured
    pub pattern: Option<String>,
    /// rust, python, ts, c, cpp, …; default: by extension (`.h` = cpp)
    pub lang: Option<String>,
    /// Node kind inside `pattern` that is the match
    pub selector: Option<String>,
    pub strictness: Option<Strictness>,
    /// ast-grep YAML rule as JSON (kind, inside, has, not, any, …); must also hold with `pattern`
    pub rule: Option<Map<String, Value>>,
    /// Metavariable name (no `$`) → rule its capture must match
    pub constraints: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Strictness {
    Cst,
    Smart,
    Ast,
    Relaxed,
    Signature,
    Template,
}

#[derive(Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Match {
    pub line: usize,
    /// In characters
    pub col: usize,
    /// Absent = same line
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    /// Exclusive
    pub end_col: usize,
    /// ≤200 chars, whitespace collapsed
    pub text: String,
    /// Captures by name without `$`
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub vars: BTreeMap<String, String>,
}

/// A [`Query`] ready to run on files of one language.
pub struct Compiled {
    lang: SupportLang,
    rule: RuleCore,
    /// A literal every match contains (files without it are skipped unparsed).
    fixed: Option<String>,
    /// Set when the pattern parses with an error node (it then often matches nothing).
    pub warning: Option<String>,
}

impl Query {
    /// The language named by `lang`, if any.
    ///
    /// # Errors
    /// An unknown language name.
    pub fn language(&self) -> Result<Option<SupportLang>, String> {
        self.lang
            .as_deref()
            .map(|name| {
                name.parse::<SupportLang>()
                    .map_err(|_| format!("unknown lang: {name}"))
            })
            .transpose()
    }

    /// # Errors
    /// Neither `pattern` nor `rule`; `pattern` both as argument and in `rule`; `selector` or
    /// `strictness` without `pattern`; a rule or pattern ast-grep rejects for `lang`.
    pub fn compile(&self, lang: SupportLang) -> Result<Compiled, String> {
        let mut rule = self.rule.clone().unwrap_or_default();
        match &self.pattern {
            Some(_) if rule.contains_key("pattern") => {
                return Err("`pattern` given both as argument and inside `rule`".into());
            }
            Some(pattern) => {
                rule.insert("pattern".into(), self.pattern_value(pattern));
            }
            None if self.selector.is_some() || self.strictness.is_some() => {
                return Err("`selector` and `strictness` need `pattern`".into());
            }
            None if rule.is_empty() => return Err("give `pattern` or `rule`".into()),
            None => {}
        }
        let mut core = Map::new();
        core.insert("rule".into(), Value::Object(rule));
        if let Some(c) = &self.constraints {
            core.insert("constraints".into(), Value::Object(c.clone()));
        }
        let core: SerializableRuleCore =
            serde_json::from_value(Value::Object(core)).map_err(|e| format!("rule: {e}"))?;
        let matcher = core
            .get_matcher(DeserializeEnv::new(lang))
            // ast-grep shows the pattern with `$` swapped for the language's expando char.
            .map_err(|e| chain(&e).replace(lang.expando_char(), "$"))?;
        let probe = self.probe(lang);
        let warning = probe.as_ref().filter(|p| p.has_error()).map(|_| {
            format!(
                "pattern does not parse cleanly as {lang} and may match nothing; \
                 try `selector` (the node kind to match) or `rule`"
            )
        });
        let fixed = probe
            .filter(|_| self.strictness != Some(Strictness::Signature))
            .map(|p| p.fixed_string().into_owned())
            .filter(|f| !f.is_empty());
        Ok(Compiled {
            lang,
            rule: matcher,
            fixed,
            warning,
        })
    }

    fn pattern_value(&self, pattern: &str) -> Value {
        if self.selector.is_none() && self.strictness.is_none() {
            return Value::String(pattern.to_owned());
        }
        let mut object = Map::new();
        object.insert("context".into(), Value::String(pattern.to_owned()));
        if let Some(s) = &self.selector {
            object.insert("selector".into(), Value::String(s.clone()));
        }
        if let Some(s) = self.strictness {
            object.insert(
                "strictness".into(),
                serde_json::to_value(s).unwrap_or_default(),
            );
        }
        Value::Object(object)
    }

    /// The bare pattern, for its literal tokens and parse errors (the rule engine hides both).
    /// Its longest literal prefilters files, except under `signature`, which ignores text.
    fn probe(&self, lang: SupportLang) -> Option<Pattern> {
        let pattern = self.pattern.as_deref()?;
        match &self.selector {
            Some(selector) => Pattern::contextual(pattern, selector, lang),
            None => Pattern::try_new(pattern, lang),
        }
        .ok()
    }
}

/// An error with its sources (ast-grep nests the useful part).
fn chain(error: &dyn std::error::Error) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(e) = source {
        parts.push(e.to_string());
        source = e.source();
    }
    parts
        .iter()
        .map(|p| p.trim_end_matches('.'))
        .collect::<Vec<_>>()
        .join(": ")
}

impl Compiled {
    #[must_use]
    pub fn lang(&self) -> SupportLang {
        self.lang
    }

    /// Number of matches in `path`.
    ///
    /// # Errors
    /// The file cannot be read or is not UTF-8.
    pub fn count(&self, path: &Path) -> Result<usize, String> {
        let Some(source) = self.read(path)? else {
            return Ok(0);
        };
        let doc = self.lang.ast_grep(source);
        Ok(doc.root().find_all(&self.rule).count())
    }

    /// Matches `skip..skip + take` of `path`, in source order (outer before inner). Matches outside
    /// that range are walked but never built.
    ///
    /// # Errors
    /// The file cannot be read or is not UTF-8.
    pub fn matches(&self, path: &Path, skip: usize, take: usize) -> Result<Vec<Match>, String> {
        let Some(source) = self.read(path)? else {
            return Ok(Vec::new());
        };
        let doc = self.lang.ast_grep(source);
        let root = doc.root();
        Ok(root
            .find_all(&self.rule)
            .skip(skip)
            .take(take)
            .map(|m| to_match(&m))
            .collect())
    }

    /// The file's text, or `None` when it lacks the pattern's literal.
    fn read(&self, path: &Path) -> Result<Option<String>, String> {
        let source = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        Ok(match &self.fixed {
            Some(fixed) if !source.contains(fixed.as_str()) => None,
            _ => Some(source),
        })
    }
}

type Doc = StrDoc<SupportLang>;

fn to_match(m: &NodeMatch<'_, Doc>) -> Match {
    let node: &Node<'_, Doc> = m;
    let (start, end) = (node.start_pos(), node.end_pos());
    let env = m.get_env();
    let mut vars = BTreeMap::new();
    for var in env.get_matched_variables() {
        use ast_grep_core::meta_var::MetaVariable as V;
        match var {
            V::Capture(name, _) => {
                if let Some(n) = env.get_match(&name) {
                    vars.insert(name, snippet(&n.text()));
                }
            }
            V::MultiCapture(name) => {
                let nodes = env.get_multiple_matches(&name);
                let text = match (nodes.first(), nodes.last()) {
                    (Some(first), Some(last)) => {
                        let source = node.get_doc().get_source().as_str();
                        source
                            .get(first.range().start..last.range().end)
                            .map(snippet)
                            .unwrap_or_default()
                    }
                    _ => String::new(),
                };
                vars.insert(name, text);
            }
            V::Dropped(_) | V::Multiple => {}
        }
    }
    Match {
        line: start.line() + 1,
        col: start.column(node) + 1,
        end_line: (end.line() > start.line()).then_some(end.line() + 1),
        end_col: end.column(node) + 1,
        text: snippet(&node.text()),
        vars,
    }
}

/// Collapses whitespace runs to one space and cuts at [`TEXT_MAX`] chars, marking the cut with `…`.
#[must_use]
pub fn snippet(text: &str) -> String {
    let mut out = String::new();
    let words = text.split_whitespace().enumerate();
    let chars = words.flat_map(|(i, w)| (i > 0).then_some(' ').into_iter().chain(w.chars()));
    for (n, c) in chars.enumerate() {
        if n == TEXT_MAX {
            out.truncate(out.trim_end().len());
            out.push('…');
            return out;
        }
        out.push(c);
    }
    out
}
