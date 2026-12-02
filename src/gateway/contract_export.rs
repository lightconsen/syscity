//! Gateway WS method catalog export.
//!
//! `src/gateway/protocol.rs` holds the single source of truth for method
//! names and their scopes, reconciled against the dispatcher by a test — but
//! that truth stopped at the Rust boundary. The web, desktop and mobile
//! clients hand-copy method names into their own transport code, so a rename
//! or a scope change surfaces only as a runtime failure on the other side of
//! the socket.
//!
//! This module renders the table as a JSON catalog that those clients can
//! import or diff against. It is deliberately *not* full OpenRPC: the
//! dispatcher destructures each payload ad hoc, so per-method parameter
//! schemas do not exist to export. Annotating 246 dispatch arms is the
//! follow-up; the catalog still catches the drift that hurts first — a
//! method that disappears, is renamed, or changes scope.

use serde_json::{json, Value};

/// Render the catalog from [`METHOD_SCOPES`](super::protocol::METHOD_SCOPES),
/// sorted by method name. Deterministic byte-for-byte, so the committed
/// artifact can be diffed in review.
pub fn render_method_catalog() -> String {
    let mut methods: Vec<Value> = crate::gateway::protocol::METHOD_SCOPES
        .iter()
        .map(|(name, scope)| {
            json!({
                "name": name,
                "scope": scope,
            })
        })
        .collect();
    methods.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or_default()
            .cmp(b["name"].as_str().unwrap_or_default())
    });

    let catalog = json!({
        "schema": "syscity.gateway-methods/1",
        "count": methods.len(),
        "methods": methods,
    });
    serde_json::to_string_pretty(&catalog).unwrap_or_else(|_| "{}".to_string()) + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTIFACT: &str = "contracts/gateway-methods.json";

    /// The committed catalog must equal what the table renders right now.
    ///
    /// After adding, renaming or rescoping a WS method, regenerate with:
    ///
    /// ```text
    /// SYSCITY_UPDATE_CONTRACT=1 cargo test --lib gateway_method_catalog
    /// ```
    ///
    /// and commit the diff — the catalog is the contract the clients read.
    #[test]
    fn gateway_method_catalog_is_fresh() {
        let rendered = render_method_catalog();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(ARTIFACT);
        if std::env::var("SYSCITY_UPDATE_CONTRACT").is_ok_and(|v| v == "1") {
            std::fs::create_dir_all(path.parent().expect("contracts dir")).expect("mkdir");
            std::fs::write(&path, &rendered).expect("write catalog");
            eprintln!("regenerated {ARTIFACT} ({} methods)", count());
            return;
        }
        let committed = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!("{ARTIFACT} is missing ({e}); regenerate with SYSCITY_UPDATE_CONTRACT=1")
        });
        assert_eq!(
            rendered, committed,
            "{ARTIFACT} is stale relative to METHOD_SCOPES — regenerate with \
             SYSCITY_UPDATE_CONTRACT=1 and commit the diff"
        );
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

    fn count() -> usize {
        crate::gateway::protocol::METHOD_SCOPES.len()
    }
}
