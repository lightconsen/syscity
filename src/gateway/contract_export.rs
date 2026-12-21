//! Gateway WS contract export.
//!
//! `src/gateway/protocol.rs` holds the single source of truth for method
//! names and their scopes, reconciled against the dispatcher by a test — but
//! that truth stopped at the Rust boundary. The web, desktop and mobile
//! clients hand-copy method names into their own transport code, so a rename
//! or a scope change surfaces only as a runtime failure on the other side of
//! the socket.
//!
//! This module renders that table — plus, for the hot request methods, the
//! payload schema — as artifacts those clients import or diff against:
//!
//! - `contracts/gateway-methods.json` — every method with its scope and, when
//!   annotated, its `params` JSON Schema. Schema version `/2`.
//! - `web/src/gatewayContract.generated.ts` — TypeScript interfaces generated
//!   from the same schemas, for the web workspace's typed transport.
//!
//! The parameter schemas are **derived, not hand-written**: the annotated
//! handlers parse their payloads into typed structs (`ChatSendParams`,
//! `HistoryParams`, …) that derive `schemars::JsonSchema`, so the exported
//! schema cannot drift from what the dispatcher actually accepts — it is the
//! same type the dispatcher deserializes. Methods whose handlers still parse
//! `serde_json::Value` ad hoc are exported with `"params": null` until their
//! handler gains a struct; the catalog records the gap instead of papering
//! over it.

use serde_json::{json, Value};

/// JSON Schema for a hot method's `params`, straight from the type the
/// dispatcher deserializes into. Keep this list to methods with real traffic
/// (web/CLI/desktop callers); annotate more as they gain typed param structs —
/// a hand-written schema for an ad-hoc handler would be documentation that
/// nothing enforces.
pub fn method_param_schemas() -> Vec<(&'static str, Value)> {
    use crate::gateway::types::MemorySearchRequest;
    use crate::gateway::ws::admin_ws::computer::RunParams;
    use crate::gateway::ws::{agents, ask, chat, feedback, sessions};
    use schemars::Schema;
    let schema_of = |t: &'static str, s: &Schema| -> (&'static str, Value) {
        (t, serde_json::to_value(s).unwrap_or(Value::Null))
    };
    vec![
        schema_of("chat.send", &schemars::schema_for!(chat::ChatSendParams)),
        schema_of("chat.history", &schemars::schema_for!(chat::HistoryParams)),
        schema_of("chat.abort", &schemars::schema_for!(chat::AbortParams)),
        schema_of("ask.respond", &schemars::schema_for!(ask::AskRespondParams)),
        schema_of("feedback.vote", &schemars::schema_for!(feedback::FeedbackVoteParams)),
        schema_of("sessions.create", &schemars::schema_for!(sessions::CreateParams)),
        schema_of("sessions.delete", &schemars::schema_for!(sessions::DeleteParams)),
        schema_of("sessions.get_mode", &schemars::schema_for!(sessions::GetModeParams)),
        schema_of("sessions.set_mode", &schemars::schema_for!(sessions::SetModeParams)),
        schema_of("sessions.set_model", &schemars::schema_for!(sessions::SetModelParams)),
        schema_of("sessions.subscribe", &schemars::schema_for!(sessions::SubscribeParams)),
        schema_of("agents.get", &schemars::schema_for!(agents::AgentGetParams)),
        schema_of("computer.run", &schemars::schema_for!(RunParams)),
        schema_of("memory.search", &schemars::schema_for!(MemorySearchRequest)),
        // Handlers that still parse `serde_json::Value` ad hoc: the schema
        // states what the handler actually reads today, but nothing derives
        // it — convert the handler to a typed struct to move these from
        // documentation to derivation.
        (
            "computer.status",
            json!({
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "description": "One run, by id; omit for the list of running runs." }
                }
            }),
        ),
        (
            "computer.runs",
            json!({
                "type": "object",
                "properties": {
                    "include_finished": { "type": "boolean", "description": "Also return runs that have already concluded (read from disk)." }
                }
            }),
        ),
        // No-params methods: exported explicitly so a client cannot mistake
        // "not annotated" for "takes anything".
        ("sessions.list", json!({ "type": "object" })),
        ("agents.list", json!({ "type": "object" })),
        ("agents.registry", json!({ "type": "object" })),
    ]
}

