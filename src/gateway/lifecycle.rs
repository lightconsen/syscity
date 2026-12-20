//! Gateway lifecycle functions — start, stop, build_router.
//!
//! Extracted from `gateway/mod.rs` to reduce the main module size. Each
//! function takes the pieces of [`Gateway`](super::Gateway) it needs
//! explicitly (state, config, shutdown_token, task-trackers) instead of
//! `&self`.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    middleware::{from_fn, from_fn_with_state},
    routing::{get, post},
    Router,
};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::{timeout, Duration};
use tokio_util::sync::CancellationToken;
use tower_http::cors::CorsLayer;
use tracing::{debug, error, info, warn};

use super::agent_spawn::spawn_agent_inner;
use super::*;
use super::{GatewayConfig, GatewayState};
use crate::agent::AgentConfig;
use crate::config::hot_reload::ConfigFileType;
use crate::mcp::McpToolWrapper;

// ── start ────────────────────────────────────────────────────────────

/// Warn about webhook channels that will refuse every request at runtime.
///
/// The webhook handlers fail closed (see `src/gateway/webhooks.rs`): a channel
/// without its verification secret — or, for the pairing-style channels, with
/// `dm_policy` left open — is a configuration that *looks* enabled but cannot
/// be verified. This is not a refusal (the runtime does that per request); it
/// is the loud signal that the operator's first symptom is about to be
/// "webhooks stopped working".
fn warn_on_secretless_webhook_channels(config: &GatewayConfig) {
    for (name, channel) in &config.channels {
        if !channel.enabled {
            continue;
        }
        // The credential the webhook handler resolves (and now requires).
        let has_secret = match channel.channel_type {
            crate::channels::ChannelType::Whatsapp => {
                channel.credentials.contains_key("app_secret")
            }
            crate::channels::ChannelType::Slack => {
                channel.credentials.contains_key("signing_secret")
            }
            crate::channels::ChannelType::Feishu => {
                // Feishu resolves via the secret store first (runtime check);
                // the plaintext map is only the legacy fallback, so warn on
                // its absence but say why it might not matter.
                channel.credentials.contains_key("webhook_secret")
                    || channel.credentials.contains_key("secret")
            }
            _ => continue,
        };
        if has_secret {
            continue;
        }
        warn!(
            "channel '{name}' ({:?}) is enabled but has no webhook verification secret configured — \
             every webhook request to it will be refused until one is set",
            channel.channel_type,
        );
    }
}

/// Forward delegation task changes from the store's sink channel onto the
/// gateway event bus as `GatewayEvent::DelegationTaskUpdated`.
///
/// The sink carries task ids only; each id is re-read here so the event is
/// built from the row as it exists now (a burst of writes between sends
/// collapses into one fresh event). A row whose `parent_session` does not
/// resolve to a user session — rows written before the column existed, or a
/// broken chain — is skipped: there is no session to route it to, and legacy
/// rows are swept to `failed` at startup anyway.
pub(crate) async fn delegation_event_forwarder(
    store: Arc<crate::delegation::DelegationTaskStore>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    event_tx: tokio::sync::broadcast::Sender<GatewayEvent>,
    shutdown_token: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = shutdown_token.cancelled() => {
                info!("Delegation forwarder received shutdown signal, exiting");
                break;
            }
            changed = rx.recv() => {
                let Some(task_id) = changed else { break };
                let task = match store.get_task(&task_id).await {
                    Ok(Some(task)) => task,
                    Ok(None) => continue,
                    Err(e) => {
                        warn!("Failed to re-read delegation task '{}': {}", task_id, e);
                        continue;
                    }
                };
                let session_id = match store.root_session_for_task(&task_id).await {
                    Ok(Some(sid)) => sid,
                    Ok(None) => {
                        debug!(
                            "Delegation task '{}' has no root user session; not forwarded",
                            task_id
                        );
                        continue;
                    }
                    Err(e) => {
                        warn!("Failed to resolve root session for '{}': {}", task_id, e);
                        continue;
                    }
                };
                let event = crate::gateway::GatewayEvent::DelegationTaskUpdated {
                    session_id,
                    task: crate::delegation::DelegationTaskSnapshot::from_task(
                        &task,
                        delegation_duration_ms(&task),
                    ),
                };
                if let Err(e) = event_tx.send(event) {
                    debug!("No receivers for DelegationTaskUpdated event: {}", e);
                }
            }
        }
    }
}

/// `completed_at − created_at` in milliseconds when the task is terminal.
/// Unparseable timestamps yield `None` — never a silent zero, which would
/// read as "finished instantly".
fn delegation_duration_ms(task: &crate::delegation::DelegationTask) -> Option<u64> {
    let created = chrono::DateTime::parse_from_rfc3339(&task.created_at).ok()?;
    let completed = chrono::DateTime::parse_from_rfc3339(task.completed_at.as_deref()?).ok()?;
    let ms = (completed - created).num_milliseconds();
    if ms < 0 {
        None
    } else {
        Some(ms as u64)
    }
}

/// Where a session that came in over a messaging channel should be answered.
///
/// Returns `(channel_instance, conversation_id)` when the session belongs to a
/// channel the gateway can reach, and `None` for the built-in surfaces (the WS
/// UI's `web` sessions, cron, delegation), whose answer is the event bus and
/// has no endpoint to post to.
async fn channel_target_for_session(
    state: &Arc<GatewayState>,
    session_id: Option<&str>,
) -> Option<(String, Option<String>)> {
    // 1. A session the channel bridges recorded: session -> (instance, address).
    if let Some(session_id) = session_id {
        let sessions = state.channels.session_channels.read().await;
        if let Some((channel, conversation_id)) = sessions.get(session_id) {
            return Some((channel.clone(), Some(conversation_id.clone())));
        }
    }
    // 2. A session named `{channel}:{user_id}` by the router. The channel half
    //    is an instance name because that is what the router was bound with;
    //    only accept it if such a channel is actually registered, so a plain
    //    conversation id that happens to contain a colon is not mistaken for
    //    one.
    let (channel, _user) = crate::inbound::AgentRouter::split_session_key(session_id?)?;
    let channels = state.channels.reply_dispatcher.list_channels().await;
    if channels.iter().any(|c| c == channel) {
        // The address is the session id itself: the outbound dispatch stage
        // falls back to it when no platform id is supplied, and for these
        // channels the session *is* what the platform recognises.
        return Some((channel.to_string(), None));
    }
    None
}

/// Post an agent's question to the channel its session came from.
///
/// Best-effort: a question that cannot be delivered still reaches the WS bus,
/// and failing to deliver must not swallow the agent's turn.
async fn deliver_ask_to_channel(
    state: &Arc<GatewayState>,
    event: &crate::tools::ask_user::AskRequiredEvent,
) {
    let Some((channel, conversation_id)) =
        channel_target_for_session(state, Some(&event.session_id)).await
    else {
        return;
    };

    // Remember what the person is being asked, so their next plain message in
    // this session can answer it instead of starting a new turn with the model.
    // Keyed by the session: the person's reply arrives on the same conversation,
    // whatever their user id resolves to on that platform.
    if !event.session_id.is_empty() {
        state
            .channels
            .channel_answers
            .record(
                event.session_id.clone(),
                channel.clone(),
                crate::gateway::channel_answers::PendingPrompt {
                    kind: crate::gateway::channel_answers::PromptKind::Ask,
                    id: event.ask_id.clone(),
                    options: event.options.clone(),
                    // `ask_user` free text is always accepted.
                    free_text: true,
                },
            )
            .await;
    }

    let mut text = format!("❓ {}\n\n", event.question);
    if !event.options.is_empty() {
        text.push_str("Reply with the number or the option:\n");
        for (i, option) in event.options.iter().enumerate() {
            text.push_str(&format!("  {}. {}\n", i + 1, option));
        }
    }
    if let Some(default) = &event.default {
        text.push_str(&format!("\nDefault: {default}\n"));
    }
    text.push_str(&format!("\nOr answer by id: /answer {} <text>", event.ask_id));

    send_text_to_channel(state, channel, conversation_id, text, "ask").await;
}

/// Post a pending approval to the channel its session came from.
async fn deliver_approval_to_channel(
    state: &Arc<GatewayState>,
    event: &crate::tools::approval::ApprovalRequiredEvent,
) {
    let Some((channel, conversation_id)) =
        channel_target_for_session(state, event.session_id.as_deref()).await
    else {
        return;
    };

    // Recorded under the session for the same reason as `deliver_ask_to_channel`.
    // An approval with no session cannot be attributed to a conversation, so
    // there is nobody whose reply could be matched to it.
    if let Some(session_id) = event.session_id.as_deref().filter(|s| !s.is_empty()) {
        state
            .channels
            .channel_answers
            .record(
                session_id.to_string(),
                channel.clone(),
                crate::gateway::channel_answers::PendingPrompt {
                    kind: crate::gateway::channel_answers::PromptKind::Approval,
                    id: event.approval_id.clone(),
                    options: vec![],
                    free_text: false,
                },
            )
            .await;
    }

    let text = format!(
        "🔐 Approval needed: `{}` (risk: {:?})\n\n{}\n\nReply *yes* to approve or *no* to deny. \
         \nOr by id: /approve {} · /deny {}",
        event.tool_name, event.risk_level, event.message, event.approval_id, event.approval_id
    );

    send_text_to_channel(state, channel, conversation_id, text, "approval").await;
}

/// Hand one message to the outbound pipeline, addressed to a channel.
async fn send_text_to_channel(
    state: &Arc<GatewayState>,
    channel: String,
    conversation_id: Option<String>,
    text: String,
    kind: &str,
) {
    let (model_name, model_provider) = {
        let cfg = state.config.read().await;
        (Some(cfg.model.clone()), Some(cfg.model_provider.clone()))
    };
    let ctx = crate::outbound::OutboundContext {
        session_id: String::new(),
        conversation_id,
        channel: channel.clone(),
        agent_id: String::new(),
        raw_output: text,
        tool_calls: vec![],
        usage: None,
        side_effects: vec![],
        model_name,
        model_provider,
        reasoning_content: None,
    };
    state.pipelines.outbound.process(ctx).await;
    debug!("Delivered {} prompt to channel {}", kind, channel);
}

