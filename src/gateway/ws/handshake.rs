//! Connection handshake: connect, hello/device auth, ping, session titles.

use super::*;
pub(super) async fn handle_connect(
    req: &WsRequest,
    conn: &Arc<tokio::sync::RwLock<ProtocolConnection>>,
    state: &Arc<GatewayState>,
    auth_mode: &crate::gateway::protocol::AuthMode,
    _cmd_tx: &mpsc::Sender<WsCommand>,
    pre_validated_auth: &WsAuthResult,
) -> WsResponse {
    let params = match req.params.as_ref() {
        Some(p) => match serde_json::from_value::<ConnectParams>(p.clone()) {
            Ok(c) => c,
            Err(e) => {
                return error_invalid_request(&req.id, format!("Invalid connect params: {}", e));
            }
        },
        None => {
            return error_invalid_request(&req.id, "Missing connect params");
        }
    };

    if params.protocol_version < PROTOCOL_VERSION_MIN || params.protocol_version > PROTOCOL_VERSION
    {
        return error_version_mismatch(&req.id);
    }

    let (user_id, granted_scopes) = match auth_mode {
        crate::gateway::protocol::AuthMode::None => {
            // The upgrade middleware already resolved this connection's
            // identity and its entitlement (`security.local_scopes`). The
            // client's request may only narrow that — asking for more must not
            // add anything.
            let scopes = crate::gateway::protocol::resolve_scopes(
                &pre_validated_auth.scopes,
                &params.scopes,
            );
            (Some(pre_validated_auth.user_id.clone()), scopes)
        }
        crate::gateway::protocol::AuthMode::Token => {
            // An agent token at the upgrade is the binding: it is the
            // credential, and re-deriving identity from the connect frame
            // alone cannot see it (the client may have a ticket, not a token).
            // Checked before `resolve_token_auth` so the frame cannot name a
            // *different* agent — a bound connection's agent is not the
            // client's to choose.
            if let Some(bound) = pre_validated_auth.bound_agent.clone() {
                let scopes = crate::gateway::protocol::resolve_scopes(
                    &pre_validated_auth.scopes,
                    &params.scopes,
                );
                return finalize_hello_ok_bound(
                    req,
                    conn,
                    &params,
                    Some(pre_validated_auth.user_id.clone()),
                    scopes,
                    Some(bound),
                    pre_validated_auth.agent_token_label.clone(),
                )
                .await;
            }
            let from_frame = resolve_token_auth(req, state, &params, conn).await;
            if from_frame.0.is_some() {
                from_frame
            } else if pre_validated_auth.scopes.is_empty() {
                // Nothing was validated at the upgrade either: an
                // unauthenticated handshake, refused below by the caller's
                // scope check.
                from_frame
            } else {
                // The upgrade already authenticated this connection — a
                // ticket (the preferred flow), a Bearer header, or `?token=`
                // — and the middleware refuses the upgrade outright without
                // one under this mode. Re-deriving identity from the frame
                // alone discarded that: a ticket-authenticated client lands
                // with no token to repeat and used to end up with zero
                // scopes. The frame may only *narrow* what the upgrade
                // granted, exactly as in `AuthMode::None`.
                let scopes = crate::gateway::protocol::resolve_scopes(
                    &pre_validated_auth.scopes,
                    &params.scopes,
                );
                (Some(pre_validated_auth.user_id.clone()), scopes)
            }
        }
        crate::gateway::protocol::AuthMode::Device => {
            return handle_device_auth(req, state, &params, conn).await;
        }
        crate::gateway::protocol::AuthMode::Tailscale => {
            let entitled: Vec<String> = DEFAULT_SCOPES.iter().map(|s| s.to_string()).collect();
            let scopes = crate::gateway::protocol::resolve_scopes(&entitled, &params.scopes);
            (Some(UserId::new("tailscale")), scopes)
        }
    };

    finalize_hello_ok(req, conn, &params, user_id, granted_scopes).await
}

async fn finalize_hello_ok(
    req: &WsRequest,
    conn: &Arc<tokio::sync::RwLock<ProtocolConnection>>,
    params: &ConnectParams,
    user_id: Option<UserId>,
    granted_scopes: Vec<String>,
) -> WsResponse {
    // Every call site without an agent binding goes through here; the bound
    // path calls `finalize_hello_ok_bound` instead.
    finalize_hello_ok_bound(req, conn, params, user_id, granted_scopes, None, None).await
}

