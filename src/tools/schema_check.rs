//! Tool-call argument validation against a tool's declared JSON schema.
//!
//! The registry advertises each tool's `parameters_schema` to the model but
//! never checked what the model actually sent back: a hallucinated argument
//! name or a wrong-typed value surfaced as whichever error the tool body
//! happened to produce, costing a tool iteration to discover. This module
//! validates arguments against the tool's own schema at the single choke
//! point every execution path already passes through, and returns a
//! structured error the model can self-correct from.
//!
//! Deliberately a *subset* validator. The built-in schemas (written by hand
//! via [`create_schema`](super::util::create_schema)) use a small keyword
//! set; external schemas (MCP servers, plugins) may use any JSON Schema
//! feature. A schema that uses a keyword outside the supported set is
//! **skipped, not enforced** — the alternative, guessing at semantics, is
//! how a validator ends up rejecting legitimate calls. Skipping is logged
//! once per tool so the gap is visible without spamming every call.
//!
//! Supported keywords: `type` (including per-property), `properties`,
//! `required`, `enum`, `items`, `minimum`, `maximum`. Ignored-safe keywords
//! (annotations or constraints that can only widen acceptance):
//! `description`, `title`, `default`, `format`, `additionalProperties`,
//! `patternProperties`. Anything else marks the schema unsupported.

use serde_json::Value;
use std::collections::HashSet;
use std::sync::LazyLock;

/// Keywords this validator implements.
const SUPPORTED: &[&str] = &[
    "type",
    "properties",
    "required",
    "enum",
    "items",
    "minimum",
    "maximum",
];

/// Keywords that are safe to ignore: annotations, or constraints whose
/// default behaviour already accepts everything this validator would accept.
const IGNORED_SAFE: &[&str] = &[
    "description",
    "title",
    "default",
    "format",
    "additionalProperties",
    "patternProperties",
    "$schema",
    "$id",
    "examples",
];

/// Schemas we have already logged as unsupported, so a busy tool warns once
/// instead of on every call.
static UNSUPPORTED_WARNED: LazyLock<std::sync::Mutex<HashSet<String>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashSet::new()));

/// Why a schema cannot be enforced by this validator, if it can't be.
///
/// Returns `None` when the schema is fully within the supported subset.
pub fn unsupported_reason(schema: &Value) -> Option<String> {
    check_keywords(schema)
}

