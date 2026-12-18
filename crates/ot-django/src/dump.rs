//! The document `django_dump.py` prints, typed. Field names are the script's.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Printed right before the JSON document, so noise on stdout (prints at import time) is skipped.
pub const MARK: &str = "<<<CODEMODE-TOOLS-DJANGO>>>";

/// A section's value, or why it is missing: the script could not build it (`{"error", "trace"}`)
/// or its shape was not the expected one (so one odd section never sinks the others).
#[derive(Debug, Clone)]
pub enum Section<T> {
    Ok(T),
    Failed(String),
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Section<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if let Some(obj) = value.as_object()
            && obj.len() == 2
            && obj.contains_key("trace")
            && let Some(error) = obj.get("error").and_then(Value::as_str)
        {
            return Ok(Self::Failed(error.to_owned()));
        }
        Ok(serde_json::from_value(value)
            .map_or_else(|e| Self::Failed(format!("unexpected shape: {e}")), Self::Ok))
    }
}

impl<T> Section<T> {
    /// The value, or the section's error prefixed by its name.
    ///
    /// # Errors
    /// The section failed inside the project.
    pub fn get(&self, name: &str) -> Result<&T, String> {
        match self {
            Self::Ok(v) => Ok(v),
            Self::Failed(e) => Err(format!("{name}: {e}")),
        }
    }
}

/// The whole document after a successful `django.setup()`.
#[derive(Debug, Clone, Deserialize)]
pub struct Doc {
    pub django: String,
    pub python: String,
    pub settings_module: Option<String>,
    pub installed_apps: Vec<String>,
    pub models: Section<BTreeMap<String, Model>>,
    pub urls: Section<Vec<RawUrl>>,
    pub migrations: Section<Migrations>,
    pub settings: Section<BTreeMap<String, Value>>,
    pub commands: Section<BTreeMap<String, String>>,
    pub seconds: Option<f64>,
}

/// Parses the script's stdout.
///
/// # Errors
/// No marker (the script did not get to print), invalid JSON, or `django.setup()` failed.
pub fn parse(stdout: &str) -> Result<Doc, String> {
    let (_, json) = stdout
        .rsplit_once(MARK)
        .ok_or("introspection printed no result")?;
    let value: Value =
        serde_json::from_str(json.trim()).map_err(|e| format!("introspection output: {e}"))?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        let trace = value.get("trace").and_then(Value::as_str).unwrap_or("");
        return Err(format!("django.setup failed: {error}\n{trace}"));
    }
    serde_json::from_value(value).map_err(|e| format!("introspection output: {e}"))
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's skip_serializing_if passes a reference
fn is_false(b: &bool) -> bool {
    !*b
}

/// A model field (`detail: "brief"` keeps `name`, `type` and `to`).
#[allow(clippy::struct_excessive_bools)] // the script's flags, each absent when false
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
pub struct Field {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// Related model label
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    // Database column when it differs from the name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pk: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub null: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub unique: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub index: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u64>,
    /// Values only, first 20
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<Value>>,
    /// repr, or the dotted name of a callable
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// fk, o2o or m2m
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_delete: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub related_name: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub generic: bool,
}

impl Field {
    #[must_use]
    pub fn brief(&self) -> Self {
        Self {
            name: self.name.clone(),
            kind: self.kind.clone(),
            to: self.to.clone(),
            column: None,
            pk: false,
            null: false,
            unique: false,
            index: false,
            max_length: None,
            choices: None,
            default: None,
            rel: None,
            on_delete: None,
            related_name: None,
            generic: false,
        }
    }
}

/// A relation pointing at this model from another one.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
pub struct Reverse {
    // Accessor on this model
    pub name: String,
    /// `app.Model.field`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// fk, o2o or m2m
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
pub struct Constraint {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
pub struct Index {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub fields: Vec<String>,
}

/// A model from the app registry.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
pub struct Model {
    /// `app_label.Model`
    #[serde(default)]
    pub label: String,
    pub table: String,
    /// `file:line`
    #[serde(rename = "where", skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    // Dotted class path
    #[serde(rename = "class", skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    pub fields: Vec<Field>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reverse: Option<Vec<Reverse>>,
    // Project base classes (dotted)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bases: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_of: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ordering: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_together: Option<Vec<Vec<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub constraints: Option<Vec<Constraint>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indexes: Option<Vec<Index>>,
    /// `name:dotted.Manager`, when not just the default `objects`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managers: Option<Vec<String>>,
}

impl Model {
    /// `table`, `where` and fields with `name`, `type` and `to`.
    #[must_use]
    pub fn brief(&self) -> Self {
        Self {
            label: self.label.clone(),
            table: self.table.clone(),
            location: self.location.clone(),
            class: None,
            fields: self.fields.iter().map(Field::brief).collect(),
            reverse: None,
            bases: None,
            managed: None,
            proxy_of: None,
            ordering: None,
            unique_together: None,
            constraints: None,
            indexes: None,
            managers: None,
        }
    }
}

/// One URL pattern, or a urlconf that failed to load (`error`).
#[derive(Debug, Clone, Deserialize)]
pub struct RawUrl {
    pub pattern: Option<String>,
    pub name: Option<String>,
    pub view: Option<String>,
    #[serde(rename = "where")]
    pub location: Option<String>,
    pub urlconf: Option<String>,
    pub actions: Option<BTreeMap<String, String>>,
    pub error: Option<String>,
}

/// Migration state of one project.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
pub struct Migrations {
    #[serde(default)]
    pub project: String,
    // Absent when the database could not be reached (see db_error)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unapplied: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_not_on_disk: Option<Vec<String>>,
    // App → conflicting leaf migrations
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflicts: Option<BTreeMap<String, Vec<String>>>,
    // App → leaf migrations
    #[serde(default)]
    pub leaf: BTreeMap<String, Vec<String>>,
    /// App → operations `makemigrations` would write
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_changes_without_migration: Option<BTreeMap<String, Vec<String>>>,
    /// Installed packages whose models differ from their migrations (usually runtime patches)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub third_party_apps_with_model_changes: Option<BTreeMap<String, u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autodetector_error: Option<String>,
}