/// Render the catalog from [`METHOD_SCOPES`](super::protocol::METHOD_SCOPES),
/// sorted by method name. Deterministic byte-for-byte, so the committed
/// artifact can be diffed in review.
pub fn render_method_catalog() -> String {
    let schemas = method_param_schemas();
    let params: std::collections::HashMap<&str, &Value> =
        schemas.iter().map(|(m, s)| (*m, s)).collect();

    let mut methods: Vec<Value> = crate::gateway::protocol::METHOD_SCOPES
        .iter()
        .map(|(name, scope)| {
            json!({
                "name": name,
                "scope": scope,
                "params": params.get(*name).copied(),
            })
        })
        .collect();
    methods.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or_default()
            .cmp(b["name"].as_str().unwrap_or_default())
    });

    let annotated = methods.iter().filter(|m| !m["params"].is_null()).count();
    let catalog = json!({
        "schema": "syscity.gateway-methods/2",
        "count": methods.len(),
        "annotated_params": annotated,
        "methods": methods,
    });
    serde_json::to_string_pretty(&catalog).unwrap_or_else(|_| "{}".to_string()) + "\n"
}

/// Render the generated TypeScript module from the same parameter schemas.
/// Emitted alongside the JSON catalog under the same regenerate flag; the
/// web workspace imports it when a call site wants a typed payload.
pub fn render_typescript() -> String {
    let mut out = String::from(
        "// GENERATED by src/gateway/contract_export.rs — do not edit by hand.\n\
         // Regenerate with: SYSCITY_UPDATE_CONTRACT=1 cargo test --lib gateway_method_catalog\n\
         // Parameter payloads for the annotated gateway WS methods. A method\n\
         // missing from `GatewayMethodParams` is not yet annotated on the\n\
         // gateway side; send `Record<string, unknown>` for it and check the\n\
         // handler until it gains a typed struct.\n\n",
    );

    let mut schemas = method_param_schemas();
    schemas.sort_by(|a, b| a.0.cmp(b.0));
    for (method, schema) in &schemas {
        match emit_interface(method, schema) {
            Some(ts) => out.push_str(&ts),
            None => {
                // Unsupported keyword — should be caught by the test below
                // before this ever renders; skip rather than emit a wrong type.
            }
        }
    }

    out.push_str("export interface GatewayMethodParams {\n");
    for (method, _) in &schemas {
        out.push_str(&format!("  \"{method}\": {};\n", ts_name(method)));
    }
    out.push_str("}\n");
    out
}

/// `chat.send` → `ChatSendParams`; `memory.search` → `MemorySearchParams`.
fn ts_name(method: &str) -> String {
    let mut name = String::new();
    // Capitalize each dot segment and each underscore word inside it, so
    // `sessions.get_mode` reads `SessionsGetMode`, not `SessionsGet_mode`.
    let mut capitalize_next = true;
    for ch in method.chars() {
        match ch {
            '.' | '_' => capitalize_next = true,
            c if capitalize_next => {
                name.push(c.to_ascii_uppercase());
                capitalize_next = false;
            }
            c => name.push(c),
        }
    }
    name.push_str("Params");
    name
}

