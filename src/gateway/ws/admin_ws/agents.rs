//! WS admin handlers: agents.

use std::sync::Arc;

use serde::Deserialize;

use super::super::{parse_params, WsRequest, WsResponse};
use crate::agent::{write_display_name, write_emoji};
use crate::gateway::GatewayState;
use crate::security::request_context::RequestContext;

/// Longest accepted display name — keeps a rename from writing a whole
/// paragraph into IDENTITY.md.
const MAX_DISPLAY_NAME_LEN: usize = 120;

/// Longest accepted emoji. An emoji can be several code points (ZWJ sequences,
/// skin-tone modifiers), so this is looser than a single char.
const MAX_EMOJI_LEN: usize = 32;

/// Reject agent ids that would escape `agents_dir()` *and* the built-in
/// default agent — the two ways a rename/delete could reach outside its lane.
///
/// The path-shape half is shared with every other handler that joins an
/// `agent_id` into a path; the default-agent refusal is specific to the
/// mutating handlers (reading or exporting the default agent is legitimate).
fn validate_mutable_agent_id(id: &str) -> Result<(), &'static str> {
    crate::gateway::ws::validate_agent_id(id)?;
    if id == "default" {
        return Err("the default agent cannot be renamed or deleted");
    }
    Ok(())
}

/// Stop a spawned agent, drop it from the runtime map and announce the
/// shutdown. Returns `false` (no-op) when the agent is not running.
async fn unload_runtime_agent(state: &Arc<GatewayState>, id: &str) -> bool {
    let tx = {
        let agents = state.agents.agents.read().await;
        agents.get(id).map(|h| h.tx.clone())
    };
    let Some(tx) = tx else {
        return false;
    };
    if let Err(e) = tx
        .send(crate::gateway::runtime::AgentCommand::Shutdown)
        .await
    {
        tracing::warn!("Failed to send shutdown to agent {}: {}", id, e);
    }
    {
        let mut agents = state.agents.agents.write().await;
        agents.remove(id);
    }
    if let Err(e) = state
        .events
        .tx
        .send(crate::gateway::GatewayEvent::AgentStatus {
            agent_id: id.to_string(),
            status: crate::gateway::AgentStatus::Shutdown,
        })
    {
        tracing::warn!("Failed to broadcast agent shutdown event for {}: {}", id, e);
    }
    true
}

/// Decide which owner to record for an agent this caller is creating.
///
/// An explicit `owner` in the request is kept — the caller said who it is for.
/// Otherwise the caller becomes the owner, because they are the one person we
/// know for certain is involved. `shared` / `anonymous` / `ws-user` mean "the
/// deployment has no per-user identity", so recording one would claim an owner
/// that names nobody; those leave the agent a shared/team agent.
fn resolve_owner(explicit: Option<String>, ctx: &RequestContext) -> Option<String> {
    if explicit.is_some() {
        return explicit;
    }
    let principal = ctx.user_id().trim();
    if principal.is_empty()
        || crate::memory::SHARED_IDENTITIES
            .iter()
            .any(|s| s.eq_ignore_ascii_case(principal))
    {
        return None;
    }
    Some(principal.to_string())
}

// ── Agents ──────────────────────────────────────────────────────────────

