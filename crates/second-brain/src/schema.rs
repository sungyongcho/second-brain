//! Checks a value against a tool's published JSON Schema.
//!
//! The MCP registry publishes each tool's input schema in `tools/list` and in
//! `docs/mcp-tools.md`; the server checks every call against that same schema before the tool
//! runs, so the published contract and the enforced one cannot drift. The checker covers the
//! keywords the registry uses; a test fails when a schema uses any other.

use serde_json::{Map, Value as Json};

/// Checks `value` against `schema`; the error names the failing location.
pub fn check(schema: &Json, value: &Json) -> Result<(), String> {
    at(schema, value, "")
}

/// Whether `text` matches a schema `pattern`. The registry's patterns are few and fixed, so each
/// is compiled once per process and kept.
fn pattern_matches(pattern: &str, text: &str) -> Result<bool, String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock, PoisonError};
    static COMPILED: OnceLock<Mutex<HashMap<String, regex::Regex>>> = OnceLock::new();
    let mut compiled = COMPILED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(re) = compiled.get(pattern) {
        return Ok(re.is_match(text));
    }
    let re = regex::Regex::new(pattern)
        .map_err(|e| format!("the schema pattern {pattern} is invalid: {e}"))?;
    let matched = re.is_match(text);
    compiled.insert(pattern.to_owned(), re);
    Ok(matched)
}

fn place(path: &str) -> String {
    if path.is_empty() {
        "the arguments".to_owned()
    } else {
        path.to_owned()
    }
}

fn type_name(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "boolean",
        Json::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Json::Number(n) if n.as_f64().is_some_and(|f| f.fract() == 0.0) => "integer",
        Json::Number(_) => "number",
        Json::String(_) => "string",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

fn has_type(value: &Json, name: &str) -> bool {
    let actual = type_name(value);
    actual == name || (name == "number" && actual == "integer")
}

fn at(schema: &Json, value: &Json, path: &str) -> Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if let Some(expected) = schema.get("type") {
        let names: Vec<&str> = match expected {
            Json::String(name) => vec![name.as_str()],
            Json::Array(names) => names.iter().filter_map(Json::as_str).collect(),
            _ => Vec::new(),
        };
        if !names.iter().any(|n| has_type(value, n)) {
            return Err(format!(
                "{} must be {}, not {}",
                place(path),
                names.join(" or "),
                type_name(value)
            ));
        }
    }
    if let Some(constant) = schema.get("const")
        && value != constant
    {
        return Err(format!("{} must be {constant}", place(path)));
    }
    if let Some(Json::Array(allowed)) = schema.get("enum")
        && !allowed.contains(value)
    {
        let names: Vec<String> = allowed.iter().map(Json::to_string).collect();
        return Err(format!(
            "{} must be one of {}",
            place(path),
            names.join(", ")
        ));
    }
    if let Some(n) = value.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(Json::as_f64)
            && n < min
        {
            return Err(format!("{} must be at least {min}", place(path)));
        }
        if let Some(max) = schema.get("maximum").and_then(Json::as_f64)
            && n > max
        {
            return Err(format!("{} must be at most {max}", place(path)));
        }
    }
    if let Some(text) = value.as_str() {
        let chars = text.chars().count() as u64;
        if let Some(min) = schema.get("minLength").and_then(Json::as_u64)
            && chars < min
        {
            return Err(format!(
                "{} must hold at least {min} characters",
                place(path)
            ));
        }
        if let Some(max) = schema.get("maxLength").and_then(Json::as_u64)
            && chars > max
        {
            return Err(format!(
                "{} must hold at most {max} characters",
                place(path)
            ));
        }
        if let Some(pattern) = schema.get("pattern").and_then(Json::as_str)
            && !pattern_matches(pattern, text)?
        {
            return Err(format!("{} must match {pattern}", place(path)));
        }
    }
    if let Some(items) = value.as_array() {
        let count = items.len() as u64;
        if let Some(min) = schema.get("minItems").and_then(Json::as_u64)
            && count < min
        {
            return Err(format!("{} must hold at least {min} items", place(path)));
        }
        if let Some(max) = schema.get("maxItems").and_then(Json::as_u64)
            && count > max
        {
            return Err(format!("{} must hold at most {max} items", place(path)));
        }
        if let Some(item) = schema.get("items") {
            for (i, v) in items.iter().enumerate() {
                at(item, v, &format!("{}[{i}]", place(path)))?;
            }
        }
    }
    if let Some(object) = value.as_object() {
        object_at(schema, object, path)?;
    }
    if let Some(Json::Array(branches)) = schema.get("allOf") {
        for branch in branches {
            at(branch, value, path)?;
        }
    }
    if let Some(condition) = schema.get("if") {
        match at(condition, value, path) {
            Ok(()) => {
                if let Some(then) = schema.get("then") {
                    at(then, value, path)?;
                }
            }
            Err(_) => {
                if let Some(otherwise) = schema.get("else") {
                    at(otherwise, value, path)?;
                }
            }
        }
    }
    if let Some(Json::Array(branches)) = schema.get("oneOf") {
        one_of(branches, value, path)?;
    }
    Ok(())
}