/// Emit one `export interface …` from a supported-subset JSON Schema.
/// Returns `None` when the schema uses keywords outside the subset — the
/// freshness test refuses those before this can matter.
fn emit_interface(method: &str, schema: &Value) -> Option<String> {
    // Nested typed structs land in `$defs`; schemas without one resolve
    // refs against an empty table.
    let empty = Value::Object(serde_json::Map::new());
    let defs = schema
        .get("$defs")
        .or_else(|| schema.get("definitions"))
        .unwrap_or(&empty);
    // A no-params method exports as an empty interface, not a render failure.
    let empty_props = serde_json::Map::new();
    let props = schema
        .get("properties")
        .and_then(|p| p.as_object())
        .unwrap_or(&empty_props);
    let required: Vec<&str> = schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    let mut out = format!("export interface {} {{\n", ts_name(method));
    for (field, prop) in props {
        let optional = if required.contains(&field.as_str()) {
            ""
        } else {
            "?"
        };
        let ts = ts_type(prop, defs)?;
        let doc = prop
            .get("description")
            .and_then(|d| d.as_str())
            .map(|d| {
                // Doc comments cannot carry raw newlines mid-sentence; fold them.
                format!("  /** {} */\n", d.replace('\n', " "))
            })
            .unwrap_or_default();
        out.push_str(&doc);
        out.push_str(&format!("  {field}{optional}: {ts};\n"));
    }
    out.push_str("}\n\n");
    Some(out)
}

/// Map the schemars-produced JSON-Schema subset to TypeScript.
///
/// `defs` is the schema's `$defs` table, used to resolve `$ref` pointers that
/// schemars emits for nested typed structs (`mentions: Option<MentionsParams>`
/// becomes an `anyOf` over a `$ref` and a null).
fn ts_type(schema: &Value, defs: &Value) -> Option<String> {
    // A `$ref` is always to a named definition in this table.
    if let Some(reference) = schema.get("$ref").and_then(|r| r.as_str()) {
        let name = reference.rsplit('/').next()?;
        return ts_type(defs.get(name)?, defs);
    }
    // `anyOf` over a null branch is schemars' spelling of `Option<T>`.
    if let Some(branches) = schema.get("anyOf").and_then(|a| a.as_array()) {
        let non_null: Vec<&Value> = branches
            .iter()
            .filter(|b| b.get("type").and_then(|t| t.as_str()) != Some("null"))
            .collect();
        if non_null.len() == branches.len() - 1 {
            if let Some(only) = non_null.first() {
                return ts_type(only, defs).map(|t| format!("{t} | null"));
            }
        }
        return None;
    }
    if let Some(allowed) = schema.get("enum").and_then(|e| e.as_array()) {
        let variants: Vec<String> = allowed
            .iter()
            .filter_map(|v| v.as_str().map(|s| format!("\"{s}\"")))
            .collect();
        return Some(variants.join(" | "));
    }
    // `type` may be a string or — for `Option<T>` — an array carrying `"null"`.
    let type_of = match schema.get("type") {
        Some(Value::String(t)) => Some(t.clone()),
        Some(Value::Array(types)) => {
            let non_null: Vec<&str> = types
                .iter()
                .filter_map(|t| t.as_str())
                .filter(|t| *t != "null")
                .collect();
            let had_null = types.iter().any(|t| t.as_str() == Some("null"));
            if non_null.len() == 1 {
                let mapped = map_primitive(non_null[0])?;
                return Some(if had_null {
                    format!("{mapped} | null")
                } else {
                    mapped.to_string()
                });
            }
            return None;
        }
        _ => None,
    }?;
    match type_of.as_str() {
        "string" => Some("string".into()),
        "integer" | "number" => Some("number".into()),
        "boolean" => Some("boolean".into()),
        "array" => {
            let items = schema.get("items")?;
            Some(format!("ReadonlyArray<{}>", ts_type(items, defs)?))
        }
        "object" => {
            let empty_props = serde_json::Map::new();
            let props = schema
                .get("properties")
                .and_then(|p| p.as_object())
                .unwrap_or(&empty_props);
            let fields: Vec<String> = props
                .iter()
                .map(|(k, v)| {
                    let req = schema
                        .get("required")
                        .and_then(|r| r.as_array())
                        .map(|a| a.iter().filter_map(|v| v.as_str()).any(|s| s == k))
                        .unwrap_or(false);
                    let opt = if req { "" } else { "?" };
                    Some(format!("{}{}: {}", k, opt, ts_type(v, defs)?))
                })
                .collect::<Option<Vec<_>>>()?;
            Some(format!("{{ {} }}", fields.join("; ")))
        }
        _ => None,
    }
}