async fn finalize_hello_ok_bound(
    req: &WsRequest,
    conn: &Arc<tokio::sync::RwLock<ProtocolConnection>>,
    params: &ConnectParams,
    user_id: Option<UserId>,
    granted_scopes: Vec<String>,
    bound_agent: Option<String>,
    agent_token_label: Option<String>,
) -> WsResponse {
    let conn_id = {
        let mut cg = conn.write().await;
        if let Some(ref client) = params.client {
            cg.client = Some(client.clone());
        }
        cg.user_id = user_id.clone();
        cg.scopes = granted_scopes.clone();
        cg.bound_agent = bound_agent.clone();
        cg.handshaked = true;
        cg.conn_id.clone()
    };

    let channel = {
        let cg = conn.read().await;
        cg.client
            .as_ref()
            .map(|c| c.id.clone())
            .unwrap_or_else(|| "ws".to_string())
    };
    let user_str = user_id
        .as_ref()
        .map(|u| u.0.as_str())
        .unwrap_or("anonymous");
    let session_key = format!("{}:{}", channel, user_str);

    let payload = HelloOkPayload {
        protocol_version: PROTOCOL_VERSION,
        session_key,
        features: vec![
            "chat".to_string(),
            "sessions".to_string(),
            "agents".to_string(),
            "tools".to_string(),
            "acp".to_string(),
            "connectors".to_string(),
        ],
        scopes_granted: granted_scopes,
        bound_agent: bound_agent.clone(),
        server: ServerInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
            conn_id: conn_id.clone(),
        },
    };

    let scopes = conn.read().await.scopes.clone();
    match (&bound_agent, &agent_token_label) {
        (Some(agent), Some(label)) => info!(
            "[{}] Handshake complete: user={:?} agent-token='{}' bound to agent='{}' scopes={:?}",
            conn_id, user_id, label, agent, scopes
        ),
        _ => info!("[{}] Handshake complete: user={:?} scopes={:?}", conn_id, user_id, scopes),
    }

    WsResponse::ok(&req.id, payload)
}

async fn resolve_token_auth(
    _req: &WsRequest,
    state: &Arc<GatewayState>,
    params: &ConnectParams,
    _conn: &Arc<tokio::sync::RwLock<ProtocolConnection>>,
) -> (Option<UserId>, Vec<String>) {
    let token = params.auth.as_ref().and_then(|a| a.token.as_ref()).cloned();

    if let Some(token_str) = token {
        if let Some(session) = state.auth.manager.validate_session(&token_str).await {
            let scopes = if session.scopes.is_empty() {
                DEFAULT_SCOPES.iter().map(|s| s.to_string()).collect()
            } else {
                session.scopes.clone()
            };
            return (Some(session.user_id), scopes);
        }
    }

    let config = state.config.read().await;
    if let Some(shared_token) = &config.security.shared_token {
        if let Some(auth) = &params.auth {
            if let Some(token) = &auth.token {
                if token == shared_token {
                    // The token is worth `security.shared_token_scopes` — not
                    // whatever the holder asks for.
                    let scopes = crate::gateway::protocol::resolve_scopes(
                        &config.security.shared_token_scopes,
                        &params.scopes,
                    );
                    return (Some(UserId::new("shared")), scopes);
                }
            }
        }
    }

    (None, Vec::new())
}

/// Scopes a paired device is entitled to.
///
/// Deployment-wide rather than per-device for now: recording the scopes the
/// human approved at pairing time is the natural follow-up, but either way the
/// entitlement has to come from the server side.
async fn device_entitled_scopes(state: &Arc<GatewayState>) -> Vec<String> {
    state.config.read().await.security.device_scopes.clone()
}

