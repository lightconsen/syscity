//! Gateway Control Plane
//!
//! The Gateway is the control plane for Syscity, managing:
//! - Multi-channel message routing (WhatsApp, Telegram, Feishu, etc.)
//! - Session management and routing to agents
//! - Agent spawning and lifecycle management
//! - WebSocket/HTTP API for channel adapters
//! - Authentication and security policies
// INVARIANTS-NONE: boot wiring only; runtime guarantees are owned by the subsystems it wires (tasks go through TaskRegistry).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use tokio::io::{AsyncBufReadExt, AsyncSeekExt};
use tokio::sync::{broadcast, mpsc, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::channels::ChannelAcpBridge;
use crate::hooks::ShellHookBridge;

pub mod auth;
pub mod channel_answers;
pub mod command_provider;
pub mod commands;
pub mod config;
pub mod contract_export;
pub mod handlers;
pub mod hooks;
pub mod init;
pub mod middleware;
pub mod protocol;
pub mod quality_gate;
pub mod shadow_replay;
pub use quality_gate::{ReleaseDecision, ReleaseSignals, ShadowReport};
pub mod prompt_queue;
pub mod rate_limit;
pub mod send_policy;
pub mod session_export;
pub mod state;
pub use config::*;
pub use state::*;

pub mod task_registry;
pub use task_registry::*;
pub mod tls;

pub mod acp_ext;
pub use acp_ext::*;
pub mod agent_spawn;
pub mod apply_config;
pub(crate) use agent_spawn::{create_default_tool_registry, spawn_agent_inner};
pub mod dispatch;
pub mod feedback;
pub use feedback::*;
pub(crate) mod goal_spawn;
pub mod hot_reload;
pub mod lifecycle;
pub mod runtime;
pub use runtime::*;
pub mod types;
pub use types::*;
pub mod watchdog;
pub use watchdog::{RepairRecord, RepairState};
pub mod webhooks;
pub mod ws;

/// Bearer-token verification for the webhook channels that use one (Teams,
/// Google Chat). Gated on those features so a build without them carries
/// neither the module nor its JOSE dependency.
#[cfg(any(feature = "teams", feature = "googlechat"))]
pub mod jwt_verify;
use handlers::*;

// Configuration types live in `gateway::config` (re-exported above).

/// Derive the runtime config for the built-in `default` agent from the
/// persisted `default_agent` config by appending the agent-identity block to
/// its system prompt. Used both at startup spawn and when pushing live
/// `default_agent.*` updates so the running agent keeps its identity context.
pub(crate) fn augment_default_agent_config(
    base: &crate::agent::AgentConfig,
    paths: &crate::dirs::SyscityPaths,
) -> crate::agent::AgentConfig {
    let mut config = base.clone();
    let default_agent_dir = paths.agents_dir().join("default");
    config.system_prompt = format!(
        "{}\n\n## Agent Identity\n\nYour agent ID is: `default`\nYour agent directory is: \
         `{}`\nYou may edit files in your agent directory (including HEARTBEAT.md) to manage your \
         personality and periodic tasks when explicitly asked by the user.",
        config.system_prompt,
        default_agent_dir.display()
    );
    config
}

impl GatewayState {
    /// Centralized access check for incoming messages.
    ///
    /// Returns `Ok(())` if the message is allowed, or `Err(reason)` if it
    /// should be dropped.
    pub async fn check_incoming_access(
        &self,
        channel: &str,
        user_id: &str,
        content: &str,
        mention: &crate::channels::MentionState,
    ) -> Result<(), String> {
        use crate::security::runtime_audit::AuditEventType;

        let channel_config = {
            let config = self.config.read().await;
            config.channels.get(channel).cloned()
        };

        if let Some(ref ch_cfg) = channel_config {
            // 1. Blocklist check
            if ch_cfg.is_blocked(user_id) {
                let reason = format!("User {} is blocked on channel {}", user_id, channel);
                self.auth
                    .audit_log
                    .log(AuditEventType::AccessCheck, user_id, channel, false, &reason, None)
                    .await;
                return Err(reason);
            }

            // 2. DM Policy check
            use crate::security::pairing::DmPolicy;
            match ch_cfg.dm_policy {
                DmPolicy::Open => {}
                DmPolicy::Pairing => {
                    if !self
                        .auth
                        .pairing_store
                        .is_authorized(channel, user_id)
                        .await
                    {
                        // Create pairing request silently and drop message
                        let _ = self
                            .auth
                            .pairing_store
                            .request_access(channel, user_id, None)
                            .await;
                        let reason = format!(
                            "User {} not authorized on channel {} (pairing required)",
                            user_id, channel
                        );
                        self.auth
                            .audit_log
                            .log(
                                AuditEventType::PairingRequest,
                                user_id,
                                channel,
                                false,
                                &reason,
                                None,
                            )
                            .await;
                        return Err(reason);
                    }
                }
                DmPolicy::Allowlist => {
                    if !ch_cfg.is_in_allowlist(user_id)
                        && !self
                            .auth
                            .pairing_store
                            .is_authorized(channel, user_id)
                            .await
                    {
                        let reason =
                            format!("User {} not in allowlist for channel {}", user_id, channel);
                        self.auth
                            .audit_log
                            .log(
                                AuditEventType::AccessCheck,
                                user_id,
                                channel,
                                false,
                                &reason,
                                None,
                            )
                            .await;
                        return Err(reason);
                    }
                }
            }

            // 3. Mention gating (require_mention + MentionGate)
            if !mention.should_process(ch_cfg.require_mention) {
                let reason = format!(
                    "Message from {} on channel {} ignored (mention required in groups)",
                    user_id, channel
                );
                self.auth
                    .audit_log
                    .log(AuditEventType::AccessCheck, user_id, channel, false, &reason, None)
                    .await;
                return Err(reason);
            }

            // 3b. MentionGate policy check
            if matches!(mention, crate::channels::MentionState::Mentioned) {
                let mention_allowed = self.auth.mention_gate.check(channel, "*").await;
                if !mention_allowed {
                    let reason = format!(
                        "Mention gate blocked message on channel {} (policy: {})",
                        channel,
                        self.auth.mention_gate.policy().await
                    );
                    self.auth
                        .audit_log
                        .log(AuditEventType::AccessCheck, user_id, channel, false, &reason, None)
                        .await;
                    return Err(reason);
                }
            }
        }

        // 4. Command gate check
        let decision = self.auth.command_gate.check(user_id, content);
        if !decision.is_allowed() {
            let reason = match decision {
                crate::tools::command_gate::AccessDecision::Denied { reason, .. } => reason,
                _ => "Unknown denial reason".to_string(),
            };
            let msg = format!("Command gate denied for user {}: {}", user_id, reason);
            self.auth
                .audit_log
                .log(
                    AuditEventType::CommandGate,
                    user_id,
                    channel,
                    false,
                    &msg,
                    Some(serde_json::json!({"reason": reason})),
                )
                .await;
            return Err(msg);
        }

        // Log successful access
        self.auth
            .audit_log
            .log(AuditEventType::AccessCheck, user_id, channel, true, "Access allowed", None)
            .await;

        Ok(())
    }
}

// Runtime types (`BufferedMessage`, `AgentHandle`, `AgentCommand`,
// `AgentQuery`, `GatewayEvent`, `AgentStatus`) live in `gateway::runtime` and
// are re-exported via `pub use runtime::*;` above.

// Repair tracking (`RepairRecord`, `RepairState`) and the watchdog/repair
// loops moved to `gateway::watchdog`. WS/REST request DTOs (`WsQuery`,
// `SwitchModelRequest`, `SendMessageRequest`, etc.) live in `gateway::types`
// and are re-exported via `pub use types::*;` above.

/// Gateway control plane
pub struct Gateway {
    pub(crate) state: Arc<GatewayState>,
    pub(crate) shutdown_token: CancellationToken,
}

/// Optional wiring supplied at construction time (mobile).
///
/// All fields default to `None`; desktop builds never set them, so the
/// desktop code path is byte-for-byte unchanged.
#[derive(Default)]
pub struct GatewayOptions {
    /// Native device bridge (camera/geolocation/notifications/SAF/adb).
    ///
    /// Only constructed on mobile; `None` on desktop keeps every `device_*`
    /// tool and `device.*` WS method unavailable.
    pub device_bridge: Option<Arc<dyn crate::device::DeviceBridge>>,
    /// Explicit path to the CC-compatible `hooks.json` shell-hooks file.
    ///
    /// When `None`, the bridge falls back to a `hooks.json` sibling of the
    /// config file, then to `~/.syscity/hooks.json`.
    pub hooks_file: Option<PathBuf>,
    /// Explicit on-disk layout root for this gateway instance.
    ///
    /// When `None`, the gateway derives it from `SYSCITY_HOME` (or
    /// `<home>/.syscity`), exactly as before. Tests and multi-instance hosts
    /// can supply an arbitrary root so no code path touches the real
    /// `~/.syscity`.
    pub paths: Option<Arc<crate::dirs::SyscityPaths>>,
}

impl Gateway {
    /// Create a new gateway instance (desktop default wiring).
    pub async fn new(config: GatewayConfig, config_path: Option<PathBuf>) -> crate::Result<Self> {
        Self::with_options(config, config_path, GatewayOptions::default()).await
    }

    /// Create a new gateway instance with explicit mobile wiring.
    pub async fn with_options(
        mut config: GatewayConfig,
        config_path: Option<PathBuf>,
        options: GatewayOptions,
    ) -> crate::Result<Self> {
        let device_bridge = options.device_bridge;
        let (event_tx, _) = broadcast::channel(1000);
        let (log_tx, _) = broadcast::channel(1000);
        let (inbound_entry_tx, inbound_entry_rx) =
            mpsc::channel::<crate::channels::IncomingMessage>(1000);
        let (routed_tx, routed_rx) = mpsc::channel(1000);
        // Refusals found on the debounced path have no caller holding the
        // outcome; the pipeline hands them here and the reply worker answers.
        let (denied_tx, denied_rx) = mpsc::channel::<crate::inbound::DeniedMessage>(256);
        let shutdown_token = CancellationToken::new();

        // Explicit layout root for this instance. Supplied via options (tests /
        // multi-instance hosts) or derived from `SYSCITY_HOME` / the default
        // home — the latter is byte-for-byte the historical behaviour.
        let paths = options
            .paths
            .clone()
            .unwrap_or_else(|| Arc::new(crate::dirs::SyscityPaths::from_env()));
        // Publish it as the process default so legacy free-function call sites
        // (outside the gateway) observe the same root. Installing twice is
        // harmless as long as the roots agree; a divergent second install keeps
        // the first and is only logged.
        if let Err(existing) = crate::dirs::set_default_paths(paths.clone()) {
            if existing.root() != paths.root() {
                debug!(
                    existing = ?existing.root(),
                    requested = ?paths.root(),
                    "process-default Syscity root already set to a different path; \
                     keeping the first"
                );
            }
        }

        // Secret-store instance handle — owns the master key, file-store root,
        // and shared memory backend for this gateway instance. Constructed once
        // here and threaded through the runtime (state, MCP, cloud, router).
        // Its root follows the injected layout root so the two never diverge.
        let secrets = Arc::new(crate::secrets::SecretStoreHandle::new_at_root(paths.secrets_dir()));

        // One-time migration of the legacy ~/.syscity/mcp_env store into
        // ~/.syscity/secrets/mcp-env (idempotent; no-op when absent), plus a
        // sweep of any old mcp_tokens sidecars still carrying plaintext token
        // fields (design §8.6).
        if let Err(e) = crate::secrets::migrate_legacy_mcp_env(&secrets).await {
            warn!("Legacy mcp_env migration failed: {}", e);
        }
        if let Err(e) = crate::mcp::migrate_legacy_mcp_tokens(&secrets).await {
            warn!("Legacy mcp_tokens migration failed: {}", e);
        }

        let storage_init = init::storage::init_storage(&config, &paths).await?;
        let storage = storage_init.storage;
        let unified_vector_store = storage_init.unified_vector_store;
        let sqlite_pool = storage_init.sqlite_pool;
        let session_store = storage_init.session_store;
        let auth_store = storage_init.auth_store;
        let feedback_store = storage_init.feedback_store;
        let pending_badcase_store = storage_init.pending_badcase_store;
        let decision_trace_store = storage_init.decision_trace_store;
        let sample_store = storage_init.sample_store;
        let audit_log = storage_init.audit_log;
        let audit_log_dyn = storage_init.audit_log_dyn;

        // Shell hooks bridge: loaded once at startup, read from the
        // explicit option, a `hooks.json` sibling of the config file, or the
        // default `~/.syscity/hooks.json`. Never fails — a missing/broken
        // file yields an empty bridge and the daemon boots normally.
        let hooks_path = options
            .hooks_file
            .clone()
            .or_else(|| config_path.clone().map(|p| p.with_file_name("hooks.json")))
            .unwrap_or_else(|| paths.config_dir().join("hooks.json"));
        let shell_hooks = ShellHookBridge::load(&hooks_path, Some(audit_log_dyn.clone()));

        // Migrate legacy (alias-era) provider/model config in place before the
        // router is built, persisting once if anything changed so disk, the
        // live router, and the frontend agree from the first boot.
        let migrated = init::agents::migrate_model_router_config(&mut config).await;
        if migrated {
            if let Some(config_path) = config_path.clone() {
                if let Err(e) =
                    handlers::config::persist_config_atomic(&config, &config_path, None).await
                {
                    warn!("Failed to persist migrated config: {}", e);
                }
            }
        }

        let acp = init::agents::init_acp(&config, session_store.clone()).await;

        let task_registry = Arc::new(crate::gateway::task_registry::TaskRegistry::new());
        let model_router = init::agents::init_model_router(
            &config,
            task_registry.clone(),
            shutdown_token.clone(),
            secrets.clone(),
        )
        .await;

        let (skills_manager, agent_registry, session_manager) =
            init::agents::init_agent_state(paths.clone()).await?;

        let tools_init = init::tools::init_tools(
            &config,
            init::tools::ToolSystemDeps {
                paths: paths.clone(),
                acp: acp.clone(),
                session_store: session_store.clone(),
                audit_log_dyn: audit_log_dyn.clone(),
                model_router: model_router.clone(),
                task_registry: task_registry.clone(),
                device_bridge: device_bridge.clone(),
                skills_manager: skills_manager.clone(),
                shell_hooks: shell_hooks.clone(),
                secrets: secrets.clone(),
            },
        )
        .await?;

        init::agents::configure_acp_agent_builder(
            &acp,
            &config,
            model_router.clone(),
            tools_init.tool_registry.clone(),
            skills_manager.clone(),
        )
        .await;

        let security_init =
            init::security::init_security(&config, audit_log_dyn.clone(), auth_store.clone())
                .await?;

        let pipelines_init = init::pipelines::init_pipelines(
            &config,
            sqlite_pool.as_ref(),
            model_router.clone(),
            routed_tx.clone(),
            denied_tx,
        )
        .await?;

        // Restore previously paired devices and keep new pairings durable.
        let device_pairing_store = {
            let store = crate::security::device_pairing::DevicePairingStore::new();
            match auth_store.as_ref() {
                Some(auth) => store.with_persistence(auth.clone()).await?,
                None => store,
            }
        };

        let state = Arc::new(GatewayState {
            config: Arc::new(RwLock::new(Arc::new(config.clone()))),
            start_time: Instant::now(),
            config_path: config_path.clone(),
            mcps_path: Some(paths.config_dir().join("mcp.toml")),
            provider_oauth: Arc::new(crate::model_router::ProviderOAuthFlows::new(secrets.clone())),
            secrets: secrets.clone(),
            paths: paths.clone(),
            task_registry: task_registry.clone(),
            shutdown_token: shutdown_token.clone(),
            auth: AuthState {
                manager: security_init.auth_manager.clone(),
                pairing_store: Arc::new(crate::security::pairing::PairingStore::new()),
                device_pairing_store: Arc::new(device_pairing_store),
                tailscale_authenticator: {
                    let ttl = config.security.tailscale_auth_ttl_secs;
                    Some(Arc::new(crate::security::tailscale::TailscaleAuthenticator::new(
                        std::time::Duration::from_secs(ttl),
                    )))
                },
                trusted_proxy_authenticator: {
                    let tp_config = config.security.trusted_proxy.clone();
                    if tp_config.enabled {
                        Some(Arc::new(
                            crate::security::trusted_proxy::TrustedProxyAuthenticator::new(
                                tp_config,
                            ),
                        ))
                    } else {
                        None
                    }
                },
                rate_limiter: security_init.rate_limiter.clone(),
                multi_tier_rate_limiter: security_init.multi_tier_rate_limiter.clone(),
                audit_log: audit_log.clone(),
                command_gate: security_init.command_gate.clone(),
                mention_gate: security_init.mention_gate.clone(),
            },
            agents: AgentState {
                agents: Arc::new(RwLock::new(HashMap::new())),
                pending_spawns: Arc::new(std::sync::Mutex::new(HashSet::new())),
                router: pipelines_init.agent_router.clone(),
                registry: agent_registry.clone(),
                manager: session_manager.clone(),
                group_manager: Arc::new(RwLock::new(crate::agent::GroupSessionManager::new())),
                store: session_store.clone(),
                message_buffer: Arc::new(RwLock::new(HashMap::new())),
                cost_guard: {
                    let guard = crate::agent::CostGuard::new(
                        config.cost_guard.daily_limit_cents,
                        config.cost_guard.hourly_action_limit,
                    );
                    // Per-agent caps are a fair share, not a replacement for the
                    // gateway-wide one; seeding them here means the first
                    // provider call of any agent already sees its own limit.
                    for (id, daily, hourly) in config.per_agent_cost_limits() {
                        guard.set_agent_limits(&id, daily, hourly);
                    }
                    guard
                },
                repair_state: Arc::new(RepairState::new()),
                acp: acp.clone(),
                goal_cancellers: Arc::new(RwLock::new(HashMap::new())),
                active_turns: Arc::new(RwLock::new(HashSet::new())),
            },
            channels: ChannelState {
                channels: tools_init.channels.clone(),
                extensions: tools_init.channel_extensions.clone(),
                reply_dispatcher: pipelines_init.reply_dispatcher.clone(),
                snapshot_store: None,
                health_monitor: None,
                acp_bridge: Some(Arc::new(ChannelAcpBridge::new(acp.command_tx()))),
                session_channels: Arc::new(RwLock::new(HashMap::new())),
                webhook_sessions: Arc::new(RwLock::new(HashMap::new())),
                channel_answers: Arc::new(crate::gateway::channel_answers::PendingPrompts::new()),
                #[cfg(any(feature = "teams", feature = "googlechat"))]
                webhook_verifiers: Arc::new(RwLock::new(HashMap::new())),
            },
            memory: MemoryState {
                vector: RwLock::new(None),
                session_search: RwLock::new(None),
                manager: tools_init.memory_manager_holder.clone(),
                dream_scheduler: RwLock::new(None),
                dream_metrics: Arc::new(crate::memory::DreamMetrics::default()),
                standing_order_manager: RwLock::new(None),
                kb_manager: RwLock::new(None),
            },
            tools: ToolState {
                registry: tools_init.tool_registry.clone(),
                mcp_manager: tools_init.mcp_manager.clone(),
                connector_manager: tools_init.connector_manager.clone(),
                approval_queue: tools_init.approval_queue.clone(),
                ask_queue: tools_init.ask_queue.clone(),
                skills_manager: skills_manager.clone(),
                canvas_manager: tools_init.canvas_manager.clone(),
                computer_adapter: Arc::new(tokio::sync::RwLock::new(
                    tools_init.computer_adapter.clone(),
                )),
                computer_runs: Arc::new(crate::computer::run_registry::ComputerRunRegistry::new()),
                computer_recording: tools_init.computer_recording.clone(),
                computer_recording_video: Arc::new(RwLock::new(None)),
                computer_watches: Arc::new(crate::computer::watch_registry::WatchRegistry::new()),
                computer_allow_apps: tools_init.computer_allow_apps.clone(),
                computer_authority: tools_init.computer_authority.clone(),
                planner_handle: tools_init.planner_handle.clone(),
            },
            pipelines: PipelineState {
                inbound: pipelines_init.inbound_pipeline.clone(),
                outbound: pipelines_init.outbound_pipeline.clone(),
                side_effect_executor: pipelines_init.side_effect_executor.clone(),
                sse_streamer: pipelines_init.sse_streamer.clone(),
                routed_tx: routed_tx.clone(),
                inbound_entry: inbound_entry_tx.clone(),
                prompt_queue: Arc::new(prompt_queue::PendingPrompts::new()),
            },
            events: EventState {
                tx: event_tx.clone(),
                log_tx: log_tx.clone(),
                hook_registry: Arc::new(
                    hooks::EventHookRegistry::new().with_task_registry(task_registry.clone()),
                ),
            },
            infra: InfraState {
                storage: storage.clone(),
                runtime_settings: Arc::new(RwLock::new(HashMap::new())),
                transcript_store: {
                    let store = crate::agent::TranscriptStore::new(paths.transcripts_dir());
                    Arc::new(store)
                },
                checkpoints: Arc::new(crate::agent::checkpoints::CheckpointStore::new(
                    paths.checkpoints_dir(),
                )),
                artifact_store: {
                    let store = crate::agent::ArtifactStore::new(paths.artifacts_dir());
                    Arc::new(store)
                },
                disk_budget: {
                    let manager = crate::agent::DiskBudgetManager::new(paths.budget_dir());
                    if let Err(e) = manager.init() {
                        warn!("Failed to initialize disk budget manager: {}", e);
                    }
                    Arc::new(manager)
                },
                session_file_manager: {
                    let manager = crate::agent::SessionFileManager::new(paths.session_files_dir());
                    if let Err(e) = manager.init().await {
                        warn!("Failed to initialize session file manager: {}", e);
                    }
                    Arc::new(manager)
                },
                hot_reload: RwLock::new(None),
                plugin_manager: tools_init.plugin_manager.clone(),
                model_router: model_router.clone(),
                shell_hooks: shell_hooks.clone(),
                feedback_store: feedback_store.clone(),
                pending_badcase_store: pending_badcase_store.clone(),
                decision_trace_store: decision_trace_store.clone(),
                sample_store: sample_store.clone(),
                optimizer: Arc::new(crate::eval::OptimizerRuntime::default()),
                #[cfg(feature = "browser")]
                browser_bridge: tokio::sync::RwLock::new(None),
                #[cfg(feature = "browser")]
                export_pool: tokio::sync::RwLock::new(None),
            },
            sdk: SdkState {
                provider_sdk: Arc::new(RwLock::new(crate::providers::ProviderSdk::new())),
                tool_sdk: Arc::new(RwLock::new(crate::tools::ToolSdk::new())),
            },
            scheduler: SchedulerState {
                task_scheduler: RwLock::new(None),
                heartbeat_wake_tx: RwLock::new(None),
                heartbeat_event_tx: RwLock::new(None),
                cron_scheduler: RwLock::new(None),
            },
            device: DeviceState {
                bridge: RwLock::new(device_bridge),
            },
            update: UpdateState::new(),
            embedded: std::env::var("SYSCITY_EMBEDDED").is_ok(),
            active_ws_connections: std::sync::atomic::AtomicUsize::new(0),
            ws_tickets: std::sync::Arc::new(crate::gateway::ws::tickets::WsTickets::new()),
        });

        if let Some(ref store) = state.agents.store {
            let mut mgr = state.agents.manager.write().await;
            mgr.with_store(store.clone());
        }

        state.agents.acp.set_event_tx(state.events.tx.clone()).await;

        {
            let event_tx = state.events.tx.clone();
            let mut mcp_event_rx = tools_init.mcp_event_rx;
            let shutdown_token = shutdown_token.clone();
            let mcp_forward_handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        Some(event) = mcp_event_rx.recv() => {
                            let gateway_event = match event {
                                crate::mcp::McpEvent::Connected {
                                    server_id, tools, prompts, resources,
                                } => GatewayEvent::McpConnected {
                                    server_id, tools, prompts, resources,
                                },
                                crate::mcp::McpEvent::Disconnected { server_id, reason } => {
                                    GatewayEvent::McpDisconnected { server_id, reason }
                                }
                                crate::mcp::McpEvent::Recovered { server_id, attempt } => {
                                    GatewayEvent::McpRecovered { server_id, attempt }
                                }
                                crate::mcp::McpEvent::ResourceChanged { server_id, uri } => {
                                    GatewayEvent::McpResourceChanged { server_id, uri }
                                }
                                crate::mcp::McpEvent::AuthRequired { server_id, auth_url } => {
                                    GatewayEvent::McpAuthRequired { server_id, auth_url }
                                }
                                crate::mcp::McpEvent::AuthComplete { server_id } => {
                                    GatewayEvent::McpAuthComplete { server_id }
                                }
                                crate::mcp::McpEvent::AuthFailed { server_id, reason } => {
                                    GatewayEvent::McpAuthFailed { server_id, reason }
                                }
                                crate::mcp::McpEvent::TokenRefreshed { server_id } => {
                                    GatewayEvent::McpTokenRefreshed { server_id }
                                }
                            };
                            if let Err(e) = event_tx.send(gateway_event) {
                                debug!("No receivers for MCP event: {}", e);
                            }
                        }
                        _ = shutdown_token.cancelled() => {
                            info!("MCP forward task received shutdown signal, exiting");
                            break;
                        }
                    }
                }
            });
            state
                .task_registry
                .insert_join("mcp_forward", mcp_forward_handle)
                .await;
        }

        // One-shot observability retention sweep at startup, then idle until
        // shutdown (`observe.retention_days`; 0 disables auto-cleanup).
        if config.observe.retention_days > 0 {
            let store = session_store.clone();
            let days = config.observe.retention_days;
            let shutdown_token = shutdown_token.clone();
            let turns_dir = paths.turns_dir();
            let retention_handle = tokio::spawn(async move {
                let cutoff = crate::observe::prune::cutoff_date(days);
                let (dirs, files) = crate::observe::prune::prune_turn_dirs(&turns_dir, &cutoff);
                let db_rows = match store.as_ref() {
                    Some(s) => match s
                        .delete_metrics_before(crate::observe::prune::cutoff_ms(days))
                        .await
                    {
                        Ok((l, t, o, sn)) => Some(l + t + o + sn),
                        Err(e) => {
                            warn!("Observability retention sweep failed (DB): {}", e);
                            None
                        }
                    },
                    None => None,
                };
                info!(
                    "Observability retention: pruned {} dirs / {} files{} ({} days)",
                    dirs,
                    files,
                    match db_rows {
                        Some(rows) => format!(", {} DB rows", rows),
                        None => String::new(),
                    },
                    days
                );
                tokio::select! {
                    _ = shutdown_token.cancelled() => {
                        info!("Observability retention task received shutdown signal, exiting");
                    }
                }
            });
            state
                .task_registry
                .insert_join("observe_retention", retention_handle)
                .await;
        }

        if let Err(e) = state.auth.audit_log.init().await {
            warn!("Failed to initialize persistent audit log: {}", e);
        }

        state
            .tools
            .registry
            .register_dynamic(Arc::new(crate::tools::AgentsListTool::new(
                state.agents.registry.clone(),
            )));
        state
            .tools
            .registry
            .register_dynamic(Arc::new(crate::tools::GatewayTool::new(state.clone())));
        state
            .tools
            .registry
            .register_dynamic(Arc::new(crate::tools::MessageTool::new(state.clone())));
        // The agent-facing half of `computer.run`. Registered here rather than
        // in the tool init because it needs the whole gateway state — the run
        // registry, the event bus and the config — and the run it starts must
        // be the same one the WS methods answer for.
        state
            .tools
            .registry
            .register_dynamic(Arc::new(crate::tools::ComputerRunTool::new(state.clone())));
        state
            .tools
            .registry
            .register_dynamic(Arc::new(crate::tools::CanvasTool::new(
                state.tools.canvas_manager.clone(),
            )));

        {
            let mut provider_sdk = state.sdk.provider_sdk.write().await;
            provider_sdk
                .sync_from_model_router(&state.infra.model_router)
                .await;
        }
        {
            let mut tool_sdk = state.sdk.tool_sdk.write().await;
            tool_sdk.sync_from_tool_registry(&state.tools.registry);
        }

        init::services::init_late_services(
            &config,
            &state,
            sqlite_pool.as_ref(),
            unified_vector_store,
        )
        .await?;

        let inbound_handle = tokio::spawn(dispatch::process_inbound_entries(
            state.clone(),
            inbound_entry_rx,
            shutdown_token.clone(),
        ));
        state
            .task_registry
            .insert_join("message:inbound", inbound_handle)
            .await;
        let routed_handle = tokio::spawn(dispatch::process_routed_messages(
            state.clone(),
            routed_rx,
            shutdown_token.clone(),
        ));
        state
            .task_registry
            .insert_join("message:routed", routed_handle)
            .await;
        let denied_handle = tokio::spawn(dispatch::process_denied_messages(
            state.clone(),
            denied_rx,
            shutdown_token.clone(),
        ));
        state
            .task_registry
            .insert_join("message:denied", denied_handle)
            .await;

        Ok(Self { state, shutdown_token })
    }

    /// Return a clone of the internal `ModelRouter` arc.
    pub fn model_router(&self) -> Arc<crate::model_router::ModelRouter> {
        self.state.infra.model_router.clone()
    }

    /// Return a clone of the shared gateway state.
    ///
    /// This is the seam for hosts and tests that need to reach a subsystem
    /// without going through the public methods above — e.g. registering a
    /// channel into the reply dispatcher, or feeding a message through the
    /// inbound pipeline. Clone it *before* [`Gateway::start`] moves the
    /// gateway into its runtime task.
    pub fn state(&self) -> Arc<GatewayState> {
        self.state.clone()
    }

    /// Return a clone of the internal `ToolRegistry` arc.
    pub fn tool_registry(&self) -> Arc<crate::tools::ToolRegistry> {
        self.state.tools.registry.clone()
    }

    /// Return a clone of the gateway shutdown token.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown_token.clone()
    }

    /// Start the gateway
    pub async fn start(&self) -> crate::Result<()> {
        let config = { self.state.config.read().await.as_ref().clone() };
        lifecycle::start_gateway(self.state.clone(), config, self.shutdown_token.clone()).await
    }

    /// Gracefully shut down the gateway and its subsystems.
    pub async fn stop(&self) -> crate::Result<()> {
        lifecycle::stop_gateway(&self.shutdown_token, &self.state).await
    }

    /// Spawn a new agent
    async fn spawn_agent(
        &self,
        id: String,
        config: crate::agent::AgentConfig,
    ) -> crate::Result<()> {
        spawn_agent_inner(self.state.clone(), id, config).await?;
        Ok(())
    }

    /// Spawn an agent from its personality (on-demand spawning)
    ///
    /// Returns the agent handle and a boolean indicating whether the agent was
    /// newly spawned (`true`) or already existed (`false`). This keeps the
    /// spawn-and-lookup atomic from the caller's perspective and avoids races
    /// where a concurrent spawn succeeds but the caller cannot find the handle.
    pub async fn spawn_agent_from_personality(
        &self,
        agent_id: &str,
    ) -> crate::Result<(AgentHandle, bool)> {
        // Fast path: agent already exists.
        {
            let agents = self.state.agents.agents.read().await;
            if let Some(handle) = agents.get(agent_id) {
                return Ok((handle.clone(), false));
            }
        }

        // Get personality from registry
        let personality = {
            let registry = self.state.agents.registry.read().await;
            match registry.get(agent_id) {
                Some(p) => p.clone(),
                None => {
                    return Err(crate::error::SyscityError::Validation(format!(
                        "Agent '{}' not found in registry",
                        agent_id
                    )));
                }
            }
        };

        info!("🚀 On-demand spawning agent '{}' from personality", agent_id);

        // Convert personality to config
        let config = personality.to_agent_config();

        // Spawn the agent
        self.spawn_agent(agent_id.to_string(), config).await?;

        // The handle must now be present; return it directly.
        let agents = self.state.agents.agents.read().await;
        match agents.get(agent_id).cloned() {
            Some(handle) => Ok((handle, true)),
            None => Err(crate::error::SyscityError::Validation(format!(
                "Agent '{}' was spawned but disappeared immediately",
                agent_id
            ))),
        }
    }

    /// Spawn all discovered agents
    pub async fn spawn_all_discovered_agents(&self) -> crate::Result<usize> {
        let agent_ids: Vec<String> = {
            let registry = self.state.agents.registry.read().await;
            registry.list()
        };

        let mut spawned = 0;
        for agent_id in agent_ids {
            match self.spawn_agent_from_personality(&agent_id).await {
                Ok((_, true)) => {
                    info!("✅ Auto-spawned agent '{}'", agent_id);
                    spawned += 1;
                }
                Ok((_, false)) => {
                    debug!("Agent '{}' already spawned, skipping", agent_id);
                }
                Err(e) => {
                    warn!("Failed to spawn agent '{}': {}", agent_id, e);
                }
            }
        }

        info!("Auto-spawned {} agents from registry", spawned);
        Ok(spawned)
    }

    /// Register a channel extension with the gateway.
    ///
    /// Extensions are wired into the inbound/outbound pipelines and replace
    /// the ad-hoc per-channel initialisation code.
    /// Get or spawn agent by ID (on-demand)
    pub async fn get_or_spawn_agent(&self, agent_id: &str) -> crate::Result<Option<AgentHandle>> {
        match self.spawn_agent_from_personality(agent_id).await {
            Ok((handle, _)) => Ok(Some(handle)),
            Err(crate::error::SyscityError::Validation(_)) => {
                // Agent not found in personality registry is treated as "no agent".
                Ok(None)
            }
            Err(e) => {
                warn!("Failed to get or spawn agent '{}': {}", agent_id, e);
                Ok(None)
            }
        }
    }
}