/// Start the gateway and all its subsystems.
pub(crate) async fn start_gateway(
    state: Arc<GatewayState>,
    config: GatewayConfig,
    shutdown_token: CancellationToken,
) -> crate::Result<()> {
    info!("Starting Syscity Gateway control plane...");

    // Refuse to serve a configuration that leaves the control plane open, and
    // say so loudly when it is merely risky. This has to happen before the
    // listener exists: the point is to not come up at all. `GatewayConfig::
    // validate` is the other half: the daemon parses `config.toml` into
    // `GatewayConfig` directly, so `Config::validate` never ran on this path and
    // an unsupported setting (e.g. a VNC remote-control target) used to survive
    // to initialization and fail there.
    crate::gateway::validate_auth_config(&config)?;
    config.validate()?;

    // A webhook channel that does not carry its verification secret will
    // refuse every request at runtime — the handlers fail closed. Say so at
    // startup rather than letting the operator learn it from "webhooks stopped
    // working".
    warn_on_secretless_webhook_channels(&config);

    // ── MCP presets: auto-create mcp.toml with defaults if missing ──
    {
        let mcps_path = state.paths.config_dir().join("mcp.toml");
        if !mcps_path.exists() {
            if let Err(e) = tokio::fs::write(&mcps_path, crate::mcp::DEFAULT_PRESETS_TOML).await {
                warn!("Failed to create default MCP presets file: {e}");
            } else {
                info!("Created default MCP presets at {}", mcps_path.display());
            }
        }
    }

    // Initialize plugins if enabled
    if config.plugins.enabled {
        if config.plugins.auto_load {
            if let Err(e) = state.infra.plugin_manager.initialize().await {
                warn!("Failed to initialize plugins: {}", e);
            }

            // Watch WASM files for hot-reload
            if let Some(hot_reload) = state.infra.hot_reload.read().await.clone() {
                let plugins = state.infra.plugin_manager.list_plugins().await;
                for plugin in plugins {
                    if let Some(ref main) = plugin.manifest.main {
                        let wasm_path = plugin.path.join(main);
                        if wasm_path.exists() {
                            if let Err(e) = hot_reload
                                .watch_file(&wasm_path, ConfigFileType::Plugin)
                                .await
                            {
                                warn!(
                                    "Failed to watch WASM file for plugin '{}': {}",
                                    plugin.id(),
                                    e
                                );
                            } else {
                                debug!(
                                    "Watching WASM file for plugin '{}': {:?}",
                                    plugin.id(),
                                    wasm_path
                                );
                            }
                        }
                    }
                }
            }
        } else {
            info!("Plugin auto-load disabled, skipping initialization");
        }
    } else {
        info!("Plugin system disabled");
    }

    // Initialize skills manager
    {
        let mut skills_manager = state.tools.skills_manager.write().await;
        match skills_manager.initialize().await {
            Ok(count) => info!("✅ Skills manager initialized with {} skills", count),
            Err(e) => warn!("Failed to initialize skills manager: {}", e),
        }
    }

    // Start model-router health checks. They are registered with the task
    // registry and respect the gateway shutdown token.
    state.infra.model_router.clone().start_health_checks();

    // Register the cloud model provider when cloud is enabled (§2.7). The
    // provider's credential is a store ref to the session token, so it
    // resolves dynamically once the user logs in — no rebuild needed. The
    // model list here is only the seed; it is refreshed from cloud
    // `/v1/models` (see models.list). Update-or-add so a stale persisted
    // "cloud" entry cannot make startup fail.
    #[cfg(feature = "cloud")]
    {
        let cloud_cfg = state.config.read().await.cloud.clone();
        if cloud_cfg.enabled {
            let cfg = crate::cloud::provider::provider_config(&cloud_cfg, &[]);
            let res = if state.infra.model_router.provider_exists("cloud").await {
                state.infra.model_router.update_provider("cloud", cfg).await
            } else {
                state.infra.model_router.add_provider("cloud", cfg).await
            };
            match res {
                Ok(()) => info!("Registered cloud model provider (login to use)"),
                Err(e) => warn!("Failed to register cloud model provider: {e}"),
            }
        }
    }

    // Initialize hot reload if enabled
    let hot_reload = state.infra.hot_reload.read().await.clone();
    if let Some(ref hot_reload) = hot_reload {
        let config_path = state.paths.default_config_file();
        if let Err(e) = hot_reload
            .watch_file(&config_path, ConfigFileType::Main)
            .await
        {
            warn!("Failed to watch config file: {}", e);
        }
        // Start hot reload processing in background
        let hot_reload_clone = hot_reload.clone();
        let hot_reload_shutdown = shutdown_token.clone();
        let hot_reload_handle = tokio::spawn(async move {
            // `run()` parks on the file-watcher's channel, and the watcher
            // holds the sender for the life of the process, so it never
            // returns on its own — without the token this task would sit there
            // until shutdown aborted it.
            tokio::select! {
                res = hot_reload_clone.run() => {
                    if let Err(e) = res {
                        error!("Hot reload error: {}", e);
                    }
                }
                _ = hot_reload_shutdown.cancelled() => {}
            }
        });
        state
            .task_registry
            .insert_join("hot_reload", hot_reload_handle)
            .await;

        // Register config change handlers
        super::hot_reload::register_hot_reload_handlers(state.clone(), config.clone(), hot_reload)
            .await;
    }

    // Initialize default agent (optional - requires provider configuration)
    let default_config = super::augment_default_agent_config(&config.default_agent, &state.paths);
    match spawn_agent_in_lifecycle(state.clone(), "default".to_string(), default_config).await {
        Ok(()) => info!("Default agent spawned successfully"),
        Err(e) => {
            warn!("Failed to spawn default agent: {}", e);
            warn!("Gateway running without default agent - agents must be created via API");
        }
    }

    // Discover agents from agents/ directory (auto-discovery)
    {
        let mut registry = state.agents.registry.write().await;
        match registry.discover(&state.paths).await {
            Ok(count) => {
                if count > 0 {
                    info!("🔍 Discovered {} agents from agents/ directory", count);
                    // List discovered agents
                    for id in registry.list() {
                        if let Some(personality) = registry.get(&id) {
                            info!("  📋 Agent '{}' - {}", id, personality.display_name());
                        }
                    }
                } else {
                    info!("🔍 No agents found in agents/ directory");
                }
            }
            Err(e) => {
                warn!("Failed to discover agents: {}", e);
            }
        }
    }

    // Watch kb.toml files for hot-reload
    if let Some(ref hot_reload) = *state.infra.hot_reload.read().await {
        use crate::config::hot_reload::ConfigFileType;
        let agents_dir = state.paths.agents_dir();
        if agents_dir.exists() {
            let mut read_dir = match tokio::fs::read_dir(&agents_dir).await {
                Ok(d) => d,
                Err(e) => {
                    warn!("Failed to read agents dir for KB watching: {}", e);
                    return Ok(());
                }
            };
            while let Some(entry) = read_dir.next_entry().await.unwrap_or(None) {
                let kb_toml = entry.path().join("kb.toml");
                if kb_toml.exists() {
                    if let Err(e) = hot_reload
                        .watch_file(&kb_toml, ConfigFileType::KnowledgeBase)
                        .await
                    {
                        warn!("Failed to watch kb.toml: {:?} - {}", kb_toml, e);
                    } else {
                        info!(
                            "Watching kb.toml for agent '{}'",
                            entry
                                .path()
                                .file_name()
                                .map(|n| n.to_string_lossy())
                                .unwrap_or_default()
                        );
                    }
                }
            }
        }
    }

    // Register delegation tool with agent resolver for target_agent routing,
    // plus the shared task-state store, the `task_state` tool for delegation
    // trees (children read/write their shared state via that tool), and a
    // handoff coordinator for successor continuation.
    {
        use crate::delegation::{
            AgentWakeHandler, DelegationCoordinator, DelegationTaskStore, DelegationWake,
            TaskStateTool,
        };
        use crate::tools::DelegateTool;

        let db_url =
            format!("sqlite://{}", state.paths.data_dir().join("delegations.db").display());
        // Task changes travel store → sink channel → forwarder → gateway event
        // bus → WS clients. The sink carries task ids only; the forwarder
        // re-reads each row so events always carry fresh data.
        let (deleg_tx, deleg_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let delegation_store = Arc::new(
            DelegationTaskStore::new(&db_url)
                .await?
                .with_event_sink(deleg_tx),
        );
        let delegation_store_for_forwarder = delegation_store.clone();
        // Sweep rows left in-flight by a previous process: they belong to
        // executions that died with it and would otherwise read as "running"
        // forever.
        match delegation_store.fail_orphaned_runs().await {
            Ok(0) => {}
            Ok(n) => warn!("Marked {} orphaned delegation task(s) as failed", n),
            Err(e) => warn!("Failed to sweep orphaned delegation tasks: {}", e),
        }
        state
            .tools
            .registry
            .register_dynamic(Arc::new(TaskStateTool::new(
                delegation_store.clone(),
                state.paths.clone(),
            )));

        let resolver: Arc<dyn crate::tools::delegate_tool::AgentResolver> =
            Arc::new(super::agent_spawn::GatewayAgentResolver {
                agents: state.agents.agents.clone(),
            });
        let default_agent = {
            let agents = state.agents.agents.read().await;
            agents.get("default").map(|h| h.agent.clone())
        };

        // Parent auto-wake (v2): when a child completes after its parent's turn
        // ended, wake the parent's session with the child's result so it can
        // aggregate.  The resolver maps a parent session key to the agent that
        // owns it (router-bound user sessions for tree roots, the task row's
        // agent_id for delegated parents).
        let wake = Arc::new(DelegationWake::new(Arc::new(AgentWakeHandler::new(Arc::new(
            super::agent_spawn::GatewayWakeResolver {
                agents: state.agents.agents.clone(),
                router: state.agents.router.clone(),
                store: delegation_store.clone(),
            },
        )))));

        let delegate = if let Some(agent) = default_agent.clone() {
            DelegateTool::with_agent(0, agent)
                .with_agent_resolver(Arc::clone(&resolver))
                .with_task_store(delegation_store.clone())
                .with_wake(wake.clone())
        } else {
            DelegateTool::root()
                .with_agent_resolver(Arc::clone(&resolver))
                .with_task_store(delegation_store.clone())
                .with_wake(wake)
        };
        let coordinator = Arc::new(DelegationCoordinator::new(
            delegation_store,
            delegate.registry().clone(),
            resolver,
            default_agent,
        ));
        state
            .tools
            .registry
            .register_dynamic(Arc::new(delegate.with_coordinator(coordinator)));
        info!("DelegateTool registered with agent resolver for target_agent routing");

        // Push delegation task changes onto the gateway event bus so WS
        // clients (TUI, web) can render live task rows.
        {
            let event_tx = state.events.tx.clone();
            let shutdown_token = shutdown_token.clone();
            let handle = tokio::spawn(delegation_event_forwarder(
                delegation_store_for_forwarder,
                deleg_rx,
                event_tx,
                shutdown_token,
            ));
            state
                .task_registry
                .insert_join("delegation_event_forwarder", handle)
                .await;
        }
    }

    // Auto-connect MCP servers (non-blocking — HTTP listener starts immediately)
    init_mcp_servers(state.clone(), &config);

    // Reconnect enabled connectors (MCP-backed ones) in the background.
    {
        let connectors = state.tools.connector_manager.clone();
        let task_registry = state.task_registry.clone();
        let handle = tokio::spawn(async move {
            let n = connectors.load_and_connect().await;
            if n > 0 {
                info!("{n} connector(s) reconnected after restart");
            }
        });
        task_registry
            .insert_join("connectors:load_and_connect", handle)
            .await;
    }

    // Initialize configured channels
    super::init::channels::init_channels(state.clone(), &config).await?;

    // Start dream scheduler if enabled
    if config.effective_dreaming().enabled {
        if let Some(mm) = state.memory.manager.read().await.as_ref().cloned() {
            if let Some(tier_index) = mm.tier_index() {
                let dreaming = config.effective_dreaming();
                let speed = match dreaming.speed.to_lowercase().as_str() {
                    "fast" => crate::memory::DreamSpeed::Fast,
                    "slow" => crate::memory::DreamSpeed::Slow,
                    _ => crate::memory::DreamSpeed::Balanced,
                };
                let thinking = match dreaming.thinking.to_lowercase().as_str() {
                    "low" => crate::memory::DreamThinking::Low,
                    "high" => crate::memory::DreamThinking::High,
                    _ => crate::memory::DreamThinking::Medium,
                };
                let budget = match dreaming.budget.to_lowercase().as_str() {
                    "cheap" => crate::memory::DreamBudget::Cheap,
                    "expensive" => crate::memory::DreamBudget::Expensive,
                    _ => crate::memory::DreamBudget::Medium,
                };
                let dream_config = crate::memory::DreamConfig {
                    enabled: dreaming.enabled,
                    frequency: dreaming.frequency.clone(),
                    speed,
                    thinking,
                    budget,
                    dedup_similarity_threshold: dreaming.dedup_similarity_threshold,
                    ..crate::memory::DreamConfig::default()
                };
                let tier_system_config = crate::memory::TierSystemConfig::default();
                let mut engine = crate::memory::DreamEngine::new(dream_config, tier_system_config)
                    .with_metrics(Arc::clone(&state.memory.dream_metrics));
                // Root the dream's knowledge graph at the layout root, the same
                // root the manager's event log uses (`build_memory_manager_config`).
                // `config.workspace_dir` is the agent's *file* workspace, not the
                // memory layout root — root the graph there and it lands next to
                // the user's working files, out of step with the event log. It is
                // also `None` by default, so the graph was previously never
                // persisted at all.
                engine = engine.with_workspace_dir(state.paths.root().to_path_buf());
                if let Some(event_log) = mm.event_log() {
                    engine = engine.with_event_log(event_log.clone());
                }
                engine.initialize().await;
                let engine = Arc::new(engine);
                let mut scheduler = crate::memory::DreamScheduler::new(engine);
                let handle = scheduler.start(mm.store(), tier_index);
                state
                    .task_registry
                    .insert_join("dream_scheduler", handle)
                    .await;
                info!("Dream scheduler started");
                *state.memory.dream_scheduler.write().await = Some(scheduler);
            }
        }
    }

    // Initialize standing orders manager if configured
    if config.standing_orders.enabled {
        let mut manager = crate::standing_orders::StandingOrderManager::new(
            config.standing_orders.clone(),
            state.clone(),
        );
        manager.start().await;
        info!("Standing orders manager started");
        *state.memory.standing_order_manager.write().await = Some(manager);
    }

    // Run quality gate check if enabled
    if config.quality_gate.enabled {
        if let Err(e) = run_quality_gate_check(state.clone(), &config).await {
            if config.quality_gate.shutdown_on_failure {
                return Err(e);
            }
        }
    }

    // Start the harness scalar optimizer scheduler (§十二 可调参). Only when
    // enabled AND a real cadence ("manual" runs are triggered on demand via
    // `eval.optimizer.run`). The loop honors the shutdown token and the
    // circuit-breaker pause flag (Phase 4 guardrail hook).
    if config.eval.optimizer.enabled {
        if let Some(cadence) = crate::eval::parse_cadence(&config.eval.optimizer.cadence) {
            let optimizer = crate::eval::ScalarOptimizer::new(state.infra.optimizer.clone());
            let run_state = state.clone();
            let shutdown = run_state.shutdown_token.clone();
            let handle = tokio::spawn(async move {
                let mut interval = tokio::time::interval(cadence);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => {
                            debug!("Scalar optimizer scheduler stopped");
                            break;
                        }
                        _ = interval.tick() => {
                            if run_state.infra.optimizer.paused
                                .load(std::sync::atomic::Ordering::SeqCst)
                            {
                                debug!("Scalar optimizer scheduler paused (circuit breaker)");
                                continue;
                            }
                            let report = optimizer
                                .run(run_state.clone(), crate::eval::OptimizerRunParams::default())
                                .await;
                            // Phase 4 guardrail: after an apply, re-check online
                            // signals and auto-rollback anything that degraded.
                            if !report.applied.is_empty() {
                                let cfg = run_state.config.read().await;
                                let guard = &cfg.eval.optimizer.guardrails;
                                let guard_enabled = guard.enabled;
                                let min_votes = guard.min_votes;
                                let max_online_risks = guard.max_online_risks;
                                let window_ms = (guard.window_hours as i64) * 3600 * 1000;
                                drop(cfg);
                                if guard_enabled {
                                    let evaluator = crate::eval::OnlineSignalShadowEvaluator::new(
                                        run_state.infra.feedback_store.clone(),
                                        run_state.infra.pending_badcase_store.clone(),
                                        0.3, // stricter floor for rollback decisions
                                        min_votes,
                                        max_online_risks,
                                        window_ms,
                                    );
                                    let anomalous = match evaluator.is_anomalous().await {
                                        Ok(v) => v,
                                        Err(e) => {
                                            warn!("Post-apply signal check failed: {e}");
                                            false
                                        }
                                    };
                                    if anomalous {
                                        for applied_patch in &report.applied {
                                            match optimizer
                                                .rollback(
                                                    run_state.clone(),
                                                    &applied_patch.path,
                                                    "online_anomaly",
                                                )
                                                .await
                                            {
                                                Ok(rb) => info!(
                                                    "Auto-rollback {} {}→{}: {}",
                                                    rb.subject, rb.from, rb.to, rb.reason
                                                ),
                                                Err(e) => warn!(
                                                    "Auto-rollback failed for {}: {}",
                                                    applied_patch.path, e
                                                ),
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            });
            state
                .task_registry
                .insert_join("eval.optimizer.scheduler", handle)
                .await;
            info!(cadence_secs = cadence.as_secs(), "Scalar optimizer scheduler started");
        }
    }

    // The export pool exists whenever the feature does — artifact PDF export
    // needs a browser whether or not the debugging bridge is enabled. The
    // bridge, when it is, shares this pool rather than starting a second one.
    #[cfg(feature = "browser")]
    let export_pool = {
        let pool = Arc::new(crate::browser::BrowserPool::with_profiles(
            config.browser.pool.clone(),
            config.browser.profiles.clone(),
        ));
        *state.infra.export_pool.write().await = Some(pool.clone());
        pool
    };

    // Start browser bridge server if enabled
    #[cfg(feature = "browser")]
    if config.browser.bridge_enabled {
        let mut bridge =
            crate::browser::BrowserBridge::new(export_pool, config.browser.bridge_port);
        let token = bridge.token().to_string();
        match bridge.start().await {
            Ok(port) => {
                let url = format!("http://127.0.0.1:{}", port);
                info!(port = port, "Browser bridge server started");
                {
                    let mut bridge_lock = state.infra.browser_bridge.write().await;
                    *bridge_lock = Some(bridge);
                }
                let mut settings = state.infra.runtime_settings.write().await;
                settings.insert("browser_bridge_url".to_string(), serde_json::json!(url));
                settings.insert("browser_bridge_token".to_string(), serde_json::json!(token));
            }
            Err(e) => {
                warn!("Failed to start browser bridge server: {}", e);
            }
        }
    }

    // Build HTTP router
    let app = build_router(state.clone()).await;

    // Native TLS is loaded before the listener binds, so a bad/missing
    // certificate fails startup without ever exposing a plaintext endpoint.
    let tls_acceptor = if config.security.tls.native_enabled() {
        Some(crate::gateway::tls::load_tls_acceptor(&config.security.tls)?)
    } else {
        None
    };

    // Bind to address
    let addr: SocketAddr = format!("{}:{}", config.host, config.port)
        .parse()
        .map_err(|e| crate::error::ConfigError::InvalidValue {
            key: "gateway.address".to_string(),
            message: format!("Invalid gateway address: {}", e),
        })?;

    let listener = TcpListener::bind(&addr).await.map_err(|e| {
        // The OS error is in the message, not only in `cause`: `ExternalService`
        // displays `source` alone, and a bare "Failed to bind gateway" is what an
        // operator — or a test failure — otherwise gets. "Address already in use"
        // and "permission denied" are the two answers that matter, and they are
        // indistinguishable without this.
        crate::error::SyscityError::ExternalService {
            source: format!("Failed to bind gateway at {}: {}", addr, e),
            cause: Some(Box::new(e)),
        }
    })?;

    if tls_acceptor.is_some() {
        info!("Gateway control plane listening on wss://{}", addr);
    } else {
        info!("Gateway control plane listening on ws://{}", addr);
    }

    // Forward ApprovalRequired events from the tool registry into the Gateway event
    // bus
    {
        let mut approval_rx = state.tools.approval_queue.event_tx.subscribe();
        let event_tx = state.events.tx.clone();
        let shutdown_token = shutdown_token.clone();
        let state_for_channels = state.clone();
        let approval_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_token.cancelled() => {
                        info!("Approval forwarder received shutdown signal, exiting");
                        break;
                    }
                    result = approval_rx.recv() => {
                        let evt = match result {
                            Ok(evt) => evt,
                            Err(_) => break,
                        };
                        // Put the request in front of a remote human. Without
                        // this, a tool call gated on approval from a channel
                        // session waits out its timeout and fails.
                        deliver_approval_to_channel(&state_for_channels, &evt).await;
                        if let Err(e) = event_tx.send(crate::gateway::GatewayEvent::ApprovalRequired {
                            approval_id: evt.approval_id,
                            tool_name: evt.tool_name,
                            requested_by: evt.requested_by,
                            risk_level: evt.risk_level,
                            message: evt.message,
                            session_id: evt.session_id,
                        }) {
                            debug!("No receivers for ApprovalRequired event: {}", e);
                        }
                    }
                }
            }
        });
        state
            .task_registry
            .insert_join("approval_forwarder", approval_handle)
            .await;
    }

    // Deny approvals whose waiter has gone away. `ApprovalQueue::cleanup_stale`
    // existed but had no caller, so an approval that nobody was left waiting on
    // stayed pending forever — visible to the UI, resolvable by nobody. The
    // timeout it enforces is the queue's own (`default_timeout`).
    {
        let queue = state.tools.approval_queue.clone();
        let shutdown_token = shutdown_token.clone();
        let sweeper = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(APPROVAL_SWEEP_INTERVAL);
            loop {
                tokio::select! {
                    _ = shutdown_token.cancelled() => {
                        info!("Approval sweeper received shutdown signal, exiting");
                        break;
                    }
                    _ = ticker.tick() => {
                        let expired = queue.cleanup_stale().await;
                        if expired > 0 {
                            info!("Denied {} stale approval(s)", expired);
                        }
                    }
                }
            }
        });
        state
            .task_registry
            .insert_join("approval_sweeper", sweeper)
            .await;
    }

    // Forward ask_user events from the ask queue into the Gateway event bus.
    //
    // The event bus is the built-in UI's surface; it is not a channel. An
    // agent that stops to ask a question while its human is on WeCom would
    // otherwise stall until the 300 s timeout, because nothing ever put the
    // question in front of them. `deliver_ask_to_channel` closes that gap for
    // sessions that arrived over a messaging channel.
    {
        let mut ask_rx = state.tools.ask_queue.event_tx.subscribe();
        let event_tx = state.events.tx.clone();
        let shutdown_token = shutdown_token.clone();
        let state_for_channels = state.clone();
        let ask_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_token.cancelled() => {
                        info!("Ask forwarder received shutdown signal, exiting");
                        break;
                    }
                    result = ask_rx.recv() => {
                        let evt = match result {
                            Ok(evt) => evt,
                            Err(_) => break,
                        };
                        // Channel delivery first: it is the only surface a
                        // remote human can see, and it must happen even if no
                        // WS client is attached.
                        if let crate::tools::ask_user::AskEvent::Required(ref e) = evt {
                            deliver_ask_to_channel(&state_for_channels, e).await;
                        }
                        // A question resolved elsewhere — the desktop UI, a
                        // timeout, a cancel — must release the chat entry too,
                        // or the person's next ordinary message is swallowed as
                        // an answer to something nobody is waiting on.
                        if let crate::tools::ask_user::AskEvent::Resolved(ref e) = evt {
                            state_for_channels
                                .channels
                                .channel_answers
                                .clear_prompt(&e.ask_id)
                                .await;
                        }
                        let gateway_evt = match evt {
                            crate::tools::ask_user::AskEvent::Required(e) => {
                                crate::gateway::GatewayEvent::AskRequired(e)
                            }
                            crate::tools::ask_user::AskEvent::Resolved(e) => {
                                crate::gateway::GatewayEvent::AskResolved(e)
                            }
                        };
                        if let Err(e) = event_tx.send(gateway_evt) {
                            debug!("No receivers for ask event: {}", e);
                        }
                    }
                }
            }
        });
        state
            .task_registry
            .insert_join("ask_forwarder", ask_handle)
            .await;
    }

    // Start gateway-level self-repair watchdog (60 s interval)
    let repair_handle =
        tokio::spawn(super::watchdog::run_repair_loop(state.clone(), shutdown_token.clone()));
    state
        .task_registry
        .insert_join("repair_loop", repair_handle)
        .await;

    // Start heartbeat runner if enabled
    if config.heartbeat.enabled {
        let runner = crate::heartbeat::HeartbeatRunner::new(state.clone());
        let wake_tx = runner.wake_sender();
        let event_tx = runner.event_tx.clone();
        *state.scheduler.heartbeat_wake_tx.write().await = Some(wake_tx.clone());
        *state.scheduler.heartbeat_event_tx.write().await = Some(event_tx);
        let heartbeat_handle = tokio::spawn(async move {
            runner.start().await;
        });
        state
            .task_registry
            .insert_join("heartbeat", heartbeat_handle)
            .await;
        info!("Heartbeat runner started");

        // Wire heartbeat wake sender into cron scheduler
        if let Some(cron_arc) = state.scheduler.cron_scheduler.read().await.clone() {
            let mut scheduler = cron_arc.lock().await;
            scheduler.set_heartbeat_wake_tx(wake_tx);
            info!("Cron heartbeat wake integration enabled");
        }
    }

    // Start log tail broadcaster for real-time log streaming
    {
        let log_tx = state.events.log_tx.clone();
        let shutdown_token = shutdown_token.clone();
        let log_tail_handle = tokio::spawn(async move {
            let log_path = crate::logs::log_file_path();
            let mut pos: u64 = 0;
            loop {
                tokio::select! {
                    _ = shutdown_token.cancelled() => {
                        info!("Log tail broadcaster received shutdown signal, exiting");
                        break;
                    }
                    _ = tokio::time::sleep(tokio::time::Duration::from_secs(1)) => {
                        if log_path.exists() {
                            match tokio::fs::metadata(&log_path).await {
                                Ok(meta) => {
                                    let new_len = meta.len();
                                    if new_len > pos {
                                        match tokio::fs::File::open(&log_path).await {
                                            Ok(file) => {
                                                let mut reader = tokio::io::BufReader::new(file);
                                                if let Err(e) =
                                                    reader.seek(tokio::io::SeekFrom::Start(pos)).await
                                                {
                                                    tracing::warn!("Log tail seek error: {}", e);
                                                } else {
                                                    let mut lines = reader.lines();
                                                    while let Ok(Some(line)) = lines.next_line().await {
                                                        if let Err(e) = log_tx.send(line) {
                                                            debug!(
                                                                "No receivers for log tail event: {}",
                                                                e
                                                            );
                                                        }
                                                    }
                                                }
                                                pos = new_len;
                                            }
                                            Err(e) => {
                                                tracing::warn!("Log tail open error: {}", e);
                                            }
                                        }
                                    } else if new_len < pos {
                                        // File was truncated/rotated
                                        pos = 0;
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("Log tail metadata error: {}", e);
                                }
                            }
                        }
                    }
                }
            }
        });
        state
            .task_registry
            .insert_join("log_tail", log_tail_handle)
            .await;
        info!("Log tail broadcaster started");
    }

    // Persisted goals are deliberately NOT auto-resumed: a restart must not
    // re-arm autonomous loops without explicit human consent. Suspended
    // goals are listed by `/goal list` and re-armed by `/goal resume <id>`.
    {
        let goal_store = crate::goal::persist::GoalStore::new();
        let persisted = goal_store.load_all().await;
        if !persisted.is_empty() {
            info!(
                "{} persisted goal(s) suspended (not auto-resumed); resume with /goal resume <id>",
                persisted.len()
            );
        }
    }

    // Computer runs are held to the same rule, for the same reason — a desktop
    // run takes real actions on a machine somebody is using, and a restart is
    // not consent. The difference is that an interrupted run is *nearly done*,
    // so the person is told rather than left to discover it: their session
    // gets a line naming the run and the step to continue from, and
    // `computer.runs` is the list behind it.
    {
        let store = crate::computer::run_store::RunStore::for_paths(&state.paths);
        let interrupted: Vec<_> = store
            .load_all()
            .await
            .into_iter()
            .filter(|c| c.is_interrupted())
            .collect();
        if !interrupted.is_empty() {
            info!(
                "{} computer run(s) were interrupted (not auto-resumed); list them with \
                 `computer.runs` and continue with `computer.resume`",
                interrupted.len()
            );
            announce_interrupted_runs(&state, &interrupted).await;
        }

        // A concluded run's file is kept as its trace, so the directory grows
        // by one file per *successful* run forever. Sweep the old conclusions
        // here, at startup, where a filesystem scan costs nothing and where
        // nobody is waiting on it. Resumable files are never touched; see
        // `RunStore::prune_finished`.
        let removed = store
            .prune_finished(std::time::Duration::from_secs(30 * 24 * 3600))
            .await;
        if removed > 0 {
            info!("pruned {removed} concluded computer run record(s) older than 30 days");
        }
    }

    // Run the server until the shutdown token is cancelled.  Axum's
    // graceful-shutdown mechanism drains existing connections after the
    // token fires.  Stuck handles are aborted later by `stop_gateway`
    // (step 12 — abort remaining background tasks) so no separate drain
    // timeout is needed here.
    if let Some(acceptor) = tls_acceptor {
        crate::gateway::tls::serve_tls(listener, app, acceptor, shutdown_token).await?;
    } else {
        let serve = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move { shutdown_token.cancelled().await });
        serve
            .await
            .map_err(|e| crate::error::SyscityError::ExternalService {
                source: "Gateway server error".to_string(),
                cause: Some(Box::new(e)),
            })?;
    }

    Ok(())
}