pub(super) async fn handle_device_auth(
    req: &WsRequest,
    state: &Arc<GatewayState>,
    params: &ConnectParams,
    conn: &Arc<tokio::sync::RwLock<ProtocolConnection>>,
) -> WsResponse {
    use crate::gateway::GatewayEvent;
    use crate::security::device_pairing::DeviceAccessResult;

    if let Some(token) = params.auth.as_ref().and_then(|a| a.token.as_ref()) {
        if let Some(device_id) = state.auth.device_pairing_store.validate_token(token).await {
            let scopes = crate::gateway::protocol::resolve_scopes(
                &device_entitled_scopes(state).await,
                &params.scopes,
            );
            return finalize_hello_ok(req, conn, params, Some(UserId::new(&device_id)), scopes)
                .await;
        }
    }

    let device = match &params.device {
        Some(d) => d,
        None => {
            return error_invalid_request(&req.id, "Device auth requires device.id");
        }
    };

    let result = state
        .auth
        .device_pairing_store
        .request_access(&device.id, None, device.public_key.as_deref())
        .await;

    match result {
        DeviceAccessResult::Authorized { token: _ } => {
            let scopes = crate::gateway::protocol::resolve_scopes(
                &device_entitled_scopes(state).await,
                &params.scopes,
            );
            finalize_hello_ok(req, conn, params, Some(UserId::new(&device.id)), scopes).await
        }
        DeviceAccessResult::PairingRequired { code } => {
            if let Err(e) = state.events.tx.send(GatewayEvent::DevicePairRequested {
                device_id: device.id.clone(),
                code: code.clone(),
                display_name: None,
            }) {
                warn!("Failed to broadcast DevicePairRequested for {}: {}", device.id, e);
            }
            error_invalid_request(
                &req.id,
                format!(
                    "Device pairing required. Use 'syscity device approve {}' to approve.",
                    code
                ),
            )
        }
        DeviceAccessResult::AlreadyPending { code } => error_invalid_request(
            &req.id,
            format!("Device pairing pending. Code: {}. Wait for admin approval.", code),
        ),
        DeviceAccessResult::RateLimited => error_rate_limited(&req.id),
    }
}

pub(super) fn handle_ping(req: &WsRequest) -> WsResponse {
    WsResponse::ok(&req.id, serde_json::json!({}))
}

/// `methods.list` — every WS method and the scope it requires.
///
/// Published from the same table the dispatcher's authorization reads
/// (`protocol::METHOD_SCOPES`), so a client can discover the surface without
/// a hand-written copy of it going stale — and a test holds that table
/// against the dispatcher's arms.
pub(super) fn handle_methods_list(req: &WsRequest) -> WsResponse {
    let methods: Vec<serde_json::Value> = crate::gateway::protocol::METHOD_SCOPES
        .iter()
        .map(|(method, scope)| {
            serde_json::json!({
                "method": method,
                // `None` is the pre-auth pair (`connect`/`ping`): no scope.
                "scope": scope,
            })
        })
        .collect();
    WsResponse::ok(
        &req.id,
        serde_json::json!({
            "protocol_version": crate::gateway::protocol::PROTOCOL_VERSION,
            "count": methods.len(),
            "methods": methods,
        }),
    )
}

/// Prompt for generating session titles via LLM.
const SESSION_TITLE_PROMPT: &str = "Summarize the following user message into a very short session title (at most 6 words, no punctuation, no explanation).\n\nMessage: {message}\n\nTitle:";

/// A first message short enough that the LLM round can only reword it.
///
/// The fallback title is the message's first six words, so for a message that
/// already fits that budget the model was asked to repeat its input — at the
/// cost of a full completion (~1.4 s) before the first reply could start.
/// Below both limits the fallback is strictly as good and free.
const TITLE_GENERATION_MIN_CHARS: usize = 32;
const TITLE_GENERATION_MIN_WORDS: usize = 7;