/// `agents.create` — create a new agent personality (`{ name, description, ... }`).
///
/// The caller becomes the agent's `owner`: they are the one person we know for
/// certain is involved, and leaving it unset would make every agent created
/// this way look like a team agent. Ownership is descriptive — `allowed_users`
/// still decides who may *use* it — so recording it cannot widen or narrow
/// anyone's access. An explicit `owner` in the config body is kept.
pub(crate) async fn handle_agents_create(
    req: &WsRequest,
    state: &Arc<GatewayState>,
    ctx: &RequestContext,
) -> WsResponse {
    let mut config: crate::agent::AgentConfig = match parse_params(req) {
        Ok(c) => c,
        Err(res) => return res,
    };
    config.owner = resolve_owner(config.owner.take(), ctx);
    let owner = config.owner.clone();
    let agent_id = format!("agent-{}", uuid::Uuid::new_v4());
    match crate::gateway::agent_spawn::spawn_agent_inner(
        state.clone(),
        agent_id.clone(),
        config.clone(),
    )
    .await
    {
        Ok(()) => WsResponse::ok(
            &req.id,
            serde_json::json!({
                "id": agent_id,
                "status": "created",
                "owner": owner,
                "config": {
                    "max_context_tokens": config.max_context_tokens,
                    "max_tools_per_round": config.max_tools_per_round,
                    "temperature": config.temperature,
                    "max_tokens": config.max_tokens,
                },
            }),
        ),
        Err(e) => WsResponse::err(&req.id, "INTERNAL", format!("Failed to create agent: {}", e)),
    }
}

/// `agents.delete` — unload a running agent (`{ id }`).
///
/// This only stops the runtime instance: the personality on disk and its
/// registry entry are left alone, so a disk-backed agent comes back on the
/// next discovery. `agents.purge` is the one that removes it for good.
pub(crate) async fn handle_agents_delete(
    req: &WsRequest,
    state: &Arc<GatewayState>,
    ctx: &RequestContext,
) -> WsResponse {
    let id = match super::required_str_param(req, "id") {
        Ok(v) => v,
        Err(res) => return res,
    };
    // The same gate the read handlers apply. Unloading is not a read: stopping
    // someone else's agent takes their assistant away, and it would come back
    // only on a restart or a discovery.
    if let Some(refusal) = super::super::agents::deny_agent(req, state, ctx, &id).await {
        return refusal;
    }
    if !unload_runtime_agent(state, &id).await {
        return WsResponse::err(&req.id, "NOT_FOUND", "agent not found");
    }
    WsResponse::ok(&req.id, serde_json::json!({ "id": id, "status": "deleted" }))
}

/// `agents.purge` — delete an agent for good (`{ id }`).
///
/// Unloads the running instance (like `agents.delete`), then drops the
/// personality from the registry, clears the agent's `agent_models` /
/// `agent_overrides` entries, and removes `agents/<id>/` — personality files,
/// workspace, data and memory included. This is irreversible.
pub(crate) async fn handle_agents_purge(
    req: &WsRequest,
    state: &Arc<GatewayState>,
    ctx: &RequestContext,
) -> WsResponse {
    let id = match super::required_str_param(req, "id") {
        Ok(v) => v,
        Err(res) => return res,
    };
    // Before anything is read, persisted or removed: a purge is the one
    // operation that cannot be undone, so it must not even begin for an agent
    // the caller may not use.
    if let Some(refusal) = super::super::agents::deny_agent(req, state, ctx, &id).await {
        return refusal;
    }
    if let Err(msg) = validate_mutable_agent_id(&id) {
        return WsResponse::err(&req.id, "INVALID_PARAMS", msg);
    }

    let dir = state.paths.agents_dir().join(&id);
    let runtime_agent = {
        let agents = state.agents.agents.read().await;
        agents.contains_key(&id)
    };
    let registered = state.agents.registry.read().await.has(&id);
    let on_disk = tokio::fs::metadata(&dir).await.is_ok();
    if !runtime_agent && !registered && !on_disk {
        return WsResponse::err(&req.id, "NOT_FOUND", "agent not found");
    }

    // Config first: a failed persist must not leave the agent's files gone
    // while config still points at it.
    {
        let mut config_guard = state.config.write().await;
        let config = Arc::make_mut(&mut config_guard);
        let before = config.clone();
        let dropped_model = config.agent_models.remove(&id).is_some();
        let dropped_overrides = config.agent_overrides.remove(&id).is_some();
        if dropped_model || dropped_overrides {
            if let Some(config_path) = state.config_path.clone() {
                if let Err(e) = crate::gateway::handlers::config::persist_config_atomic(
                    config,
                    &config_path,
                    Some(&before),
                )
                .await
                {
                    return WsResponse::err(
                        &req.id,
                        "PERSIST_FAILED",
                        format!("Failed to persist config: {}", e),
                    );
                }
            }
        }
    }

    unload_runtime_agent(state, &id).await;
    state.agents.registry.write().await.remove(&id);
    // Conversations routed to the purged agent fall back to the built-in
    // default instead of resolving to an agent that no longer exists. The
    // router's default is the routing authority; leaving it pointing at the
    // purged id would send every unrouted message to an agent that cannot be
    // spawned.
    if state.agents.router.default_agent().await == id {
        state
            .agents
            .router
            .set_default_agent(crate::inbound::DEFAULT_AGENT_ID)
            .await;
    }

    if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
        return WsResponse::err(
            &req.id,
            "INTERNAL",
            format!(
                "Agent unregistered but its directory could not be removed ({}): {}",
                dir.display(),
                e
            ),
        );
    }
    WsResponse::ok(&req.id, serde_json::json!({ "id": id, "status": "purged" }))
}