fn object_at(
    schema: &Map<String, Json>,
    object: &Map<String, Json>,
    path: &str,
) -> Result<(), String> {
    let join = |key: &str| {
        if path.is_empty() {
            key.to_owned()
        } else {
            format!("{path}.{key}")
        }
    };
    let properties = schema.get("properties").and_then(Json::as_object);
    if schema.get("additionalProperties") == Some(&Json::Bool(false))
        && let Some(key) = object
            .keys()
            .find(|k| properties.is_none_or(|p| !p.contains_key(*k)))
    {
        return Err(format!("unknown argument {}", join(key)));
    }
    for key in schema
        .get("required")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(Json::as_str)
    {
        if !object.contains_key(key) {
            return Err(format!("{} is required", join(key)));
        }
    }
    for (key, v) in object {
        if let Some(sub) = properties.and_then(|p| p.get(key)) {
            at(sub, v, &join(key))?;
        }
    }
    Ok(())
}

/// Exactly one branch must hold. When none does, the error of the branch the caller meant explains
/// it best: the one whose `kind` constant the value names, else the first that knows every argument
/// given. Without such a branch the arguments do not go together, and the answer says which do.
fn one_of(branches: &[Json], value: &Json, path: &str) -> Result<(), String> {
    let results: Vec<Result<(), String>> = branches.iter().map(|b| at(b, value, path)).collect();
    match results.iter().filter(|r| r.is_ok()).count() {
        1 => Ok(()),
        0 => {
            let named = branches.iter().zip(&results).find(|(b, _)| {
                let constant = &b["properties"]["kind"]["const"];
                !constant.is_null() && value.get("kind") == Some(constant)
            });
            if let Some((_, Err(e))) = named {
                return Err(e.clone());
            }
            let kinds: Vec<String> = branches
                .iter()
                .map(|b| &b["properties"]["kind"]["const"])
                .filter(|kind| !kind.is_null())
                .map(Json::to_string)
                .collect();
            if kinds.len() == branches.len() {
                return Err(format!(
                    "{}.kind must be one of {}",
                    place(path),
                    kinds.join(", ")
                ));
            }
            let Some(given) = value.as_object() else {
                return Err(format!("{} must be object", place(path)));
            };
            let knows = |branch: &Json| {
                let known = branch["properties"].as_object();
                given
                    .keys()
                    .all(|key| known.is_some_and(|k| k.contains_key(key)))
            };
            if let Some((_, Err(e))) = branches.iter().zip(&results).find(|(b, _)| knows(b)) {
                return Err(e.clone());
            }
            let shapes: Vec<String> = branches
                .iter()
                .filter_map(|b| b["properties"].as_object())
                .map(|known| {
                    known
                        .keys()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .collect();
            Err(format!(
                "{} {} {}, which do not go together; use the arguments of one form: {}",
                place(path),
                if path.is_empty() {
                    "combine"
                } else {
                    "combines"
                },
                given
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                shapes.join(" | ")
            ))
        }
        _ => Err(format!(
            "{} matches more than one allowed shape",
            place(path)
        )),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::check;

    /// A request that fits none of several forms hears what is wrong with the one it meant.
    #[test]
    fn a_wrong_shape_is_told_by_the_form_it_meant() {
        let form = |keys: &[&str], required: &[&str]| {
            let properties: serde_json::Map<String, serde_json::Value> =
                keys.iter().map(|k| ((*k).to_owned(), json!({}))).collect();
            json!({"type": "object", "properties": properties, "required": required,
                   "additionalProperties": false})
        };
        let schema = json!({"oneOf": [
            form(&["path", "map"], &["path"]),
            form(&["path", "section"], &["path", "section"]),
            form(&["path", "from", "to"], &["path", "from"]),
        ]});
        for (bad, says) in [
            (json!({"path": "a", "to": 3}), "from is required"),
            (json!({"from": 3}), "path is required"),
            (
                json!({"path": "a", "section": "b", "map": true}),
                "the arguments combine path, section, map, which do not go together; use the \
                 arguments of one form: path, map | path, section | path, from, to",
            ),
            (json!("a"), "the arguments must be object"),
        ] {
            assert_eq!(check(&schema, &bad), Err(says.to_owned()), "{bad}");
        }
    }

    /// The keywords a registry schema may use: the checked ones and the annotations.
    const KEYWORDS: &[&str] = &[
        "type",
        "properties",
        "required",
        "additionalProperties",
        "enum",
        "const",
        "minimum",
        "maximum",
        "minLength",
        "maxLength",
        "pattern",
        "items",
        "minItems",
        "maxItems",
        "oneOf",
        "allOf",
        "if",
        "then",
        "else",
        // Annotations, never checked.
        "description",
        "default",
    ];

    #[test]
    fn every_keyword_constrains_as_published() {
        let schema = json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "pattern": "^[a-z]{1,3}$"},
                "n": {"type": "integer", "minimum": 1, "maximum": 3},
                "pick": {"type": "string", "enum": ["a", "b"]},
                "text": {"type": "string", "minLength": 1, "maxLength": 2},
                "list": {"type": "array", "minItems": 1, "maxItems": 2, "items": {"oneOf": [
                    {"type": "object", "properties": {"kind": {"const": "x"}, "v": {"type": "null"}},
                     "required": ["kind", "v"], "additionalProperties": false},
                    {"type": "object", "properties": {"kind": {"const": "y"}},
                     "required": ["kind"], "additionalProperties": false}
                ]}},
                "either": {"type": ["string", "null"]}
            },
            "required": ["id"],
            "additionalProperties": false
        });
        assert_eq!(check(&schema, &json!({"id": "ab"})), Ok(()));
        let ok = json!({"id": "a", "n": 2, "pick": "b", "text": "hi",
                        "list": [{"kind": "x", "v": null}, {"kind": "y"}], "either": null});
        assert_eq!(check(&schema, &ok), Ok(()));
        for (bad, says) in [
            (json!({}), "id is required"),
            (json!({"id": "abcd"}), "id must match"),
            (json!({"id": 1}), "id must be string"),
            (json!({"id": "a", "n": 0}), "n must be at least 1"),
            (json!({"id": "a", "n": 4}), "n must be at most 3"),
            (json!({"id": "a", "n": 1.5}), "n must be integer"),
            (json!({"id": "a", "pick": "c"}), "pick must be one of"),
            (json!({"id": "a", "text": ""}), "text must hold at least 1"),
            (
                json!({"id": "a", "text": "abc"}),
                "text must hold at most 2",
            ),
            (json!({"id": "a", "list": []}), "list must hold at least 1"),
            (
                json!({"id": "a", "list": [{"kind": "x"}]}),
                "list[0].v is required",
            ),
            (
                json!({"id": "a", "list": [{"kind": "z"}]}),
                "list[0].kind must be one of \"x\", \"y\"",
            ),
            (
                json!({"id": "a", "either": 3}),
                "either must be string or null",
            ),
            (json!({"id": "a", "extra": 1}), "unknown argument extra"),
        ] {
            let err = check(&schema, &bad).unwrap_err();
            assert!(err.contains(says), "{bad}: {err}");
        }
    }

    /// Every keyword a registry schema publishes is one the checker enforces or an annotation.
    #[test]
    fn registry_schemas_use_only_checked_keywords() {
        fn walk(schema: &serde_json::Value, tool: &str) {
            let Some(map) = schema.as_object() else {
                return;
            };
            for (key, value) in map {
                assert!(KEYWORDS.contains(&key.as_str()), "{tool}: {key}");
                match key.as_str() {
                    "properties" => value
                        .as_object()
                        .unwrap()
                        .values()
                        .for_each(|v| walk(v, tool)),
                    "items" | "if" | "then" | "else" => walk(value, tool),
                    "oneOf" | "allOf" => {
                        value.as_array().unwrap().iter().for_each(|v| walk(v, tool))
                    }
                    _ => {}
                }
            }
        }
        for tool in crate::mcp::TOOLS {
            walk(&(tool.schema)(), tool.name);
        }
    }
}