/// Generate a concise session title by asking an LLM to summarize the user's
/// first message.
///
/// The word gate uses [`crate::utils::text::approx_word_count`], not
/// `split_whitespace`: a Chinese first message has no spaces, so the old gate
/// counted it as one "word" and every Chinese conversation got a truncated
/// copy of its own first line as a title instead of a summary.
pub(super) async fn generate_session_title(
    router: &crate::model_router::ModelRouter,
    message: &str,
) -> crate::Result<String> {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return Ok("New Session".to_string());
    }
    if trimmed.chars().count() < TITLE_GENERATION_MIN_CHARS
        || crate::utils::text::approx_word_count(trimmed) < TITLE_GENERATION_MIN_WORDS
    {
        return Ok(fallback_session_name(trimmed));
    }

    let prompt = SESSION_TITLE_PROMPT.replace("{message}", trimmed);

    let messages = vec![
        ProviderMessage::system("You generate concise session titles."),
        ProviderMessage::user(prompt),
    ];

    // Title generation is a cheap, high-frequency side task: route it through
    // the `session_title` role so a deployment can pin a small model instead
    // of paying the default model's price for a six-word summary.
    let response = router
        .complete_for_role(crate::model_router::roles::ROLE_SESSION_TITLE, messages, None)
        .await?;
    let title = response
        .message
        .content
        .trim()
        .trim_matches(['"', '\'', '“', '”', '‘', '’'])
        .to_string();

    Ok(clean_session_title(&title))
}

/// Fallback title generation when LLM summarization fails.
pub(super) fn fallback_session_name(message: &str) -> String {
    let name = message
        .split_whitespace()
        .take(6)
        .collect::<Vec<_>>()
        .join(" ");
    clean_session_title(&name)
}