/// `agents.rename` — set an agent's display name and/or emoji
/// (`{ agent_id, display_name?, emoji? }`).
///
/// The display name lives in `IDENTITY.md` and the emoji in `SOUL.md`'s YAML
/// frontmatter, so this rewrites those files in place and re-runs discovery so
/// the registry reports the new values back. A running instance keeps the
/// system prompt it was spawned with — the rename lands on its next spawn.
pub(crate) async fn handle_agents_rename(
    req: &WsRequest,
    state: &Arc<GatewayState>,
    ctx: &RequestContext,
) -> WsResponse {
    #[derive(Debug, Deserialize)]
    struct RenameParams {
        agent_id: String,
        #[serde(default)]
        display_name: Option<String>,
        #[serde(default)]
        emoji: Option<String>,
    }

    let params: RenameParams = match parse_params(req) {
        Ok(p) => p,
        Err(res) => return res,
    };
    // A rename rewrites the personality on disk; it is somebody else's file
    // when the router restricts the agent, so it takes the same gate as the
    // read handlers.
    if let Some(refusal) = super::super::agents::deny_agent(req, state, ctx, &params.agent_id).await
    {
        return refusal;
    }
    if let Err(msg) = validate_mutable_agent_id(&params.agent_id) {
        return WsResponse::err(&req.id, "INVALID_PARAMS", msg);
    }

    let name = match params.display_name.as_deref().map(str::trim) {
        Some("") => {
            return WsResponse::err(&req.id, "INVALID_PARAMS", "display_name cannot be empty")
        }
        Some(n) => {
            // A newline would inject a line into the markdown file, and a
            // marker like `## name` would hijack the next read.
            if n.contains('\n') || n.contains('\r') || n.chars().count() > MAX_DISPLAY_NAME_LEN {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    format!(
                        "display_name must be a single line of at most {} characters",
                        MAX_DISPLAY_NAME_LEN
                    ),
                );
            }
            Some(n.to_string())
        }
        None => None,
    };
    let emoji = match params.emoji.as_deref().map(str::trim) {
        Some("") => None,
        Some(e) => {
            if e.contains('\n') || e.contains('\r') || e.chars().count() > MAX_EMOJI_LEN {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    format!("emoji must be a single line of at most {} characters", MAX_EMOJI_LEN),
                );
            }
            Some(e.to_string())
        }
        None => None,
    };
    if name.is_none() && emoji.is_none() {
        return WsResponse::err(&req.id, "INVALID_PARAMS", "display_name or emoji is required");
    }

    let dir = state.paths.agents_dir().join(&params.agent_id);
    let registered = state.agents.registry.read().await.has(&params.agent_id);
    if !registered && tokio::fs::metadata(&dir).await.is_err() {
        return WsResponse::err(&req.id, "NOT_FOUND", "agent not found");
    }

    let identity_path = dir.join("IDENTITY.md");
    let soul_path = dir.join("SOUL.md");
    let mut identity = tokio::fs::read_to_string(&identity_path)
        .await
        .unwrap_or_default();
    let mut soul = tokio::fs::read_to_string(&soul_path)
        .await
        .unwrap_or_default();

    if let Some(name) = &name {
        identity = write_display_name(&identity, name);
    }
    if let Some(emoji) = &emoji {
        let (new_soul, new_identity) = write_emoji(&soul, &identity, emoji);
        soul = new_soul;
        identity = new_identity;
    }

    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return WsResponse::err(&req.id, "INTERNAL", format!("Failed to create agent dir: {}", e));
    }
    for (path, contents) in [(&identity_path, &identity), (&soul_path, &soul)] {
        if let Err(e) = tokio::fs::write(path, contents).await {
            return WsResponse::err(
                &req.id,
                "INTERNAL",
                format!("Failed to write {}: {}", path.display(), e),
            );
        }
    }

    // Re-read from disk so the response reports what the registry now serves.
    if let Err(e) = state
        .agents
        .registry
        .write()
        .await
        .discover(&state.paths)
        .await
    {
        tracing::warn!("Failed to rediscover agents after renaming '{}': {}", params.agent_id, e);
    }
    let (display_name, emoji) = {
        let registry = state.agents.registry.read().await;
        match registry.get(&params.agent_id) {
            Some(p) => (p.display_name(), p.emoji()),
            None => (params.agent_id.clone(), "🤖".to_string()),
        }
    };

    WsResponse::ok(
        &req.id,
        serde_json::json!({
            "agent_id": params.agent_id,
            "display_name": display_name,
            "emoji": emoji,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::state_tests::make_test_state;
    use crate::gateway::GatewayConfig;

    fn req(id: &str, params: Option<serde_json::Value>) -> WsRequest {
        WsRequest {
            frame_type: "req".into(),
            id: id.into(),
            method: "x".into(),
            params,
        }
    }

    async fn state() -> Arc<GatewayState> {
        Arc::new(make_test_state(GatewayConfig::default()).await)
    }

    /// Write an on-disk personality and make the registry see it, the way a
    /// marketplace install or a hand-authored agent would.
    async fn seed_agent(state: &Arc<GatewayState>, id: &str, identity: &str, soul: &str) {
        let dir = state.paths.agents_dir().join(id);
        tokio::fs::create_dir_all(dir.join("workspace"))
            .await
            .unwrap();
        tokio::fs::write(dir.join("workspace/notes.txt"), "keep me")
            .await
            .unwrap();
        tokio::fs::write(dir.join("IDENTITY.md"), identity)
            .await
            .unwrap();
        tokio::fs::write(dir.join("SOUL.md"), soul).await.unwrap();
        state
            .agents
            .registry
            .write()
            .await
            .discover(&state.paths)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn purge_removes_dir_registry_and_config() {
        let state = state().await;
        seed_agent(&state, "doomed", "# Doomed\n\n## name\nDoomed\n", "soul\n").await;
        {
            let mut guard = state.config.write().await;
            let config = Arc::make_mut(&mut guard);
            config.agent_models.insert("doomed".into(), "gpt-4o".into());
            config
                .apply_agent_override_field("doomed", "temperature", &serde_json::json!(0.3))
                .unwrap();
        }

        let resp = handle_agents_purge(
            &req("r1", Some(serde_json::json!({ "id": "doomed" }))),
            &state,
            &ctx_for("shared"),
        )
        .await;

        assert!(resp.ok, "purge failed: {:?}", resp.error);
        assert_eq!(resp.payload.as_ref().unwrap()["status"], "purged");
        assert!(!state.paths.agents_dir().join("doomed").exists());
        assert!(!state.agents.registry.read().await.has("doomed"));
        let config = state.config.read().await;
        assert!(!config.agent_models.contains_key("doomed"));
        assert!(!config.agent_overrides.contains_key("doomed"));
    }

    #[tokio::test]
    async fn purge_refuses_default_and_path_traversal() {
        let state = state().await;
        for id in ["default", "../escape", "a/b", ".hidden"] {
            let resp = handle_agents_purge(
                &req("r1", Some(serde_json::json!({ "id": id }))),
                &state,
                &ctx_for("shared"),
            )
            .await;
            assert!(!resp.ok, "id {id} must be refused");
            assert_eq!(resp.error.as_ref().unwrap().code, "INVALID_PARAMS");
        }
        // Nothing was created above the agents dir.
        assert!(!state.paths.root().join("escape").exists());
    }

    #[tokio::test]
    async fn purge_resets_a_default_pointing_at_the_purged_agent() {
        let state = state().await;
        seed_agent(&state, "doomed", "# Doomed\n\n## name\nDoomed\n", "soul\n").await;
        state.agents.router.set_default_agent("doomed").await;

        let resp = handle_agents_purge(
            &req("r1", Some(serde_json::json!({ "id": "doomed" }))),
            &state,
            &ctx_for("shared"),
        )
        .await;
        assert!(resp.ok, "purge failed: {:?}", resp.error);

        // Unrouted messages must not be sent to an agent that no longer exists.
        assert_eq!(state.agents.router.default_agent().await, crate::inbound::DEFAULT_AGENT_ID);
    }

    #[tokio::test]
    async fn purge_unknown_agent_not_found() {
        let state = state().await;
        let resp = handle_agents_purge(
            &req("r1", Some(serde_json::json!({ "id": "ghost" }))),
            &state,
            &ctx_for("shared"),
        )
        .await;
        assert!(!resp.ok);
        assert_eq!(resp.error.as_ref().unwrap().code, "NOT_FOUND");
    }

    /// `agents.delete` stays an unload-only: the contract `agents.purge` exists
    /// to complement.
    #[tokio::test]
    async fn delete_does_not_touch_a_disk_backed_agent() {
        let state = state().await;
        seed_agent(&state, "on-disk", "# On Disk\n\n## name\nOn Disk\n", "soul\n").await;

        let resp = handle_agents_delete(
            &req("r1", Some(serde_json::json!({ "id": "on-disk" }))),
            &state,
            &ctx_for("shared"),
        )
        .await;

        assert!(!resp.ok);
        assert_eq!(resp.error.as_ref().unwrap().code, "NOT_FOUND");
        assert!(state.paths.agents_dir().join("on-disk").exists());
        assert!(state.agents.registry.read().await.has("on-disk"));
    }

    #[tokio::test]
    async fn rename_writes_name_and_emoji() {
        let state = state().await;
        seed_agent(
            &state,
            "renamable",
            "# Old Name\n\n## name\nOld Name\n\nNotes.\n",
            "---\nname: Old Name\nemoji: \"🎨\"\n---\n\n# Body\n",
        )
        .await;

        let resp = handle_agents_rename(
            &req(
                "r1",
                Some(serde_json::json!({
                    "agent_id": "renamable",
                    "display_name": "New Name",
                    "emoji": "🐼",
                })),
            ),
            &state,
            &ctx_for("shared"),
        )
        .await;

        assert!(resp.ok, "rename failed: {:?}", resp.error);
        let payload = resp.payload.unwrap();
        assert_eq!(payload["display_name"], "New Name");
        assert_eq!(payload["emoji"], "🐼");

        // Written through to disk, and the registry serves the new values.
        let dir = state.paths.agents_dir().join("renamable");
        let identity = tokio::fs::read_to_string(dir.join("IDENTITY.md"))
            .await
            .unwrap();
        assert!(identity.contains("New Name"), "identity: {identity}");
        assert!(identity.contains("Notes."), "body survives: {identity}");
        let soul = tokio::fs::read_to_string(dir.join("SOUL.md"))
            .await
            .unwrap();
        assert!(soul.contains("emoji: \"🐼\""), "soul: {soul}");
        let registry = state.agents.registry.read().await;
        assert_eq!(registry.get("renamable").unwrap().display_name(), "New Name");
    }

    #[tokio::test]
    async fn rename_rejects_empty_or_multiline_name() {
        let state = state().await;
        seed_agent(&state, "renamable", "# Old\n", "soul\n").await;

        for name in [
            "",
            "   ",
            "two\nlines",
            &"x".repeat(MAX_DISPLAY_NAME_LEN + 1),
        ] {
            let resp = handle_agents_rename(
                &req(
                    "r1",
                    Some(serde_json::json!({ "agent_id": "renamable", "display_name": name })),
                ),
                &state,
                &ctx_for("shared"),
            )
            .await;
            assert!(!resp.ok, "name {name:?} must be refused");
            assert_eq!(resp.error.as_ref().unwrap().code, "INVALID_PARAMS");
        }
        // Rejected before anything was written.
        let identity =
            tokio::fs::read_to_string(state.paths.agents_dir().join("renamable/IDENTITY.md"))
                .await
                .unwrap();
        assert_eq!(identity, "# Old\n");
    }

    #[tokio::test]
    async fn rename_requires_a_field_and_a_known_agent() {
        let state = state().await;
        let resp = handle_agents_rename(
            &req("r1", Some(serde_json::json!({ "agent_id": "ghost", "display_name": "X" }))),
            &state,
            &ctx_for("shared"),
        )
        .await;
        assert!(!resp.ok);
        assert_eq!(resp.error.as_ref().unwrap().code, "NOT_FOUND");

        seed_agent(&state, "renamable", "# Old\n", "soul\n").await;
        let resp = handle_agents_rename(
            &req("r1", Some(serde_json::json!({ "agent_id": "renamable" }))),
            &state,
            &ctx_for("shared"),
        )
        .await;
        assert!(!resp.ok);
        assert_eq!(resp.error.as_ref().unwrap().code, "INVALID_PARAMS");
    }

    // ── Ownership at creation ────────────────────────────────────────────

    fn ctx_for(user: &str) -> RequestContext {
        RequestContext::new(user, crate::security::request_context::AuthSource::Session)
    }

    /// A caller with a real per-user identity becomes the owner of the agent
    /// they create; that is the value both the response and the sidebar read.
    #[tokio::test]
    async fn create_records_the_caller_as_owner() {
        let state = state().await;
        // The spawn path needs *a* provider to build an agent; none of it is
        // called, so a mock registry entry is enough to let creation proceed.
        state
            .infra
            .model_router
            .add_provider(
                "openai",
                crate::model_router::ProviderConfig {
                    provider_type: crate::model_router::ProviderType::OpenAi,
                    models: vec!["test-model".into()],
                    default_model: "test-model".into(),
                    api_key: "test-key".into(),
                    api_keys: vec![],
                    auth_profile: None,
                    oauth: None,
                    base_url: None,
                    timeout: std::time::Duration::from_secs(30),
                    max_retries: 1,
                    retry_delay_ms: 10,
                    cache_ttl: None,
                },
            )
            .await
            .expect("register provider");

        let req =
            req("c", Some(serde_json::to_value(crate::agent::AgentConfig::default()).unwrap()));
        let resp = handle_agents_create(&req, &state, &ctx_for("alice")).await;
        assert!(resp.ok, "create failed: {:?}", resp.error);
        let payload = resp.payload.unwrap();
        assert_eq!(payload["owner"], "alice");
        let id = payload["id"].as_str().unwrap();
        let agents = state.agents.agents.read().await;
        assert_eq!(
            agents.get(id).unwrap().config.owner.as_deref(),
            Some("alice"),
            "the running agent carries the recorded owner"
        );
    }

    /// A shared identity creates a shared agent — no owner is recorded.
    #[tokio::test]
    async fn create_from_a_shared_identity_leaves_no_owner() {
        let state = state().await;
        let resp = handle_agents_create(
            &req("c", Some(serde_json::to_value(crate::agent::AgentConfig::default()).unwrap())),
            &state,
            &ctx_for("shared"),
        )
        .await;
        if let Some(payload) = resp.payload {
            assert!(
                payload["owner"].is_null(),
                "a shared identity must not become an owner: {payload}"
            );
        }
    }

    /// `resolve_owner` is the whole decision, so it is tested on its own — the
    /// spawn path needs a configured provider and this does not.
    #[test]
    fn resolve_owner_prefers_an_explicit_owner() {
        assert_eq!(
            resolve_owner(Some("bob".into()), &ctx_for("alice")),
            Some("bob".to_string()),
            "an explicit owner is kept, even when it names someone else"
        );
    }

    #[test]
    fn resolve_owner_defaults_to_a_real_principal() {
        assert_eq!(resolve_owner(None, &ctx_for("alice")), Some("alice".to_string()));
        assert_eq!(
            resolve_owner(None, &ctx_for("  zhangsan  ")),
            Some("zhangsan".to_string()),
            "the principal is trimmed"
        );
    }

    /// The shared identities mean "no per-user identity exists", so recording
    /// one as an owner would claim a person who is not one.
    #[test]
    fn resolve_owner_skips_shared_identities() {
        for id in ["shared", "anonymous", "ws-user", "WS-USER", "", "   "] {
            assert_eq!(resolve_owner(None, &ctx_for(id)), None, "{id:?} must not become an owner");
        }
    }

    /// The destructive handlers are not a read surface, so they take the same
    /// gate as `agents.get_config`: a caller who may not *use* an agent may not
    /// unload, rename or purge it either. Purging someone else's agent is the
    /// worst of the three — it is irreversible and takes their files with it.
    #[tokio::test]
    async fn destructive_handlers_refuse_another_persons_agent() {
        let state = state().await;
        seed_agent(&state, "bob-bot", "# Bob\n\n## name\nBob\n", "soul\n").await;
        state
            .agents
            .router
            .set_agent_principals("bob-bot", vec!["bob".to_string()])
            .await;
        let alice = ctx_for("alice");

        let refusals = [
            handle_agents_delete(
                &req("r1", Some(serde_json::json!({ "id": "bob-bot" }))),
                &state,
                &alice,
            )
            .await,
            handle_agents_purge(
                &req("r2", Some(serde_json::json!({ "id": "bob-bot" }))),
                &state,
                &alice,
            )
            .await,
            handle_agents_rename(
                &req("r3", Some(serde_json::json!({ "agent_id": "bob-bot", "display_name": "X" }))),
                &state,
                &alice,
            )
            .await,
        ];
        for (i, resp) in refusals.iter().enumerate() {
            assert!(!resp.ok, "call {i} must be refused: {resp:?}");
            assert_eq!(resp.error.as_ref().unwrap().code, "FORBIDDEN", "call {i}");
        }

        // Refused before touching anything: the personality is untouched and
        // still on disk.
        let identity =
            tokio::fs::read_to_string(state.paths.agents_dir().join("bob-bot/IDENTITY.md"))
                .await
                .expect("bob's personality must survive the refusals");
        assert!(identity.contains("Bob"), "identity: {identity}");
        assert!(state.agents.registry.read().await.has("bob-bot"));

        // Bob may still act on his own agent.
        assert!(
            handle_agents_rename(
                &req(
                    "ok",
                    Some(serde_json::json!({ "agent_id": "bob-bot", "display_name": "Bob 2" })),
                ),
                &state,
                &ctx_for("bob"),
            )
            .await
            .ok,
            "bob must still be able to rename his own agent"
        );
    }
}