/// Tell the conversations behind interrupted runs that they were cut off.
///
/// A line in the session rather than only a log line: the log is read by
/// whoever runs the daemon, and the person who asked for the run is the one
/// who has to decide whether to continue it. The message names the run id and
/// the step to continue from, so "续跑" has something to point at.
///
/// Runs started with no session (`computer.run` without `session_id`) have
/// nowhere to put the notice; `computer.runs` is their list, and the startup
/// log names the count.
async fn announce_interrupted_runs(
    state: &Arc<GatewayState>,
    interrupted: &[crate::computer::run_store::Checkpoint],
) {
    let Some(store) = state.agents.store.as_ref() else {
        return;
    };
    for checkpoint in interrupted {
        let Some(session_id) = checkpoint.session_id.as_deref() else {
            continue;
        };
        let text = format!(
            "⏸️ 上次有 1 个桌面任务被中断：「{}」。已完成 {} 步，可从第 {} 步续跑（`computer.resume` \
             run_id = `{}`）。",
            checkpoint.goal,
            checkpoint.completed.len(),
            checkpoint.next_step() + 1,
            checkpoint.run_id
        );
        if let Err(e) = store
            .append_message(&crate::agent::session_store::AppendMessageParams {
                session_id,
                role: "assistant",
                content: &text,
                ..Default::default()
            })
            .await
        {
            warn!(
                "could not tell session {} about interrupted run {}: {}",
                session_id, checkpoint.run_id, e
            );
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::gateway::state_tests::make_test_state;

    async fn state() -> Arc<GatewayState> {
        Arc::new(make_test_state(GatewayConfig::default()).await)
    }

    #[tokio::test]
    async fn build_router_serves_live_endpoint() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let state = state().await;
        let app = build_router(state).await;

        let req = Request::builder().uri("/live").body(Body::empty()).unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["alive"], true);
    }

    #[tokio::test]
    async fn build_router_serves_cloud_login_callback() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let state = state().await;
        let app = build_router(state).await;

        // The cloud OAuth return URL (default cloud.redirect_base) must serve
        // the SPA so its App.tsx can read `#token=` and persist the session.
        let req = Request::builder()
            .uri("/cloud/login/callback")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("<html") || html.contains("Syscity"));
    }

    #[tokio::test]
    async fn build_router_serves_web_ws_route() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let state = state().await;
        let app = build_router(state).await;

        // The /ws route is registered (GET requires an upgrade; a plain GET
        // must be rejected with a non-panicking response).
        let req = Request::builder().uri("/ws").body(Body::empty()).unwrap();
        let response = app.oneshot(req).await.unwrap();
        // A missing upgrade should not produce a 200; any client error is fine.
        assert!(
            response.status().is_client_error() || response.status() == StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn stop_gateway_clean_shutdown() {
        let state = state().await;
        let token = CancellationToken::new();
        let result = stop_gateway(&token, &state).await;
        assert!(result.is_ok(), "stop_gateway should succeed: {:?}", result);
        assert!(token.is_cancelled());
    }

    /// The engine's fire-and-forget writes are not in the registry, so the
    /// drain above cannot see them. Shutdown still has to wait for them: a turn
    /// that is already marked complete in memory is lost if storage closes
    /// under its insert.
    #[tokio::test]
    async fn stop_gateway_waits_for_engine_writes() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let state = state().await;
        let written = Arc::new(AtomicBool::new(false));

        // Longer than the rest of a test shutdown, so the write is still in
        // flight when shutdown would otherwise return.
        let guard = crate::agent::writes::pending().guard();
        let written_task = written.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            drop(guard);
            written_task.store(true, Ordering::SeqCst);
        });

        stop_gateway(&state.shutdown_token, &state).await.unwrap();

        assert!(
            written.load(Ordering::SeqCst),
            "shutdown closed storage while an engine write was still in flight"
        );
    }

    /// A task that is winding down gets to finish what it was writing.
    ///
    /// The token is cancelled at the top of `stop_gateway`, but a task holding
    /// an in-flight write only finishes a moment later. Aborting the instant
    /// the token flips would truncate that write.
    #[tokio::test]
    async fn stop_gateway_drains_tasks_that_are_winding_down() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let state = state().await;
        let wrote = Arc::new(AtomicBool::new(false));
        let shutdown = state.shutdown_token.clone();
        let wrote_task = wrote.clone();
        let handle = tokio::spawn(async move {
            shutdown.cancelled().await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            wrote_task.store(true, Ordering::SeqCst);
        });
        state.task_registry.insert_join("writer", handle).await;

        stop_gateway(&state.shutdown_token, &state).await.unwrap();

        assert!(
            wrote.load(Ordering::SeqCst),
            "the drain must let a task finish the write it is in the middle of"
        );
    }

    /// A task that never notices the shutdown token is aborted, but only after
    /// it has had the window — and either way shutdown returns.
    #[tokio::test]
    async fn stop_gateway_aborts_tasks_that_ignore_the_shutdown_token() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct OnDrop(Arc<AtomicBool>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let state = state().await;
        let finished = Arc::new(AtomicBool::new(false));
        // Held open for the whole test: the task below must stay parked, not
        // finish on its own.
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        let finished_task = finished.clone();
        let handle = tokio::spawn(async move {
            let _dropped = OnDrop(finished_task);
            let _ = rx.await;
        });
        state.task_registry.insert_join("stuck", handle).await;

        let started = tokio::time::Instant::now();
        stop_gateway(&state.shutdown_token, &state).await.unwrap();

        assert!(
            started.elapsed() >= BACKGROUND_DRAIN_TIMEOUT,
            "the task should have been given the drain window before being aborted"
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !finished.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            finished.load(Ordering::SeqCst),
            "a task that ignores shutdown must still be aborted, not left running"
        );
    }

    /// A connection pump is not a unit of work: its peer may never leave, so
    /// shutdown aborts it rather than spending its window waiting.
    #[tokio::test]
    async fn stop_gateway_does_not_wait_on_socket_lifetime_tasks() {
        let state = state().await;
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _ = rx.await;
        });
        state
            .task_registry
            .insert_join("ws:conn:test:recv", handle)
            .await;

        let started = tokio::time::Instant::now();
        stop_gateway(&state.shutdown_token, &state).await.unwrap();

        assert!(
            started.elapsed() < BACKGROUND_DRAIN_TIMEOUT,
            "a socket-lifetime task must not consume the drain window"
        );
        assert!(is_socket_lifetime_task("ws:conn:1:send"));
        assert!(is_socket_lifetime_task("openai:sse:abc"));
        assert!(!is_socket_lifetime_task("hooks:after:x:0"));
    }

    /// The task driving a shutdown is running *this* function, so it can never
    /// be awaited and must not be aborted either: `/restart` reaches its
    /// `process::exit` on the far side of the await.
    #[tokio::test]
    async fn stop_gateway_leaves_the_task_running_it_detached() {
        let state = state().await;
        let state_for_task = state.clone();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            // Let the registry take the handle first, so this task really is
            // one of the tasks shutdown has to decide about.
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop_gateway(&state_for_task.shutdown_token, &state_for_task)
                .await
                .unwrap();
            // Surviving another yield is the assertion: an abort would have
            // landed at one of these await points.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = done_tx.send(());
        });
        state
            .task_registry
            .insert_join("system:restart", task)
            .await;

        timeout(Duration::from_secs(30), done_rx)
            .await
            .expect("shutdown cancelled the task that is running it")
            .expect("the restart task was dropped before it could finish");
    }

    #[tokio::test]
    async fn init_mcp_servers_empty_config_noop() {
        let state = state().await;
        init_mcp_servers(state, &GatewayConfig::default());
    }

    #[tokio::test]
    async fn init_mcp_servers_skips_non_auto_connect() {
        let state = state().await;
        let mut config = GatewayConfig::default();
        let mut server = crate::mcp::McpServerConfig::default();
        server.auto_connect = false;
        config.mcp.servers.insert("ghost".to_string(), server);
        init_mcp_servers(state, &config);
    }

    #[tokio::test]
    async fn register_mcp_tools_without_client_noop() {
        let state = state().await;
        register_mcp_tools(&state, "ghost", &[], 0).await;
        let registry = state.tools.registry.clone();
        assert!(
            !registry
                .list()
                .iter()
                .any(|n| n.starts_with("mcp__ghost__")),
            "no MCP tools should be registered without a connected client"
        );
    }

    /// The store's event sink reaches WS clients as `DelegationTaskUpdated`
    /// carrying the ROOT USER session — that routing is the whole point of
    /// the `parent_session` column, so the forwarder is exercised end to end.
    #[tokio::test]
    async fn delegation_forwarder_publishes_task_updates_with_the_root_session() {
        let (sink_tx, sink_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let store = Arc::new(
            crate::delegation::DelegationTaskStore::new("sqlite::memory:")
                .await
                .expect("store")
                .with_event_sink(sink_tx),
        );
        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel(16);
        let shutdown = CancellationToken::new();

        let forwarder = tokio::spawn(delegation_event_forwarder(
            store.clone(),
            sink_rx,
            event_tx,
            shutdown.clone(),
        ));

        // A depth-2 child whose parent_session names the parent run: the
        // resolution must climb to the parent row's user session.
        store
            .create_task(crate::delegation::NewTask {
                id: "parent",
                root_id: "root",
                parent_id: None,
                depth: 1,
                agent_id: "manager",
                title: "Plan",
                parent_session: Some("user-session"),
            })
            .await
            .unwrap();
        store
            .create_task(crate::delegation::NewTask {
                id: "child",
                root_id: "root",
                parent_id: Some("parent"),
                depth: 2,
                agent_id: "worker",
                title: "Do",
                parent_session: Some("delegation:parent"),
            })
            .await
            .unwrap();

        let event = event_rx.recv().await.expect("first event");
        match event {
            GatewayEvent::DelegationTaskUpdated { session_id, task } => {
                assert_eq!(task.task_id, "parent");
                assert_eq!(session_id, "user-session");
                assert_eq!(task.status, "running");
                assert_eq!(task.duration_ms, None);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let event = event_rx.recv().await.expect("second event");
        match event {
            GatewayEvent::DelegationTaskUpdated { session_id, task } => {
                assert_eq!(task.task_id, "child");
                assert_eq!(
                    session_id, "user-session",
                    "the delegated child resolves to the root user session"
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Terminal status carries the computed duration.
        store.set_status("child", "completed").await.unwrap();
        let event = event_rx.recv().await.expect("third event");
        match event {
            GatewayEvent::DelegationTaskUpdated { task, .. } => {
                assert_eq!(task.status, "completed");
                assert!(task.duration_ms.is_some(), "terminal rows carry a duration");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        shutdown.cancel();
        forwarder.await.expect("forwarder exits on shutdown");
    }
}

// ── stop ─────────────────────────────────────────────────────────────

/// Gracefully shut down the gateway and its subsystems.
pub(crate) async fn stop_gateway(
    shutdown_token: &CancellationToken,
    state: &Arc<GatewayState>,
) -> crate::Result<()> {
    info!("Shutting down Syscity Gateway...");

    // Signal every cancel-aware loop to exit.
    shutdown_token.cancel();

    // 1. Drain the unified message workers.
    // Abort all first (shutdown_token was already cancelled), then await
    // so we don't hang on stuck tasks.
    let message_handles = state
        .task_registry
        .remove_matching_join_or_abort("message:")
        .await;
    for handle in &message_handles {
        handle.abort();
    }
    for handle in message_handles {
        let _ = handle.await;
    }

    // 2. Stop all spawned agents and await their loops.
    {
        let agents = state.agents.agents.read().await;
        for (id, handle) in agents.iter() {
            if let Err(e) = handle.tx.send(crate::gateway::AgentCommand::Shutdown).await {
                warn!("Failed to send shutdown to agent {}: {}", id, e);
            }
        }
    }
    let agent_handles = state
        .task_registry
        .remove_matching_join_or_abort("agent:")
        .await;
    for handle in &agent_handles {
        handle.abort();
    }
    for handle in agent_handles {
        let _ = handle.await;
    }

    // 2b. Abort running goal runners and their event relays ("goal:{id}" /
    // "goal-relay:{id}"). Shutdown must NOT take the cooperative-cancel
    // path: /goal cancel deletes the checkpoint (the user explicitly
    // discards the goal), while shutdown is crash-equivalent — the last
    // round checkpoint survives and the goal shows up as suspended after
    // restart.
    let goal_handles = state
        .task_registry
        .remove_matching_join_or_abort("goal")
        .await;
    for handle in &goal_handles {
        handle.abort();
    }
    for handle in goal_handles {
        let _ = handle.await;
    }

    // 3. Stop configured channels.
    // Abort channel background tasks first so the channel stop() calls do not
    // race with gateway-owned inbound/outbound bridges.
    let channel_handles = state
        .task_registry
        .remove_matching_join_or_abort("channel:")
        .await;
    for handle in channel_handles {
        handle.abort();
    }
    let channel_refs: Vec<Arc<dyn crate::channels::Channel>> = {
        let channels = state.channels.channels.read().await;
        channels.values().cloned().collect()
    };
    for channel in channel_refs {
        let name = channel.name().to_string();
        if let Err(e) = channel.stop().await {
            warn!("Failed to stop channel '{}': {}", name, e);
        } else {
            info!("Channel '{}' stopped", name);
        }
    }

    // 4. ACP shutdown.
    if let Err(e) = state.agents.acp.shutdown().await {
        warn!("Failed to shut down ACP control plane: {}", e);
    } else {
        info!("ACP control plane shut down");
    }

    // 5. Cron scheduler.
    if let Some(cron_arc) = state.scheduler.cron_scheduler.read().await.clone() {
        let mut scheduler = cron_arc.lock().await;
        if let Err(e) = scheduler.shutdown().await {
            warn!("Failed to shutdown cron scheduler: {}", e);
        } else {
            info!("Cron scheduler stopped");
        }
    }

    // 6. Dream scheduler.
    if let Some(mut scheduler) = state.memory.dream_scheduler.write().await.take() {
        scheduler.stop().await;
        if let Some(handle) = state
            .task_registry
            .remove_join_or_abort("dream_scheduler")
            .await
        {
            match timeout(Duration::from_secs(5), handle).await {
                Ok(_) => info!("Dream scheduler stopped"),
                Err(_) => warn!("Dream scheduler did not stop within timeout"),
            }
        } else {
            info!("Dream scheduler stopped");
        }
    }

    // 7. Standing orders manager.
    if let Some(mut manager) = state.memory.standing_order_manager.write().await.take() {
        manager.stop().await;
        info!("Standing orders manager stopped");
    }

    // 8. Disconnect MCP servers.
    let mcp_servers = state.tools.mcp_manager.list_servers().await;
    for server_id in mcp_servers {
        if let Err(e) = state.tools.mcp_manager.disconnect(&server_id).await {
            warn!("Failed to disconnect MCP server '{}': {}", server_id, e);
        }
    }

    // 9. Hot reload.
    if let Some(hot_reload) = state.infra.hot_reload.read().await.clone() {
        if let Err(e) = hot_reload.stop().await {
            warn!("Failed to stop hot reload manager: {}", e);
        }
    }

    // 10. Task scheduler.
    if let Some(ts_arc) = state.scheduler.task_scheduler.read().await.clone() {
        let mut scheduler = ts_arc.lock().await;
        if let Err(e) = scheduler.stop().await {
            warn!("Failed to stop task scheduler: {}", e);
        }
    }

    // 11. Browser bridge / pool.
    #[cfg(feature = "browser")]
    {
        let mut bridge_lock = state.infra.browser_bridge.write().await;
        if let Some(bridge) = bridge_lock.take() {
            bridge.shutdown().await;
            info!("Browser pool shut down");
        }
    }

    // 12. Stop what is left in the registry (includes followup timers now that
    //     they live in the unified registry).
    //
    //     Two kinds of task are still here. A writer with a short life left —
    //     a hook running, an audit row being inserted, a retention sweep
    //     mid-delete — has already seen `shutdown_token.cancel()` at the top of
    //     this function, so give it a bounded window to land that write rather
    //     than cutting it off at its next await point. A task whose lifetime is
    //     a client's socket ends when the peer goes away, which is not
    //     something shutdown can wait for; waiting on those would only ever
    //     burn the whole window and then report a healthy connection as a
    //     straggler, so they are aborted outright.
    let current_task = tokio::task::try_id();
    let mut draining: Vec<(String, JoinHandle<()>)> = Vec::new();
    let mut aborted: Vec<String> = Vec::new();
    for (name, task) in state.task_registry.take_all().await {
        let handle = match task {
            Task::Join(handle) => handle,
            Task::Abort(handle) => {
                handle.abort();
                aborted.push(name);
                continue;
            }
        };
        if Some(handle.id()) == current_task {
            // A restart task *is* the caller of this function: it cannot
            // finish while these lines run, and aborting it would cancel the
            // very future that reaches its `process::exit`. Leave it detached
            // to unwind on its own.
            info!("Shutdown is running inside task '{}'; leaving it detached", name);
        } else if is_socket_lifetime_task(&name) {
            handle.abort();
            aborted.push(name);
        } else {
            draining.push((name, handle));
        }
    }

    if !aborted.is_empty() {
        // Handle-only entries cannot be awaited by design, and a socket task
        // cannot be waited for; both are aborted outright.
        debug!("Aborted {} task(s) at shutdown: {}", aborted.len(), aborted.join(", "));
    }

    let drain = futures::future::join_all(draining.iter_mut().map(|(_, handle)| handle));
    match timeout(BACKGROUND_DRAIN_TIMEOUT, drain).await {
        Ok(results) => {
            for (result, (name, _)) in results.iter().zip(&draining) {
                if let Err(e) = result {
                    if e.is_panic() {
                        warn!("Background task '{}' panicked during shutdown: {}", name, e);
                    }
                }
            }
            info!("Drained {} background task(s)", draining.len());
        }
        Err(_) => {
            // A task that ignores the shutdown token, or is stuck somewhere
            // cancellation cannot reach, must not hold the process open.
            let mut stuck = Vec::new();
            for (name, handle) in &draining {
                if !handle.is_finished() {
                    handle.abort();
                    stuck.push(name.as_str());
                }
            }
            if stuck.is_empty() {
                // The window closed on the same poll that finished the last
                // task; nothing was actually cut short.
                info!("Drained {} background task(s)", draining.len());
            } else {
                warn!(
                    "{} background task(s) did not stop within {:?} and were aborted: {}",
                    stuck.len(),
                    BACKGROUND_DRAIN_TIMEOUT,
                    stuck.join(", ")
                );
            }
        }
    }

    // 13. Plugin manager shutdown.
    if let Err(e) = state.infra.plugin_manager.shutdown().await {
        warn!("Failed to shutdown plugin manager: {}", e);
    }

    // 13b. Writes the engine still owes the database.
    //
    //      Turn, thread, sample and session-row persistence runs on
    //      fire-and-forget tasks (`agent::writes`), so the registry drain above
    //      cannot see them — they are not in it by design, since those tasks
    //      must finish rather than be cancelled. Closing the pool under them
    //      loses a turn that the in-memory state already calls complete.
    if !crate::agent::writes::pending()
        .wait_idle(PENDING_WRITES_TIMEOUT)
        .await
    {
        warn!(
            "{} engine write(s) still in flight after {:?}; closing storage anyway",
            crate::agent::writes::pending().in_flight(),
            PENDING_WRITES_TIMEOUT
        );
    }

    // 14. Flush durable state, rather than leaving it to process exit — the
    //     `/restart` path ends in `std::process::exit`, which runs no
    //     destructors at all.
    //
    //     This is why the close comes after the drain and not before:
    //     `SqlitePool::close()` waits for every checked-out connection to be
    //     returned, so closing while a tracked task is still mid-query blocks
    //     here instead of flushing.
    match timeout(STORAGE_CLOSE_TIMEOUT, state.infra.storage.read().await.close()).await {
        Ok(Ok(())) => info!("Storage flushed and closed"),
        Ok(Err(e)) => warn!("Failed to close storage at shutdown: {}", e),
        Err(_) => warn!("Storage did not close within {:?}", STORAGE_CLOSE_TIMEOUT),
    }

    info!("Gateway shutdown complete");
    Ok(())
}

/// Tasks whose lifetime is a client's socket rather than a unit of work.
///
/// The registry holds tasks for the gateway's own loops and for per-connection
/// pumps alike, but only the former can be waited for: a socket task ends when
/// its peer goes away, so [`stop_gateway`] aborts these instead of spending its
/// drain window on them.
fn is_socket_lifetime_task(name: &str) -> bool {
    name.starts_with("ws:") || name.starts_with("openai:sse:")
}

/// How long shutdown waits for the engine's fire-and-forget writes.
///
/// They are ordinary SQLite inserts on the shared pool, so seconds is generous;
/// the bound exists so a stuck writer cannot hold the process open.
const PENDING_WRITES_TIMEOUT: Duration = Duration::from_secs(5);

/// How often stale approvals are denied.
///
/// The approval queue's own `default_timeout` decides what "stale" means; this
/// is only how promptly the sweep notices.
const APPROVAL_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// How long [`stop_gateway`] waits for the tasks left in the registry to finish
/// what they were writing before aborting them.
#[cfg(not(test))]
const BACKGROUND_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(test)]
const BACKGROUND_DRAIN_TIMEOUT: Duration = Duration::from_millis(1000);

/// How long [`stop_gateway`] waits for the storage backend to release its
/// connection pool.
const STORAGE_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

// ── build_router ─────────────────────────────────────────────────────

/// Build the HTTP router.
pub(crate) async fn build_router(state: Arc<GatewayState>) -> Router {
    // Public tier: Webhooks (no authentication, signature verification per-channel)
    let public_router = super::webhooks::create_webhook_router(state.clone());

    // (Local OAuth login/logout was removed — the UI authenticates via the
    // Syscity Cloud OAuth flow instead; the auth_router is now empty.)

    // Admin tier: Essential APIs (not deprecated)
    let essential_public_router = Router::new()
        .route("/health", get(super::health_handler))
        .route("/ready", get(super::ready_handler))
        .route("/live", get(super::live_handler))
        .route("/metrics", get(super::metrics_handler))
        .route("/api/v1/artifacts/*path", get(super::artifact_handler))
        // Provider OAuth callback. A browser is redirected here by the
        // provider's server, so it can carry no token; the `state` we issued
        // authenticates it (single-use, bound to a pending flow, rejected
        // otherwise). Same tier as the other routes above: rate limiting and
        // security headers, no token middleware. See
        // `handlers::provider_oauth`.
        .route(
            crate::model_router::provider_oauth::CALLBACK_PATH,
            get(super::handlers::provider_oauth::callback_handler),
        );

    // Authenticated essential APIs (auth required)
    let essential_auth_router = Router::new()
        .route("/v1/chat/completions", post(super::openai_chat_completions_handler))
        .route("/v1/models", get(super::openai_list_models_handler))
        // The credential exchange the WS protocol needs: a browser cannot set
        // headers on a WebSocket upgrade, so without this the token would have
        // to travel in the upgrade URL. See `handlers/ws_ticket.rs`.
        .route("/api/v1/ws-ticket", post(super::handlers::ws_ticket::ws_ticket_handler))
        // (Everything else in the former admin tier — models, reload, channels,
        // device pairing, providers, plugins, cron, skills — is WS-only now,
        // driven by the admin WS methods in ws/admin_ws.rs.)
        .layer(from_fn_with_state(state.clone(), super::middleware::auth_middleware));

    let essential_router = essential_public_router.merge(essential_auth_router);

    // Apply remaining middleware layers to essential routes
    let admin_router = essential_router
        .layer(from_fn_with_state(state.clone(), super::middleware::rate_limit_middleware))
        .layer(from_fn_with_state(state.clone(), super::middleware::tailscale_auth_middleware))
        .layer(from_fn_with_state(
            state.clone(),
            super::middleware::trusted_proxy_auth_middleware,
        ))
        .layer(from_fn(super::middleware::security_headers_middleware))
        .with_state(state.clone());

    // WebSocket sub-router with mandatory auth validation middleware
    let ws_router = Router::new()
        .route("/ws", get(super::ws::ws_handler))
        .layer(from_fn_with_state(state.clone(), super::ws::ws_auth_middleware))
        .with_state(state.clone());

    // Build CORS layer from config
    let cors_layer = {
        let config = state.config.read().await;
        if config.security.cors.enabled {
            let mut cors = CorsLayer::new();
            if config.security.cors.allow_credentials {
                cors = cors.allow_credentials(true);
            }
            // A wildcard is `Any`, never a mirror of the request's own Origin.
            // Mirroring is the dangerous reading of "allow anything": it pairs
            // with `allow_credentials` and tells the browser that *any* site
            // may make credentialed calls. Wildcard + credentials is refused at
            // startup (`validate_auth_config`), so the two never meet here.
            for origin in &config.security.cors.allowed_origins {
                if origin == "*" {
                    cors = cors.allow_origin(tower_http::cors::Any);
                } else if let Ok(header_value) = origin.parse() {
                    cors = cors.allow_origin([header_value]);
                }
            }
            let methods: Vec<_> = config
                .security
                .cors
                .allowed_methods
                .iter()
                .filter_map(|m| m.parse().ok())
                .collect();
            if !methods.is_empty() {
                cors = cors.allow_methods(methods);
            }
            let headers: Vec<_> = config
                .security
                .cors
                .allowed_headers
                .iter()
                .filter_map(|h| h.parse().ok())
                .collect();
            if !headers.is_empty() {
                cors = cors.allow_headers(headers);
            }
            cors.max_age(std::time::Duration::from_secs(config.security.cors.max_age_secs as u64))
        } else {
            CorsLayer::new()
        }
    };

    // SPA frontend routes (serve built React app from embedded assets)
    let frontend_router = Router::new()
        .route("/", get(super::web_terminal_html_handler))
        // The same document under its own name. The PWA's precache manifest
        // lists `index.html` (it comes from the web build's glob), so without
        // this route Workbox fetches /index.html, gets a 404, and refuses to
        // install the service worker — `bad-precaching-response`. It is also
        // what a browser asks for when someone opens the UI at /index.html.
        .route("/index.html", get(super::web_terminal_html_handler))
        .route("/favicon.ico", get(super::favicon_handler))
        // Cloud OAuth return URL (default `cloud.redirect_base`): serves the
        // SPA, whose App.tsx reads `#token=` here and persists it over WS
        // (`cloud.token`). Asset URLs are rewritten to absolute because the
        // route is nested (see cloud_login_callback_html_handler).
        .route(
            "/cloud/login/callback",
            get(super::cloud_login_callback_html_handler),
        )
        .route("/syscity.png", get(super::syscity_png_handler))
        .route("/manifest.webmanifest", get(super::manifest_handler))
        .route("/registerSW.js", get(super::register_sw_handler))
        .route("/sw.js", get(super::sw_js_handler))
        .route("/assets/*path", get(super::asset_handler))
        // Any other single-segment file the build emits at the root — today the
        // PWA icons (favicon-16/32/64.png, apple-touch-icon.png). Enumerating
        // them one route at a time is what kept breaking: the service worker's
        // precache manifest lists every root file (the web build's glob), and
        // **one** 404 fails its install with `bad-precaching-response`, so a new
        // icon silently took the whole PWA down. Static routes above still win;
        // this only catches what nothing else claims, and still 404s a miss.
        .route("/:file", get(super::asset_handler));

    // Cloud session endpoints (feature `cloud`). Public tier: these are how
    // the web SPA logs into Syscity Cloud and persists the session token.
    #[cfg(feature = "cloud")]
    let cloud_router = Router::new()
        .route("/api/v1/login", get(super::handlers::cloud::login_handler))
        .with_state(state.clone());

    // Public engine status is now exposed via the WS `status.get` method
    // (ws/admin_ws.rs) — the REST endpoint was removed.

    // Merge all routers and apply global CORS
    let app = frontend_router
        .merge(public_router)
        .merge(admin_router)
        .merge(ws_router);

    #[cfg(feature = "cloud")]
    let app = app.merge(cloud_router);

    // Every request body is bounded. Only two routes accept one
    // (`/v1/chat/completions` and the webhooks), and neither has a legitimate
    // body anywhere near this size — while an unbounded body on an
    // unauthenticated route is a free way to consume memory.
    app.layer(axum::extract::DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(cors_layer)
        // Outermost: a plaintext request behind a TLS proxy is refused before
        // auth, rate limiting or any handler sees it.
        .layer(from_fn_with_state(
            state.clone(),
            super::middleware::require_tls_middleware,
        ))
}

/// Largest accepted HTTP request body (10 MiB). Generous for an OpenAI-style
/// chat request; far below anything that would matter as a memory attack.
const MAX_REQUEST_BODY_BYTES: usize = 10 * 1024 * 1024;

// ── Helpers ──────────────────────────────────────────────────────────

/// Spawn an agent and track its task handle.
async fn spawn_agent_in_lifecycle(
    state: Arc<GatewayState>,
    id: String,
    config: AgentConfig,
) -> crate::Result<()> {
    spawn_agent_inner(state, id, config).await?;
    Ok(())
}

/// Run the quality gate check during startup.
///
/// Creates a temporary eval agent, runs all configured suites, and evaluates
/// criteria. If the gate fails, the error message includes details of which
/// criteria did not pass. Gate `shutdown_on_failure` determines whether this
/// error is fatal (blocking startup) or just a warning.
async fn run_quality_gate_check(
    state: Arc<GatewayState>,
    config: &GatewayConfig,
) -> crate::Result<()> {
    info!("═══ Quality Gate: {} ═══", config.quality_gate.name);

    // 1. Resolve provider from config
    let provider_type = config.model_provider.clone();
    let api_key = match config.providers.get(&provider_type) {
        Some(p) => {
            let key = p.effective_key(Some(&state.secrets)).await;
            if key.is_empty() {
                None
            } else {
                Some(key)
            }
        }
        None => None,
    }
    .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
    .or_else(|| std::env::var("OPENAI_API_KEY").ok());

    let base_url = config
        .providers
        .get(&provider_type)
        .and_then(|p| p.base_url.clone())
        .or_else(|| std::env::var("SYSCITY_BASE_URL").ok());

    let model = Some(config.model.clone());

    let provider = crate::providers::resolver::resolve_provider(
        &provider_type,
        api_key,
        base_url,
        model.clone(),
        None,
    )
    .map_err(|e| {
        crate::error::SyscityError::Validation(format!(
            "Quality gate: failed to create provider '{}': {}",
            provider_type, e
        ))
    })?;

    // 2. Create eval tool registry
    let tool_registry = Arc::new(create_eval_tool_registry(None));

    // 3. Create a temporary agent for eval
    let agent_config = config.default_agent.clone();
    let agent = Arc::new(
        crate::agent::Agent::new(agent_config, provider.clone(), tool_registry.clone())
            .with_paths(state.paths.clone()),
    );

    // 4. Create critic (if needed for criteria)
    let mut critic = crate::agent::reflection::critic::Critic::new(provider);
    if let Some(ref model_name) = model {
        critic = critic.with_model(model_name.clone());
    }

    // 5. Build harness and gate.
    // The harness carries a LayeredScorer (§三 人工复核) so every trial routed
    // through the daemon gate persists a human-review case on low-confidence /
    // conflict signals, honoring `eval.human_review.sampling_rate`. The critic
    // is consumed by the harness; the scorer only calls `route_scored`, so it
    // is built with no internal critic.
    let evals_dir = crate::eval::loader::default_evals_dir();
    let harness = crate::eval::harness::EvalHarness::new(agent.clone(), Some(critic)).with_scorer(
        crate::eval::LayeredScorer::new(None, crate::eval::ScorerConfig::default())
            .with_review_store(crate::eval::HumanReviewStore::new(&evals_dir))
            .with_sampling_rate(config.eval.human_review.sampling_rate),
    );

    let gate = match crate::gateway::quality_gate::QualityGate::from_config(
        &config.quality_gate,
        harness,
        evals_dir,
        state.paths.clone(),
    ) {
        Some(g) => g,
        None => {
            info!("Quality gate not configured — skipping");
            return Ok(());
        }
    };
    let gate = gate.with_badcase_governance(crate::eval::recycle::BadcaseGovernance::from_config(
        &config.eval.badcase_governance,
    ));
    // Attach the runtime stores backing the compression gate and the shadow
    // gate's online replay (§十二 ⑧ / §09). `None` stores leave them inert.
    let gate = gate
        .with_stores(state.infra.pending_badcase_store.clone(), state.infra.sample_store.clone());

    // 6. Run the gate (returns result + release decision). Dispatch by level so
    // a configured ShadowTraffic gate actually replays its sampled turns; the
    // offline half is the same `check()` under both levels.
    let result = gate.check_with_level().await;
    let decision = crate::gateway::quality_gate::ReleaseSignals::from_gate_result(&result)
        .decide(config.quality_gate.min_tool_call_success_rate);

    // 7. Print results
    let decision_label = match &decision {
        crate::gateway::quality_gate::ReleaseDecision::Proceed => "PROCEED",
        crate::gateway::quality_gate::ReleaseDecision::Rollback => "ROLLBACK",
    };
    info!("{}", result);
    info!("Release decision: {}", decision_label);

    // 8. Cleanup
    agent.shutdown().await?;

    match decision {
        crate::gateway::quality_gate::ReleaseDecision::Proceed => {
            info!("✅ Quality gate passed — proceeding with startup");
            Ok(())
        }
        crate::gateway::quality_gate::ReleaseDecision::Rollback => {
            let err = crate::error::SyscityError::Validation(
                "Quality gate ROLLBACK — blocking startup".into(),
            );
            if config.quality_gate.shutdown_on_failure {
                Err(err)
            } else {
                warn!("{} (shutdown_on_failure disabled, continuing)", err);
                Ok(())
            }
        }
    }
}

/// Create a minimal tool registry for quality gate eval.
fn create_eval_tool_registry(
    acp: Option<Arc<crate::acp::AcpControlPlane>>,
) -> crate::tools::ToolRegistry {
    let mut registry = crate::tools::ToolRegistry::new();
    registry.register(Box::new(crate::tools::shell::ShellTool::new()));
    registry.register(Box::new(crate::tools::file::FileReadTool::new()));
    registry.register(Box::new(crate::tools::file::FileWriteTool::new()));
    registry.register(Box::new(crate::tools::file::FileEditTool::new()));
    registry.register(Box::new(crate::tools::grep::GrepTool::new()));
    registry.register(Box::new(crate::tools::file::GlobTool::new()));
    registry.register(Box::new(crate::tools::web::WebSearchTool::new()));
    registry.register(Box::new(crate::tools::web::WebFetchTool::new()));
    registry.register(Box::new(crate::tools::todo_tool::TodoTool::new()));
    registry.register(Box::new(crate::tools::time::TimeTool::new()));
    if let Some(acp) = acp {
        registry.register(Box::new(crate::tools::AcpSpawnTool::new(acp.clone(), None)));
        registry.register(Box::new(crate::tools::AcpSessionTool::new(acp.clone())));
        registry.register(Box::new(crate::tools::SessionsSendTool::new(acp)));
    }
    registry
}

/// Register the discovered tools of a connected MCP server into the agent
/// tool registry (`mcp__{server_id}__{tool}`). Shared by the boot-time
/// auto-connect and runtime add/connect paths so tools become available to
/// agents immediately.
pub(crate) async fn register_mcp_tools(
    state: &Arc<GatewayState>,
    server_id: &str,
    tools: &[crate::mcp::McpToolDefinition],
    max_tools_config: usize,
) {
    let max_tools = if max_tools_config == 0 {
        tools.len()
    } else {
        max_tools_config.min(tools.len())
    };

    if let Some(client_arc) = state.tools.mcp_manager.get_client(server_id).await {
        for tool in tools.iter().take(max_tools) {
            let wrapper = Arc::new(McpToolWrapper::new(client_arc.clone(), server_id, tool));
            state.tools.registry.register_dynamic(wrapper);
            debug!("  Registered MCP tool: mcp__{}__{}", server_id, tool.name);
        }
    }
}

/// Auto-connect MCP servers from config and register their tools.
///
/// Runs all connections concurrently in the background so they never block
/// the HTTP listener from starting.
pub(crate) fn init_mcp_servers(state: Arc<GatewayState>, config: &GatewayConfig) {
    let servers = &config.mcp.servers;
    if servers.is_empty() {
        debug!("No MCP servers configured");
        return;
    }

    info!("Auto-connecting {} configured MCP server(s) (background)…", servers.len());

    for (server_id, server_config) in servers {
        if !server_config.auto_connect {
            info!("MCP server '{}' has auto_connect=false, skipping", server_id);
            continue;
        }

        let bg_state = state.clone();
        let sid = server_id.clone();
        let cfg = server_config.clone();
        tokio::spawn(async move {
            match bg_state.tools.mcp_manager.connect(&sid, cfg.clone()).await {
                Ok(tools) => {
                    info!("✅ MCP server '{}' connected: {} tool(s) discovered", sid, tools.len());
                    register_mcp_tools(&bg_state, &sid, &tools, cfg.max_tools).await;
                }
                Err(e) => {
                    warn!("Failed to connect MCP server '{}': {}", sid, e);
                }
            }
        });
    }
}