/// Trim and truncate a session title to keep it sidebar-friendly.
///
/// Truncation is by **characters**, not bytes. A byte slice at a fixed offset
/// panics on any multibyte script — a Chinese title of fourteen characters is
/// already past forty bytes — and the panic lives in a `tokio::spawn` on the
/// chat path, so the visible failure was every Chinese conversation losing
/// its title and a panic line on stderr.
fn clean_session_title(name: &str) -> String {
    const MAX_CHARS: usize = 40;
    let name = name.replace(['\n', '\r'], " ").trim().to_string();
    if name.is_empty() {
        return "New Session".to_string();
    }
    let mut chars = name.chars();
    let head: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::protocol::AuthMode;
    use crate::gateway::state_tests::{make_test_conn, make_test_state};
    use crate::gateway::ws::WsAuthResult;
    use crate::gateway::GatewayConfig;
    use crate::security::UserId;

    fn req(id: &str, params: Option<serde_json::Value>) -> WsRequest {
        WsRequest {
            frame_type: "req".into(),
            id: id.into(),
            method: "connect".into(),
            params,
        }
    }

    fn params(overrides: serde_json::Value) -> Option<serde_json::Value> {
        let mut p = serde_json::json!({ "protocol_version": PROTOCOL_VERSION });
        if let Some(obj) = overrides.as_object() {
            for (k, v) in obj {
                p[k] = v.clone();
            }
        }
        Some(p)
    }

    async fn state() -> Arc<GatewayState> {
        Arc::new(make_test_state(GatewayConfig::default()).await)
    }

    /// A `WsAuthResult` as the upgrade middleware builds one for a
    /// **validated** credential.
    fn validated_upgrade() -> WsAuthResult {
        WsAuthResult {
            user_id: UserId::new("u1"),
            scopes: vec!["chat".to_string()],
            bound_agent: None,
            agent_token_label: None,
        }
    }

    async fn dispatch_connect(
        conn: &Arc<tokio::sync::RwLock<ProtocolConnection>>,
        state: &Arc<GatewayState>,
        auth_mode: AuthMode,
        params: Option<serde_json::Value>,
    ) -> WsResponse {
        dispatch_connect_pre(conn, state, auth_mode, params, validated_upgrade()).await
    }

    /// Same, with an explicit upgrade result — for the case where the upgrade
    /// validated nothing.
    async fn dispatch_connect_pre(
        conn: &Arc<tokio::sync::RwLock<ProtocolConnection>>,
        state: &Arc<GatewayState>,
        auth_mode: AuthMode,
        params: Option<serde_json::Value>,
        pre: WsAuthResult,
    ) -> WsResponse {
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel::<WsCommand>(1);
        handle_connect(&req("r1", params), conn, state, &auth_mode, &cmd_tx, &pre).await
    }

    #[tokio::test]
    async fn connect_missing_params_errors() {
        let state = state().await;
        let conn = make_test_conn(&[]);
        let resp = dispatch_connect(&conn, &state, AuthMode::None, None).await;
        assert!(!resp.ok);
        assert_eq!(resp.error.as_ref().unwrap().code, "INVALID_PARAMS");
    }

    #[tokio::test]
    async fn connect_invalid_params_errors() {
        let state = state().await;
        let conn = make_test_conn(&[]);
        let resp =
            dispatch_connect(&conn, &state, AuthMode::None, Some(serde_json::json!({"nope": 1})))
                .await;
        assert!(!resp.ok);
        assert_eq!(resp.error.as_ref().unwrap().code, "INVALID_PARAMS");
    }

    #[tokio::test]
    async fn connect_version_mismatch_errors() {
        let state = state().await;
        let conn = make_test_conn(&[]);
        let resp = dispatch_connect(
            &conn,
            &state,
            AuthMode::None,
            Some(serde_json::json!({ "protocol_version": 9999 })),
        )
        .await;
        assert!(!resp.ok);
        assert_eq!(resp.error.as_ref().unwrap().code, "VERSION_MISMATCH");
    }

    #[tokio::test]
    async fn connect_none_mode_hello_ok() {
        let state = state().await;
        let conn = make_test_conn(&[]);
        let resp = dispatch_connect(
            &conn,
            &state,
            AuthMode::None,
            params(serde_json::json!({
                "scopes": ["chat"],
                "client": { "id": "web", "version": "1.0" },
            })),
        )
        .await;
        assert!(resp.ok, "connect should succeed in None mode: {:?}", resp.error);
        let payload = resp.payload.as_ref().unwrap();
        assert_eq!(payload["protocol_version"], PROTOCOL_VERSION);
        assert_eq!(payload["session_key"], "web:u1");
        assert!(payload["features"]
            .as_array()
            .unwrap()
            .contains(&"chat".into()));
        assert!(payload["scopes_granted"]
            .as_array()
            .unwrap()
            .contains(&"chat".into()));
        assert_eq!(payload["server"]["conn_id"], "test-conn");

        // Connection state mutated by the handshake.
        let cg = conn.read().await;
        assert!(cg.handshaked);
        assert!(cg.scopes.contains(&"chat".to_string()));
    }

    /// The entitlement is what the credential is worth, never what the client
    /// asks for. This used to grant `admin` to anyone who requested it.
    #[tokio::test]
    async fn connect_none_mode_cannot_escalate_by_asking() {
        let state = state().await;
        let conn = make_test_conn(&[]);
        let resp = dispatch_connect(
            &conn,
            &state,
            AuthMode::None,
            params(serde_json::json!({ "scopes": ["chat", "admin", "pairing", "acp"] })),
        )
        .await;
        assert!(resp.ok);
        let granted = resp.payload.as_ref().unwrap()["scopes_granted"]
            .as_array()
            .unwrap()
            .clone();
        // The test connection is entitled to "chat" only: it keeps that and
        // gets nothing else.
        assert_eq!(granted, vec![serde_json::json!("chat")]);
        let cg = conn.read().await;
        assert!(!cg.scopes.contains(&"admin".to_string()));
    }

    /// Asking *only* for scopes the credential does not carry yields nothing —
    /// the request is a filter over the entitlement, so a filter that matches
    /// nothing grants nothing.
    #[tokio::test]
    async fn connect_asking_only_for_unentitled_scopes_grants_nothing() {
        let state = state().await;
        let conn = make_test_conn(&[]);
        let resp = dispatch_connect(
            &conn,
            &state,
            AuthMode::None,
            params(serde_json::json!({ "scopes": ["admin"] })),
        )
        .await;
        assert!(resp.ok);
        assert_eq!(
            resp.payload.as_ref().unwrap()["scopes_granted"]
                .as_array()
                .unwrap()
                .clone(),
            Vec::<serde_json::Value>::new()
        );
        assert!(!conn.read().await.scopes.contains(&"admin".to_string()));
    }

    /// A client may ask for *less* than it is entitled to — that is the one
    /// thing the request is allowed to do.
    #[tokio::test]
    async fn connect_can_narrow_its_scopes() {
        let mut gateway_config = GatewayConfig::default();
        gateway_config.security.local_scopes = vec![
            "chat".to_string(),
            "read".to_string(),
            "write".to_string(),
            "admin".to_string(),
        ];
        let state = Arc::new(make_test_state(gateway_config).await);
        let conn = make_test_conn(&[]);
        let pre = WsAuthResult {
            user_id: UserId::new("u1"),
            scopes: vec![
                "chat".to_string(),
                "read".to_string(),
                "write".to_string(),
                "admin".to_string(),
            ],
            bound_agent: None,
            agent_token_label: None,
        };
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel::<WsCommand>(1);
        let resp = handle_connect(
            &req("r1", params(serde_json::json!({ "scopes": ["chat"] }))),
            &conn,
            &state,
            &AuthMode::None,
            &cmd_tx,
            &pre,
        )
        .await;
        assert!(resp.ok);
        // Only the intersection: narrowing works, widening does not.
        assert_eq!(
            resp.payload.as_ref().unwrap()["scopes_granted"]
                .as_array()
                .unwrap()
                .clone(),
            vec![serde_json::json!("chat")],
            "narrowing to what was asked for"
        );
        // An empty request still means "everything I am entitled to".
        let conn2 = make_test_conn(&[]);
        let resp2 = handle_connect(
            &req("r2", params(serde_json::json!({}))),
            &conn2,
            &state,
            &AuthMode::None,
            &cmd_tx,
            &pre,
        )
        .await;
        assert_eq!(
            resp2.payload.as_ref().unwrap()["scopes_granted"]
                .as_array()
                .unwrap()
                .clone(),
            vec![
                serde_json::json!("chat"),
                serde_json::json!("read"),
                serde_json::json!("write"),
                serde_json::json!("admin")
            ],
            "an empty request means the full entitlement"
        );
    }

    /// The shared token is worth `security.shared_token_scopes`; holding it is
    /// not a licence to declare your own scopes.
    #[tokio::test]
    async fn connect_shared_token_cannot_escalate_by_asking() {
        let mut gateway_config = GatewayConfig::default();
        gateway_config.security.auth_mode = AuthMode::Token;
        gateway_config.security.shared_token = Some("s3cret".to_string());
        let state = Arc::new(make_test_state(gateway_config).await);
        let conn = make_test_conn(&[]);
        let resp = dispatch_connect(
            &conn,
            &state,
            AuthMode::Token,
            params(serde_json::json!({
                "scopes": ["chat", "read", "admin"],
                "auth": { "token": "s3cret" },
            })),
        )
        .await;
        assert!(resp.ok, "the shared token should authenticate: {:?}", resp.error);
        let granted = resp.payload.as_ref().unwrap()["scopes_granted"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(
            granted,
            vec![serde_json::json!("chat"), serde_json::json!("read")],
            "the default shared-token entitlement, not the request"
        );
    }

    #[tokio::test]
    async fn connect_token_shared_secret_ok() {
        let mut config = GatewayConfig::default();
        config.security.auth_mode = AuthMode::Token;
        config.security.shared_token = Some("secret-token".to_string());
        let state = Arc::new(make_test_state(config).await);
        let conn = make_test_conn(&[]);
        let resp = dispatch_connect(
            &conn,
            &state,
            AuthMode::Token,
            params(serde_json::json!({
                "auth": { "token": "secret-token" },
                "scopes": ["read"],
            })),
        )
        .await;
        assert!(resp.ok, "shared token should authenticate: {:?}", resp.error);
        let payload = resp.payload.as_ref().unwrap();
        assert_eq!(payload["session_key"], "ws:shared");
        assert!(payload["scopes_granted"]
            .as_array()
            .unwrap()
            .contains(&"read".into()));
    }

    /// Under token auth the upgrade is the gate: the middleware refuses an
    /// upgrade without a credential outright, so a connection that reaches
    /// the handshake was authenticated — by a ticket (the preferred flow), a
    /// Bearer header, or `?token=`. A frame carrying no token must therefore
    /// inherit that grant (narrowed by what it asks for), not be reduced to
    /// an anonymous, scope-less client: a ticket-authenticated client has no
    /// token to repeat.
    #[tokio::test]
    async fn connect_token_without_a_frame_token_inherits_the_upgrade_grant() {
        let mut config = GatewayConfig::default();
        config.security.auth_mode = AuthMode::Token;
        config.security.shared_token = Some("secret-token".to_string());
        let state = Arc::new(make_test_state(config).await);
        let conn = make_test_conn(&[]);
        let resp =
            dispatch_connect(&conn, &state, AuthMode::Token, params(serde_json::json!({}))).await;
        assert!(resp.ok);
        let payload = resp.payload.as_ref().unwrap();
        assert_eq!(payload["session_key"], "ws:u1");
        assert_eq!(
            payload["scopes_granted"].as_array().unwrap(),
            &vec![serde_json::json!("chat")],
            "the upgrade's entitlement carries through"
        );
    }

    /// …and when the upgrade validated nothing (empty scopes), the handshake
    /// stays anonymous with no scopes rather than inventing an identity.
    #[tokio::test]
    async fn connect_token_without_any_credential_is_anonymous() {
        let mut config = GatewayConfig::default();
        config.security.auth_mode = AuthMode::Token;
        config.security.shared_token = Some("secret-token".to_string());
        let state = Arc::new(make_test_state(config).await);
        let conn = make_test_conn(&[]);
        let no_upgrade = WsAuthResult {
            user_id: UserId::new("anonymous"),
            scopes: Vec::new(),
            bound_agent: None,
            agent_token_label: None,
        };
        let resp = dispatch_connect_pre(
            &conn,
            &state,
            AuthMode::Token,
            params(serde_json::json!({})),
            no_upgrade,
        )
        .await;
        assert!(resp.ok);
        let payload = resp.payload.as_ref().unwrap();
        assert_eq!(payload["session_key"], "ws:anonymous");
        assert!(payload["scopes_granted"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn connect_tailscale_user_ok() {
        let state = state().await;
        let conn = make_test_conn(&[]);
        let resp =
            dispatch_connect(&conn, &state, AuthMode::Tailscale, params(serde_json::json!({})))
                .await;
        assert!(resp.ok);
        let payload = resp.payload.as_ref().unwrap();
        assert_eq!(payload["session_key"], "ws:tailscale");
        assert!(payload["scopes_granted"]
            .as_array()
            .unwrap()
            .contains(&"chat".into()));
    }

    #[tokio::test]
    async fn connect_device_without_identity_errors() {
        let mut config = GatewayConfig::default();
        config.security.auth_mode = AuthMode::Device;
        let state = Arc::new(make_test_state(config).await);
        let conn = make_test_conn(&[]);
        let resp =
            dispatch_connect(&conn, &state, AuthMode::Device, params(serde_json::json!({}))).await;
        assert!(!resp.ok);
        assert_eq!(resp.error.as_ref().unwrap().code, "INVALID_PARAMS");
    }

    #[test]
    fn ping_returns_empty_object() {
        let resp = handle_ping(&req("r1", None));
        assert!(resp.ok);
        assert!(resp.payload.as_ref().unwrap().is_object());
    }

    #[tokio::test]
    async fn generate_title_empty_message_early_returns() {
        let router = crate::model_router::ModelRouter::new(
            crate::model_router::ModelRouterConfig::default(),
        );
        let title = generate_session_title(&router, "   ").await.unwrap();
        assert_eq!(title, "New Session");
    }

    /// A short first message must be titled without an LLM round. An
    /// unconfigured router cannot complete anything, so the assertion is also
    /// what proves no call was attempted: routing it would return an error.
    #[tokio::test]
    async fn generate_title_short_message_skips_the_llm() {
        let router = crate::model_router::ModelRouter::new(
            crate::model_router::ModelRouterConfig::default(),
        );
        let title = generate_session_title(&router, "hello there")
            .await
            .unwrap();
        assert_eq!(title, "hello there");

        // Long enough to be worth summarizing → the LLM path is taken, which
        // this router cannot serve.
        let long = "please summarize the deployment notes from yesterday for me";
        assert!(generate_session_title(&router, long).await.is_err());
    }

    #[tokio::test]
    async fn fallback_name_keeps_first_six_words() {
        assert_eq!(
            fallback_session_name("one two three four five six seven"),
            "one two three four five six"
        );
    }

    #[tokio::test]
    async fn fallback_name_empty_returns_new_session() {
        assert_eq!(fallback_session_name("  "), "New Session");
    }

    #[tokio::test]
    async fn fallback_name_truncates_long_title() {
        let long = "a".repeat(60);
        let name = fallback_session_name(&long);
        assert!(name.ends_with("..."));
        assert!(name.len() <= 43);
    }

    /// A Chinese first message must reach the LLM, not be short-circuited as a
    /// one-word fragment.
    ///
    /// An unconfigured router cannot complete anything, so an `Err` proves the
    /// LLM path was taken. Before the fix `split_whitespace().count()` was 1
    /// for the whole sentence, the gate returned the fallback, and every
    /// Chinese conversation was titled with a copy of its own first line.
    #[tokio::test]
    async fn a_long_chinese_message_takes_the_llm_path() {
        let router = crate::model_router::ModelRouter::new(
            crate::model_router::ModelRouterConfig::default(),
        );
        let message = "帮我把这个项目的配置迁移到新的数据库，并且补上回归测试和迁移文档";
        assert!(
            generate_session_title(&router, message).await.is_err(),
            "a long Chinese message must reach the LLM, not the word-count fallback"
        );
    }

    /// Truncating a title must never panic on a multibyte character.
    ///
    /// The old byte slice `&name[..40]` landed in the middle of a three-byte
    /// character for any Chinese title over thirteen characters, and the panic
    /// ran inside a spawned task, so the whole conversation silently lost its
    /// title.
    #[test]
    fn a_long_chinese_title_truncates_on_a_char_boundary() {
        let title = "这是一条相当长的中文会话标题用来测试截断不会在字符边界上崩溃".repeat(2);
        let cleaned = clean_session_title(&title);
        assert!(cleaned.ends_with("..."));
        assert_eq!(cleaned.chars().count(), 40 + 3); // 40 chars + "..."
    }

    /// A twelve-character Chinese title is under forty *bytes* of content but
    /// must not be truncated just because it is over forty bytes.
    #[test]
    fn a_short_chinese_title_is_left_whole() {
        let title = "中文标题很短不应该被截断";
        assert_eq!(clean_session_title(title), title);
    }

    #[tokio::test]
    async fn connect_sets_client_info() {
        let state = state().await;
        let conn = make_test_conn(&[]);
        let resp = dispatch_connect(
            &conn,
            &state,
            AuthMode::None,
            params(serde_json::json!({
                "client": { "id": "ios", "version": "2.1" },
            })),
        )
        .await;
        assert!(resp.ok);
        let cg = conn.read().await;
        let client = cg.client.as_ref().expect("client info stored");
        assert_eq!(client.id, "ios");
        assert_eq!(cg.scopes, vec!["chat".to_string()]);
    }

    /// `methods.list` publishes the table the dispatcher authorizes from —
    /// not a copy of it.
    #[test]
    fn methods_list_publishes_the_scope_table() {
        let req = WsRequest {
            frame_type: "req".into(),
            id: "r1".into(),
            method: "methods.list".into(),
            params: None,
        };
        let res = handle_methods_list(&req);
        assert!(res.ok, "methods.list must succeed: {:?}", res.error);
        let payload = res.payload.expect("payload");
        let methods = payload["methods"].as_array().expect("methods array");
        assert_eq!(
            methods.len(),
            crate::gateway::protocol::METHOD_SCOPES.len(),
            "the payload must carry the whole table"
        );
        assert_eq!(payload["protocol_version"], crate::gateway::protocol::PROTOCOL_VERSION);

        let find = |name: &str| {
            methods
                .iter()
                .find(|m| m["method"] == name)
                .unwrap_or_else(|| panic!("{name} missing from the manifest"))
                .clone()
        };
        assert_eq!(find("chat.send")["scope"], "chat");
        assert_eq!(find("methods.list")["scope"], "read");
        // The pre-auth pair carries no scope, and the payload says so rather
        // than inventing one.
        assert!(find("ping")["scope"].is_null());

        // Every entry matches the table it came from.
        for (method, scope) in crate::gateway::protocol::METHOD_SCOPES {
            let entry = find(method);
            match scope {
                Some(s) => assert_eq!(entry["scope"], *s, "scope of {method}"),
                None => assert!(entry["scope"].is_null(), "{method} should have no scope"),
            }
        }
    }
}