fn map_primitive(t: &str) -> Option<&'static str> {
    match t {
        "string" => Some("string"),
        "integer" | "number" => Some("number"),
        "boolean" => Some("boolean"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTIFACT: &str = "contracts/gateway-methods.json";
    const TS_ARTIFACT: &str = "web/src/gatewayContract.generated.ts";

    /// The committed artifacts must equal what the tables render right now.
    ///
    /// After adding, renaming or rescoping a WS method — or changing an
    /// annotated handler's param struct — regenerate with:
    ///
    /// ```text
    /// SYSCITY_UPDATE_CONTRACT=1 cargo test --lib gateway_method_catalog
    /// ```
    ///
    /// and commit the diff — these files are the contract the clients read.
    #[test]
    fn gateway_method_catalog_is_fresh() {
        let rendered = render_method_catalog();
        let ts = render_typescript();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        if std::env::var("SYSCITY_UPDATE_CONTRACT").is_ok_and(|v| v == "1") {
            let path = root.join(ARTIFACT);
            std::fs::create_dir_all(path.parent().expect("contracts dir")).expect("mkdir");
            std::fs::write(&path, &rendered).expect("write catalog");
            let ts_path = root.join(TS_ARTIFACT);
            std::fs::create_dir_all(ts_path.parent().expect("web src dir")).expect("mkdir");
            std::fs::write(&ts_path, &ts).expect("write TS");
            eprintln!("regenerated {ARTIFACT} and {TS_ARTIFACT}");
            return;
        }
        for (artifact, rendered) in [(ARTIFACT, rendered.as_str()), (TS_ARTIFACT, ts.as_str())] {
            let path = root.join(artifact);
            let committed = std::fs::read_to_string(&path).unwrap_or_else(|e| {
                panic!("{artifact} is missing ({e}); regenerate with SYSCITY_UPDATE_CONTRACT=1")
            })
            // A Windows checkout may have rewritten LF to CRLF; line endings
            // are not part of the contract freshness check.
            .replace("\r\n", "\n");
            assert_eq!(
                rendered, committed,
                "{artifact} is stale relative to the contract tables — regenerate with \
                 SYSCITY_UPDATE_CONTRACT=1 and commit the diff"
            );
        }
    }

    /// Every method in the catalog carries a scope — `None` in the table is
    /// an explicit "no scope required", exported as `null`, not silently
    /// dropped, so clients see the full surface.
    #[test]
    fn catalog_covers_every_declared_method() {
        let rendered = render_method_catalog();
        let parsed: Value = serde_json::from_str(&rendered).expect("catalog is JSON");
        assert_eq!(
            parsed["count"].as_u64(),
            Some(crate::gateway::protocol::METHOD_SCOPES.len() as u64)
        );
    }

    /// An annotated method must exist in the dispatch table, and its schema
    /// must render to TypeScript — a schema the emitter cannot express would
    /// silently drop out of the generated module while the map still names
    /// it, which tsc then refuses. Schemars' own output (null unions, `$defs`
    /// refs) is what the emitter must handle, so these schemas are the test.
    #[test]
    fn gateway_method_catalog_annotations_are_dispatched_and_renderable() {
        for (method, schema) in method_param_schemas() {
            assert!(
                crate::gateway::protocol::method_scope(method).is_some(),
                "{method} has a param schema but no METHOD_SCOPES entry"
            );
            assert!(
                emit_interface(method, &schema).is_some(),
                "{method}: schema does not render to TypeScript: {schema}"
            );
        }
    }

    /// The generated TS module must mention every annotated method.
    #[test]
    fn gateway_method_catalog_typescript_covers_annotations() {
        let ts = render_typescript();
        for (method, _) in method_param_schemas() {
            assert!(ts.contains(&format!("\"{method}\":")), "{method} missing from TS map");
        }
    }
}