fn check_keywords(schema: &Value) -> Option<String> {
    let Some(obj) = schema.as_object() else {
        return Some("schema is not an object".to_string());
    };
    for (key, value) in obj {
        if SUPPORTED.contains(&key.as_str()) || IGNORED_SAFE.contains(&key.as_str()) {
            // Recurse only into subschemas we actually walk during
            // validation; `items` and nested `properties` are the two
            // places a foreign keyword can hide.
            match key.as_str() {
                "properties" => {
                    if let Some(props) = value.as_object() {
                        for sub in props.values() {
                            if let Some(reason) = check_keywords(sub) {
                                return Some(reason);
                            }
                        }
                    }
                }
                "items" => {
                    if let Some(reason) = check_keywords(value) {
                        return Some(reason);
                    }
                }
                _ => {}
            }
            continue;
        }
        return Some(format!("unsupported keyword `{key}`"));
    }
    // `type` as an array (`["string", "null"]`) is legal JSON Schema but not
    // implemented; treat it as unsupported rather than guessing.
    if let Some(Value::Array(types)) = obj.get("type") {
        return Some(format!(
            "`type` is an array ({})",
            types
                .iter()
                .filter_map(|t| t.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    None
}

/// Validate `args` against `schema`, returning a model-readable message on
/// failure. `tool_name` only appears in the message text.
///
/// The caller decides what to do with an unsupported schema — the intended
/// pattern is [`ensure_supported_or_warn`], then skip.
pub fn validate_args(schema: &Value, args: &Value, tool_name: &str) -> Result<(), String> {
    validate_args_inner(schema, args)
        .map_err(|msg| format!("Invalid arguments for tool '{tool_name}': {msg}"))
}

fn validate_args_inner(schema: &Value, args: &Value) -> Result<(), String> {
    // No args at all is the same as an empty object: `parse_tool_args`
    // produces `{}` for empty input, but direct callers may pass `null`.
    let args = if args.is_null() {
        &Value::Object(serde_json::Map::new())
    } else {
        args
    };

    let Some(properties) = schema.get("properties").and_then(|p| p.as_object()) else {
        return Ok(()); // support check guarantees `properties` exists
    };

    if !args.is_object() {
        return Err(format!("arguments must be a JSON object, got {}", type_name_of(args)));
    }

    let empty = serde_json::Map::new();
    let args_obj = args.as_object().unwrap_or(&empty);

    // `required` first: a missing property is the most common model mistake
    // and the cheapest to report.
    if let Some(required) = schema.get("required").and_then(|r| r.as_array()) {
        for key in required {
            let key = key.as_str().unwrap_or_default();
            if !key.is_empty() && !args_obj.contains_key(key) {
                return Err(format!("missing required property `{key}`"));
            }
        }
    }

    for (key, value) in args_obj {
        let Some(prop_schema) = properties.get(key) else {
            // Not declared. JSON Schema's default (`additionalProperties`
            // unset) accepts extra keys; the tool body decides whether it
            // reads them.
            continue;
        };
        validate_value(prop_schema, value, key)?;
    }
    Ok(())
}

fn validate_value(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    let err = |msg: String| -> Result<(), String> { Err(format!("{path}: {msg}")) };

    if let Some(expected) = schema.get("type").and_then(|t| t.as_str()) {
        if !type_matches(expected, value) {
            return err(format!("expected {expected}, got {}", describe(value)));
        }
    }

    if let Some(allowed) = schema.get("enum").and_then(|e| e.as_array()) {
        if !allowed.contains(value) {
            let allowed = allowed
                .iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let got = value.as_str().unwrap_or("<non-string>");
            return err(format!("must be one of [{allowed}], got `{got}`"));
        }
    }

    if let Some(min) = schema.get("minimum").and_then(|m| m.as_f64()) {
        if let Some(num) = value.as_f64() {
            if num < min {
                return err(format!("must be >= {min}"));
            }
        }
    }
    if let Some(max) = schema.get("maximum").and_then(|m| m.as_f64()) {
        if let Some(num) = value.as_f64() {
            if num > max {
                return err(format!("must be <= {max}"));
            }
        }
    }

    // Recurse: objects into their declared properties, arrays into `items`.
    if let Some(props) = schema.get("properties").and_then(|p| p.as_object()) {
        if let Some(obj) = value.as_object() {
            for (key, child) in obj {
                if let Some(child_schema) = props.get(key) {
                    validate_value(child_schema, child, &format!("{path}.{key}"))?;
                }
            }
        }
    }
    if let Some(items) = schema.get("items") {
        if let Some(arr) = value.as_array() {
            for (i, child) in arr.iter().enumerate() {
                validate_value(items, child, &format!("{path}[{i}]"))?;
            }
        }
    }
    Ok(())
}

fn type_matches(expected: &str, value: &Value) -> bool {
    match expected {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        // JSON Schema `integer` admits 3.0 (integral float); serde_json
        // distinguishes the representations, so accept both spellings.
        "integer" => {
            value.is_i64()
                || value.is_u64()
                || value.as_f64().map(|f| f.fract() == 0.0).unwrap_or(false)
        }
        "number" => value.is_number(),
        _ => true, // unknown declared type: cannot check, do not reject
    }
}

fn type_name_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn describe(value: &Value) -> String {
    match value {
        Value::String(s) => format!("string \"{s}\""),
        other => type_name_of(other).to_string(),
    }
}

/// Warn once per tool that its schema cannot be enforced, and report whether
/// validation should run.
pub fn ensure_supported_or_warn(tool_name: &str, schema: &Value) -> bool {
    match unsupported_reason(schema) {
        None => true,
        Some(reason) => {
            let mut warned = UNSUPPORTED_WARNED.lock().unwrap_or_else(|e| e.into_inner());
            if warned.insert(tool_name.to_string()) {
                tracing::warn!(
                    "Tool '{tool_name}' schema cannot be enforced by the argument validator \
                     ({reason}); its arguments are passed unvalidated. Extend the validator \
                     subset or narrow the schema."
                );
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file_schema() -> Value {
        json!({
            "type": "object",
            "description": "Read a file",
            "properties": {
                "path": { "type": "string", "description": "path" },
                "limit": { "type": "integer", "description": "max chars" },
                "mode": { "type": "string", "enum": ["raw", "text"] },
                "tags": { "type": "array", "items": { "type": "string" } },
                "opts": {
                    "type": "object",
                    "properties": { "depth": { "type": "integer", "minimum": 1, "maximum": 10 } }
                }
            },
            "required": ["path"]
        })
    }

    #[test]
    fn valid_args_pass() {
        let args = json!({"path": "a.rs", "limit": 10, "mode": "raw", "tags": ["x"], "opts": {"depth": 3}});
        assert_eq!(validate_args(&file_schema(), &args, "read_file"), Ok(()));
    }

    #[test]
    fn missing_required_is_reported() {
        let err = validate_args(&file_schema(), &json!({"limit": 1}), "read_file").unwrap_err();
        assert_eq!(err, "Invalid arguments for tool 'read_file': missing required property `path`");
    }

    #[test]
    fn wrong_type_is_reported_with_path() {
        let args = json!({"path": "a.rs", "limit": "ten"});
        let err = validate_args(&file_schema(), &args, "read_file").unwrap_err();
        assert_eq!(
            err,
            "Invalid arguments for tool 'read_file': limit: expected integer, got string \"ten\""
        );
    }

    #[test]
    fn enum_violation_lists_allowed_values() {
        let args = json!({"path": "a.rs", "mode": "binary"});
        let err = validate_args(&file_schema(), &args, "read_file").unwrap_err();
        assert!(err.contains("raw, text") && err.contains("binary"), "{err}");
    }

    #[test]
    fn nested_paths_name_the_offending_key() {
        let args = json!({"path": "a.rs", "opts": {"depth": 0}});
        let err = validate_args(&file_schema(), &args, "read_file").unwrap_err();
        assert_eq!(err, "Invalid arguments for tool 'read_file': opts.depth: must be >= 1");
        let args = json!({"path": "a.rs", "tags": ["ok", 3]});
        let err = validate_args(&file_schema(), &args, "read_file").unwrap_err();
        assert!(err.starts_with("Invalid arguments for tool 'read_file': tags[1]:"), "{err}");
    }

    #[test]
    fn undeclared_keys_are_accepted() {
        let args = json!({"path": "a.rs", "extra": {"anything": true}});
        assert_eq!(validate_args(&file_schema(), &args, "read_file"), Ok(()));
    }

    #[test]
    fn null_args_are_empty_object() {
        assert_eq!(
            validate_args(&file_schema(), &Value::Null, "read_file"),
            Err("Invalid arguments for tool 'read_file': missing required property `path`"
                .to_string())
        );
    }

    #[test]
    fn unsupported_keywords_skip_the_schema() {
        let exotic = json!({
            "type": "object",
            "properties": { "a": { "type": "string" } },
            "oneOf": [{"required": ["a"]}]
        });
        assert!(unsupported_reason(&exotic).is_some());
        assert!(!ensure_supported_or_warn("exotic_tool", &exotic));
        // Supported schemas (even with ignored-safe keywords) pass the check.
        assert!(unsupported_reason(&file_schema()).is_none());
        assert!(ensure_supported_or_warn("read_file", &file_schema()));
    }

    #[test]
    fn array_type_is_unsupported_not_guessed() {
        let nullable = json!({
            "type": "object",
            "properties": { "a": { "type": ["string", "null"] } },
            "required": []
        });
        assert!(unsupported_reason(&nullable).is_some());
    }

    #[test]
    fn integer_accepts_integral_floats() {
        let schema =
            json!({"type": "object", "properties": {"n": {"type": "integer"}}, "required": []});
        assert_eq!(validate_args(&schema, &json!({"n": 3.0}), "t"), Ok(()));
        assert!(validate_args(&schema, &json!({"n": 3.5}), "t").is_err());
    }

    #[test]
    fn minimum_maximum_enforced() {
        let schema = json!({"type": "object", "properties": {"n": {"type": "integer", "minimum": 1, "maximum": 300}}, "required": []});
        assert!(validate_args(&schema, &json!({"n": 0}), "t").is_err());
        assert!(validate_args(&schema, &json!({"n": 301}), "t").is_err());
        assert_eq!(validate_args(&schema, &json!({"n": 5}), "t"), Ok(()));
    }

    #[test]
    fn non_object_args_rejected() {
        assert!(validate_args(&file_schema(), &json!([1, 2]), "read_file").is_err());
        assert!(validate_args(&file_schema(), &json!("path"), "read_file").is_err());
    }
}