/// Validate authentication configuration for ambiguity and conflicts.
///
/// Fails fast when the configured security settings cannot work at runtime.
///
/// Called on the gateway startup path as well as from the auth CLI: a
/// misconfiguration that leaves the gateway open used to be silent.
pub(crate) fn validate_auth_config(config: &GatewayConfig) -> crate::Result<()> {
    // Remote clients must not reach a plaintext control plane: a bearer token
    // and every tool result would cross the network in the clear. A
    // non-loopback bind therefore requires the native TLS listener; a reverse
    // proxy deployment stays on loopback and marks itself behind_tls_proxy, in
    // which case the middleware refuses requests without X-Forwarded-Proto: https.
    config.security.tls.validate().map_err(|message| {
        crate::error::SyscityError::Validation(format!("security.tls: {message}"))
    })?;
    let loopback_bind = crate::gateway::auth::ws_origin::is_loopback_bind(&config.host);
    if config.security.tls.behind_tls_proxy && !loopback_bind {
        return Err(crate::error::SyscityError::Validation(format!(
            "security.tls.behind_tls_proxy is set but the gateway binds {} — the proxy must \
             reach the gateway over loopback. Bind 127.0.0.1, or configure native TLS \
             (security.tls.cert_path/key_path) for the remote interface.",
            config.host
        )));
    }
    if !loopback_bind && !config.security.tls.native_enabled() {
        return Err(crate::error::SyscityError::Validation(format!(
            "gateway binds {} without TLS — remote Desktop/client connections must use HTTPS/WSS, \
             never plaintext. Set security.tls.cert_path and security.tls.key_path for the native \
             TLS listener, or bind 127.0.0.1 with security.tls.behind_tls_proxy = true behind a \
             TLS-terminating reverse proxy.",
            config.host
        )));
    }
    // An agent access token is only checked when something checks tokens at
    // all. Under `auth_mode = "none"` the middleware short-circuits before any
    // token, so an entry there would authenticate nobody while looking, in the
    // config, like it restricts who reaches which agent. Refuse it rather than
    // leave that contradiction on disk.
    if config.security.auth_mode == crate::gateway::protocol::AuthMode::None {
        if !config.security.agent_tokens.is_empty() {
            return Err(crate::error::SyscityError::Validation(
                "security.agent_tokens is configured but auth_mode is 'none', so no token is \
                 ever checked and every client reaches every agent. Set auth_mode = \"token\" \
                 (or \"device\") for agent tokens to mean anything."
                    .into(),
            ));
        }
    } else {
        // A malformed entry is a config error, not a credential that silently
        // never matches: an empty token authenticates nobody, and an entry with
        // no `agent_id` would bind a connection to an agent that does not
        // exist — its holder would be refused everywhere with no clue why.
        //
        // A token shared by two entries is the same kind of error with a
        // nastier symptom. `agent_token_match` compares every entry (it must
        // not return early — the scan time would then say where the match is)
        // and keeps the *last* one that matched, so the binding a duplicated
        // token produces depends on `HashMap` iteration order — which is
        // randomized per process. The same Desktop would reach `alice`'s agent
        // after one restart and `bob`'s after the next. Refuse the config and
        // name both labels.
        let mut seen: std::collections::HashMap<&str, &str> =
            std::collections::HashMap::with_capacity(config.security.agent_tokens.len());
        for (label, entry) in &config.security.agent_tokens {
            if entry.token.trim().is_empty() {
                return Err(crate::error::SyscityError::Validation(format!(
                    "security.agent_tokens.{label} has no token. Set one, or remove the entry."
                )));
            }
            if entry.agent_id.trim().is_empty() {
                return Err(crate::error::SyscityError::Validation(format!(
                    "security.agent_tokens.{label} has no agent_id. An agent token must name the \
                     one agent it reaches."
                )));
            }
            if let Err(reason) = entry.expiry() {
                return Err(crate::error::SyscityError::Validation(format!(
                    "security.agent_tokens.{label} has an invalid expires_at: {reason}. Use an \
                     RFC 3339 timestamp such as 2030-01-01T00:00:00Z."
                )));
            }
            // Compared exactly as `agent_token_match` compares them: that
            // function does no trimming, so `"tok"` and `" tok"` are two
            // different credentials and are not a duplicate.
            if let Some(other) = seen.insert(entry.token.as_str(), label) {
                return Err(crate::error::SyscityError::Validation(format!(
                    "security.agent_tokens.{label} and security.agent_tokens.{other} share the \
                     same token, so which agent it reaches would be undecidable (the last \
                     match wins, and map order changes between runs). Give each entry its own \
                     token."
                )));
            }
        }
    }

    // Anonymous mode is loud, whatever else is configured: it is the difference
    // between "nobody has to authenticate" and "anyone who reaches this port
    // controls the machine's runtime".
    if config.security.auth_mode == crate::gateway::protocol::AuthMode::None {
        if !crate::gateway::auth::ws_origin::is_loopback_bind(&config.host)
            && !config.security.allow_non_loopback_without_auth
        {
            return Err(crate::error::SyscityError::Validation(format!(
                "auth_mode is 'none' but the gateway binds {} — an unauthenticated listener on a \
                 reachable interface. Set auth_mode = \"token\" (or \"device\"), bind 127.0.0.1, or \
                 set security.allow_non_loopback_without_auth = true to accept the risk.",
                config.host
            )));
        }
        tracing::warn!(
            "auth_mode is 'none': clients that can reach {}:{} get {:?} without authenticating",
            config.host,
            config.port,
            config.security.local_scopes
        );
        if config
            .security
            .shared_token
            .as_deref()
            .is_some_and(|t| !t.is_empty())
        {
            // Never checked: the middleware short-circuits before the token.
            tracing::warn!(
                "security.shared_token is set but auth_mode is 'none', so it is not checked at \
                 all — requests are unauthenticated. Set auth_mode = \"token\"."
            );
        }
    }

    // CORS: a wildcard origin may not be combined with credentials. The pair
    // tells every browser that any site may make credentialed calls, and it is
    // the one combination that turns "allow anything" from a convenience into
    // a cross-origin read. Refused rather than mirrored (see `build_router`).
    if config.security.cors.enabled && config.security.cors.allow_credentials {
        let wildcard = config
            .security
            .cors
            .allowed_origins
            .iter()
            .any(|o| o == "*");
        if wildcard {
            return Err(crate::error::SyscityError::Validation(
                "security.cors allows every origin (\"*\") together with \
                 allow_credentials — any site could make credentialed requests. List the \
                 origins you trust in security.cors.allowed_origins, or set \
                 allow_credentials = false."
                    .into(),
            ));
        }
    }

    if !config.security.enabled || !config.security.auth_required {
        return Ok(());
    }

    let has_token = config
        .security
        .shared_token
        .as_deref()
        .map(|t| !t.is_empty())
        .unwrap_or(false);
    let mode = config.security.auth_mode;
    let mode_unset = mode == crate::gateway::protocol::AuthMode::None;

    // Token mode requires a non-empty shared token.
    if mode == crate::gateway::protocol::AuthMode::Token && !has_token {
        return Err(crate::error::SyscityError::Validation(
            "auth_mode is 'token' but shared_token is missing or empty".into(),
        ));
    }

    // When auth is required, at least one mechanism must be configured.
    let has_device = mode == crate::gateway::protocol::AuthMode::Device;
    let has_tailscale = mode == crate::gateway::protocol::AuthMode::Tailscale;
    if !has_token && !has_device && !has_tailscale {
        return Err(crate::error::SyscityError::Validation(
            "security.auth_required is true but no authentication mechanism is configured \
             (shared_token, device, or tailscale)"
                .into(),
        ));
    }

    // Warn when token is configured but auth_mode is not Token
    if has_token && mode_unset {
        tracing::warn!(
            "shared_token is configured but auth_mode is 'none'. Set auth_mode to 'token' for \
             consistent authentication."
        );
    }

    Ok(())
}

#[cfg(test)]
mod api_tests;
#[cfg(test)]
pub(crate) mod state_tests;

#[cfg(test)]
use crate::canvas::CanvasManager;
#[cfg(test)]
use crate::model_router::ModelRouter;
#[cfg(test)]
use crate::plugins::PluginManager;
