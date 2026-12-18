//! Schema compaction: removes what only adds tokens to the TypeScript signature Code Mode shows.
//!
//! The walk follows schema structure (only keywords that hold subschemas are entered), so property
//! names, `$defs` names and literal values (`enum`, `const`, `default`, `required`) are never
//! mistaken for keywords.

use serde_json::{Map, Value};

/// Keywords whose value is one subschema.
const ONE: &[&str] = &[
    "items",
    "additionalProperties",
    "not",
    "if",
    "then",
    "else",
    "contains",
];
/// Keywords whose value is a list of subschemas.
const LIST: &[&str] = &["anyOf", "oneOf", "allOf", "prefixItems"];
/// Keywords whose value maps names to subschemas.
const MAP: &[&str] = &["properties", "$defs", "definitions", "patternProperties"];

/// Compacted copy of a tool's input or output schema. See [`compact_schema`].
#[must_use]
pub fn compact_object_schema(schema: &Map<String, Value>) -> Map<String, Value> {
    let mut value = Value::Object(schema.clone());
    compact_schema(&mut value);
    match value {
        Value::Object(map) => map,
        _ => unreachable!("an object schema stays an object"),
    }
}

/// Compacts one schema in place:
/// - drops `$schema`, `title`, `default: null`;
/// - drops numeric `format`s (`uint`, `int64`, `double`, …);
/// - on integers, `integer` becomes `number` and `minimum: 0` goes: together they render as one
///   `JSDoc` line per number field (a fifth of a catalog), while serde still rejects `-1` or `1.5`
///   with a clear message. Other bounds are kept, and nothing is loosened under `not`/`if`, where
///   widening a type would narrow what the schema accepts;
/// - drops the `description` of named types (`$defs`): Rust doc comments on structs are written
///   for Rust readers; what an agent needs is on the fields;
/// - drops `null` from optional properties (`offset?: number`, not `offset?: number | null`).
pub fn compact_schema(value: &mut Value) {
    compact(value, true);
}

/// `loosen`: whether widening is safe here (false under `not` and `if`).
fn compact(value: &mut Value, loosen: bool) {
    let Value::Object(map) = value else { return };
    map.remove("$schema");
    map.remove("title");
    if map.get("default").is_some_and(Value::is_null) {
        map.remove("default");
    }
    if map
        .get("format")
        .and_then(Value::as_str)
        .is_some_and(is_numeric_format)
    {
        map.remove("format");
    }
    if loosen {
        widen_integer(map);
    }

    let required: Vec<String> = map
        .get("required")
        .and_then(Value::as_array)
        .map(|r| {
            r.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if let Some(Value::Object(props)) = map.get_mut("properties") {
        for (name, prop) in props.iter_mut() {
            if !required.contains(name) {
                strip_null(prop);
            }
        }
    }

    for key in ONE {
        if let Some(sub) = map.get_mut(*key) {
            compact(sub, loosen && !matches!(*key, "not" | "if"));
        }
    }
    for key in LIST {
        if let Some(Value::Array(subs)) = map.get_mut(*key) {
            for sub in subs.iter_mut() {
                compact(sub, loosen);
            }
        }
    }
    for key in MAP {
        if let Some(Value::Object(subs)) = map.get_mut(*key) {
            for sub in subs.values_mut() {
                if matches!(*key, "$defs" | "definitions")
                    && let Value::Object(def) = sub
                {
                    def.remove("description");
                }
                compact(sub, loosen);
            }
        }
    }
}

/// An integer schema (`type: integer`, or a type list with `integer` and not `number`) becomes a
/// number without a zero lower bound; a list keeps each type once.
fn widen_integer(map: &mut Map<String, Value>) {
    let integer = match map.get("type") {
        Some(Value::String(t)) => t == "integer",
        Some(Value::Array(types)) => {
            types.iter().any(|t| t == "integer") && !types.iter().any(|t| t == "number")
        }
        _ => false,
    };
    if !integer {
        if let Some(Value::Array(types)) = map.get_mut("type")
            && types.iter().any(|t| t == "integer")
        {
            types.retain(|t| t != "integer"); // `number` already covers it
        }
        return;
    }
    if map.get("minimum").and_then(Value::as_f64) == Some(0.0) {
        map.remove("minimum");
    }
    match map.get_mut("type") {
        Some(t @ Value::String(_)) => *t = "number".into(),
        Some(Value::Array(types)) => {
            for t in types.iter_mut().filter(|t| *t == "integer") {
                *t = "number".into();
            }
        }
        _ => {}
    }
}

fn is_numeric_format(format: &str) -> bool {
    format.starts_with("uint")
        || matches!(
            format,
            "int" | "int8" | "int16" | "int32" | "int64" | "float" | "double"
        )
}

/// `type: ["string", "null"]` → `type: "string"`; `anyOf: [X, {type: null}]` → `X` when merging X
/// into the property loses nothing. A null-only type or a non-object branch is left alone.
fn strip_null(prop: &mut Value) {
    let Value::Object(map) = prop else { return };
    if let Some(Value::Array(types)) = map.get_mut("type") {
        let non_null: Vec<Value> = types.iter().filter(|t| *t != "null").cloned().collect();
        match non_null.len() {
            0 => {}
            1 => {
                map.insert(
                    "type".into(),
                    non_null.into_iter().next().unwrap_or_default(),
                );
            }
            _ => *types = non_null,
        }
    }
    let Some(Value::Array(any)) = map.get("anyOf") else {
        return;
    };
    let is_null = |s: &Value| s.get("type").is_some_and(|t| t == "null");
    if !any.iter().any(is_null) {
        return;
    }
    let rest: Vec<Value> = any.iter().filter(|s| !is_null(s)).cloned().collect();
    match rest.as_slice() {
        [] => {}
        [Value::Object(only)] if only.keys().all(|k| !map.contains_key(k)) => {
            let only = only.clone();
            map.remove("anyOf");
            map.extend(only);
        }
        _ => {
            map.insert("anyOf".into(), Value::Array(rest));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn compacted(mut v: Value) -> Value {
        compact_schema(&mut v);
        v
    }

    #[test]
    fn strips_noise_and_optional_null() {
        let s = json!({
            "$schema": "x", "title": "Args", "type": "object",
            "required": ["pattern"],
            "properties": {
                "pattern": {"type": "string"},
                "offset": {"type": ["integer", "null"], "format": "uint", "minimum": 0, "default": null},
                "next": {"anyOf": [{"$ref": "#/$defs/N"}, {"type": "null"}], "description": "d"},
                "ratio": {"type": "number", "format": "double"}
            }
        });
        assert_eq!(
            compacted(s),
            json!({
                "type": "object", "required": ["pattern"],
                "properties": {
                    "pattern": {"type": "string"},
                    "offset": {"type": "number"},
                    "next": {"$ref": "#/$defs/N", "description": "d"},
                    "ratio": {"type": "number"}
                }
            })
        );
    }

    #[test]
    fn widening_keeps_meaning() {
        let s = json!({"type": "object", "properties": {
            "n": {"type": "number", "minimum": 0},
            "both": {"type": ["integer", "number", "string"]},
            "i": {"type": ["integer", "null"], "minimum": 0},
            "not_int": {"type": "number", "not": {"type": "integer", "minimum": 0}},
            "cond": {"if": {"type": "integer"}, "then": {"type": "integer", "minimum": 0}}
        }, "required": ["n", "both", "i", "not_int", "cond"]});
        assert_eq!(
            compacted(s)["properties"],
            json!({
                "n": {"type": "number", "minimum": 0},
                "both": {"type": ["number", "string"]},
                "i": {"type": ["number", "null"]},
                "not_int": {"type": "number", "not": {"type": "integer", "minimum": 0}},
                "cond": {"if": {"type": "integer"}, "then": {"type": "number"}}
            })
        );
    }

    #[test]
    fn type_docs_go_field_docs_stay() {
        let s = json!({
            "type": "object",
            "properties": {"hit": {"$ref": "#/$defs/Hit", "description": "field doc"}},
            "$defs": {"Hit": {"type": "object", "description": "type doc",
                "properties": {"n": {"type": "integer", "description": "n doc"}}}}
        });
        assert_eq!(
            compacted(s),
            json!({
                "type": "object",
                "properties": {"hit": {"$ref": "#/$defs/Hit", "description": "field doc"}},
                "$defs": {"Hit": {"type": "object",
                    "properties": {"n": {"type": "number", "description": "n doc"}}}}
            })
        );
    }

    #[test]
    fn property_and_def_names_are_not_keywords() {
        let s = json!({
            "type": "object", "required": ["title", "format"],
            "properties": {"title": {"type": "string"}, "format": {"$ref": "#/$defs/title"}},
            "$defs": {"title": {"type": "string", "enum": ["title", "format"]}}
        });
        assert_eq!(compacted(s.clone()), s);
    }

    #[test]
    fn keeps_null_on_required_and_null_only() {
        let s = json!({"required": ["a"], "properties": {"a": {"type": ["string", "null"]}, "b": {"type": ["null"]}}});
        assert_eq!(compacted(s.clone()), s);
    }

    #[test]
    fn unsafe_merges_keep_any_of() {
        let s = json!({"properties": {
            "a": {"anyOf": [true, {"type": "null"}]},
            "b": {"description": "outer", "anyOf": [{"type": "string", "description": "inner"}, {"type": "null"}]},
            "c": {"anyOf": [{"type": "string"}, {"type": "number"}, {"type": "null"}]}
        }});
        assert_eq!(
            compacted(s),
            json!({"properties": {
                "a": {"anyOf": [true]},
                "b": {"description": "outer", "anyOf": [{"type": "string", "description": "inner"}]},
                "c": {"anyOf": [{"type": "string"}, {"type": "number"}]}
            }})
        );
    }
}
