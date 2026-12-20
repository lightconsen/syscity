//! Tool subsystem initialization.
//!
//! Creates the tool registry, MCP manager, approval queue, canvas manager,
//! plugin manager, channel registry, and computer adapter.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{mpsc, RwLock};
use tracing::{info, warn};

use crate::acp::AcpControlPlane;
use crate::agent::session_store::SessionStore;
use crate::canvas::CanvasManager;
use crate::channels::{Channel, ChannelExtensionRegistry, IncomingMessage};
use crate::computer::ComputerAdapter;
use crate::gateway::GatewayConfig;
use crate::hooks::ShellHookBridge;
use crate::mcp::{McpEvent, McpManager};
use crate::memory::MemoryManager;
use crate::model_router::ModelRouter;
use crate::plugins::PluginManager;
use crate::security::content_filter::ContentFilter;
use crate::security::runtime_audit::AuditLogger;
use crate::tools::approval::ApprovalQueue;
use crate::tools::ask_user::AskQueue;
use crate::tools::hooks::ToolHooks;
use crate::tools::ToolRegistry;

/// Tool subsystem initialization result.
pub struct ToolsInit {
    pub mcp_manager: Arc<McpManager>,
    pub connector_manager: Arc<crate::mcp::ConnectorManager>,
    pub mcp_event_rx: mpsc::UnboundedReceiver<McpEvent>,
    pub approval_queue: Arc<ApprovalQueue>,
    pub ask_queue: Arc<AskQueue>,
    pub memory_manager_holder: Arc<RwLock<Option<Arc<MemoryManager>>>>,
    pub tool_registry: Arc<ToolRegistry>,
    pub computer_adapter: Option<Arc<dyn ComputerAdapter>>,
    /// The recording handle given to the registered `computer` tool.
    ///
    /// Returned rather than built twice: the gateway's WS handlers start and
    /// stop a recording on this exact handle, and the tool feeds it. Two
    /// handles would be two recorders and no recording.
    pub computer_recording: Arc<crate::planner::workflow::Recording>,
    /// The per-app boundary (`[computer] allow_apps`), shared by every session
    /// this gateway starts — a chat turn's tool, a run, a replay.
    ///
    /// Returned for the same reason the recording is: the gateway's reload path
    /// must be able to change the answer under sessions that already exist.
    pub computer_allow_apps: Arc<crate::computer::app_scope::AppAllowlist>,
    /// Admission boundary shared by this gateway's `computer` tool, runs and
    /// replays so sessions on the same desktop cannot interleave input.
    pub computer_authority: crate::computer::DesktopAuthority,
    pub planner_handle: Arc<std::sync::RwLock<Option<Arc<crate::planner::GoalPlanner>>>>,
    pub plugin_manager: Arc<PluginManager>,
    pub canvas_manager: Arc<CanvasManager>,
    pub channels: Arc<RwLock<HashMap<String, Arc<dyn Channel>>>>,
    pub channel_extensions: Arc<RwLock<ChannelExtensionRegistry>>,
}

/// Initialize MCP manager with its internal event channel.
pub async fn init_mcp_manager(
    secrets: Arc<crate::secrets::SecretStoreHandle>,
) -> (Arc<McpManager>, mpsc::UnboundedReceiver<McpEvent>) {
    let (mcp_event_tx, mcp_event_rx) = mpsc::unbounded_channel::<McpEvent>();
    let mcp_manager = Arc::new(McpManager::new(secrets).with_event_tx(mcp_event_tx).await);
    (mcp_manager, mcp_event_rx)
}

/// Initialize the computer / desktop automation adapter.
pub async fn init_computer_adapter(
    config: &GatewayConfig,
    tool_registry: Arc<ToolRegistry>,
    paths: std::sync::Arc<crate::dirs::SyscityPaths>,
) -> Option<Arc<dyn ComputerAdapter>> {
    if !config.computer.enabled {
        return None;
    }

    if let Some(ref host) = config.computer.remote_control.host {
        // Only SSH has an implementation (`RemoteProtocol` has no VNC/RDP
        // variant). `GatewayConfig::validate` already refuses a non-SSH protocol
        // at startup, so a config that reaches here with one is a programming
        // error, not an operator mistake — say so rather than silently build an
        // SSH target for a host that speaks something else.
        let protocol = config
            .computer
            .remote_control
            .protocol
            .trim()
            .to_ascii_lowercase();
        if protocol != "ssh" {
            warn!(
                "Remote control protocol '{}' reached the adapter despite startup validation \
                 (only SSH is implemented). Desktop automation for host {host} is disabled.",
                config.computer.remote_control.protocol
            );
            return None;
        }
        let rc_config = crate::computer::RemoteControlConfig {
            host: host.clone(),
            user: config
                .computer
                .remote_control
                .user
                .clone()
                .unwrap_or_else(|| std::env::var("USER").unwrap_or_else(|_| "user".to_string())),
            port: config.computer.remote_control.port,
            protocol: crate::computer::RemoteProtocol::Ssh {
                key_path: config.computer.remote_control.key_path.clone(),
            },
            display: config.computer.remote_control.display.clone(),
            ssh_extra_args: config.computer.remote_control.ssh_extra_args.clone(),
            connect_timeout: std::time::Duration::from_secs(
                config.computer.remote_control.timeout_secs,
            ),
        };
        match crate::computer::RemoteControlAdapter::new(rc_config, paths.clone()).await {
            Ok(adapter) => {
                info!("Remote control adapter connected to {} for desktop automation", host);
                return Some(Arc::new(adapter));
            }
            Err(e) => {
                // No local fallback. The user named a host; acting on *this*
                // machine instead would run every desktop action — clicks,
                // typing, process kills — against the wrong computer while
                // reporting the configured one. A remote target that cannot be
                // reached leaves the gateway without a desktop adapter, which
                // the computer tools refuse, and says why once here.
                warn!(
                    "Remote control adapter for {host} could not connect: {e}. Desktop automation \
                     is disabled — no local fallback is used when a remote host is configured, \
                     because acting locally would be acting on the wrong machine."
                );
                return None;
            }
        }
    }

    let adapter_options = crate::computer::AdapterOptions::from_computer_config(&config.computer);
    match crate::computer::create_adapter_with_options(tool_registry.clone(), adapter_options).await
    {
        Ok(adapter) => {
            info!("Computer adapter initialized for desktop automation");
            Some(Arc::from(adapter))
        }
        Err(e) => {
            warn!("Failed to initialize computer adapter: {}", e);
            None
        }
    }
}

/// Initialize the plugin manager and wire provider callbacks.
pub async fn init_plugin_manager(
    config: &GatewayConfig,
    tool_registry: Arc<ToolRegistry>,
    model_router: Arc<ModelRouter>,
    channels: Arc<RwLock<HashMap<String, Arc<dyn Channel>>>>,
    task_registry: Arc<crate::gateway::task_registry::TaskRegistry>,
    paths: &crate::dirs::SyscityPaths,
) -> crate::Result<Arc<PluginManager>> {
    let plugins_dir = paths.config_dir().join("plugins");
    let plugin_manager = {
        let pm =
            PluginManager::with_signature_policy(plugins_dir, config.plugins.signature_policy())
                .await?;
        pm.set_tool_registry(tool_registry);
        Arc::new(pm)
    };

    // Background task that registers plugin callback spawns in the unified
    // TaskRegistry. Callbacks are synchronous, so they send handles over this
    // channel and the async loop registers them with unique names.
    let (spawn_tx, mut spawn_rx) =
        mpsc::unbounded_channel::<(String, tokio::task::JoinHandle<()>)>();
    let registry_task_registry = task_registry.clone();
    let registry_task = tokio::spawn(async move {
        while let Some((name, handle)) = spawn_rx.recv().await {
            registry_task_registry.insert_join(name, handle).await;
        }
    });
    task_registry
        .insert_abort("plugin:spawn_registry", &registry_task)
        .await;

    // Wire plugin manager to register plugin-backed providers with the model router
    {
        let mr_register = model_router.clone();
        let mr_unregister = model_router.clone();
        let tx_register = spawn_tx.clone();
        let tx_unregister = spawn_tx.clone();
        plugin_manager.set_provider_callbacks(
            Arc::new(
                move |name: String, provider: Arc<dyn crate::providers::Provider + Send + Sync>| {
                    let task_name = name.clone();
                    let mr = mr_register.clone();
                    let tx = tx_register.clone();
                    let handle = tokio::spawn(async move {
                        if let Err(e) = mr.add_provider_instance(&task_name, provider).await {
                            warn!("Failed to register plugin provider '{}': {}", task_name, e);
                        }
                    });
                    if let Err(e) = tx.send((format!("plugin:provider:register:{}", name), handle))
                    {
                        warn!(
                            "Failed to enqueue plugin provider registration task '{}': {}",
                            name, e
                        );
                    }
                },
            ),
            Arc::new(move |name: String| {
                let task_name = name.clone();
                let mr = mr_unregister.clone();
                let tx = tx_unregister.clone();
                let handle = tokio::spawn(async move {
                    if let Err(e) = mr.remove_provider(&task_name).await {
                        warn!("Failed to unregister plugin provider '{}': {}", task_name, e);
                    }
                });
                if let Err(e) = tx.send((format!("plugin:provider:unregister:{}", name), handle)) {
                    warn!(
                        "Failed to enqueue plugin provider unregistration task '{}': {}",
                        name, e
                    );
                }
            }),
        );
    }

    // Wire plugin manager channel callbacks
    #[cfg(feature = "plugins")]
    {
        let (plugin_inbound_tx, _plugin_inbound_rx) = mpsc::unbounded_channel::<IncomingMessage>();

        let channels_reg = channels.clone();
        let channels_unreg = channels.clone();
        let tx_reg = spawn_tx.clone();
        let tx_unreg = spawn_tx.clone();
        plugin_manager.set_channel_callbacks(
            Arc::new(
                move |name: String, channel: Arc<dyn crate::channels::Channel + Send + Sync>| {
                    let task_name = name.clone();
                    let ch = channels_reg.clone();
                    let tx = tx_reg.clone();
                    let handle = tokio::spawn(async move {
                        ch.write().await.insert(task_name.clone(), channel);
                        info!("Registered plugin channel '{}'", task_name);
                    });
                    if let Err(e) = tx.send((format!("plugin:channel:register:{}", name), handle)) {
                        warn!(
                            "Failed to enqueue plugin channel registration task '{}': {}",
                            name, e
                        );
                    }
                },
            ),
            Arc::new(move |name: String| {
                let task_name = name.clone();
                let ch = channels_unreg.clone();
                let tx = tx_unreg.clone();
                let handle = tokio::spawn(async move {
                    ch.write().await.remove(&task_name);
                    info!("Deregistered plugin channel '{}'", task_name);
                });
                if let Err(e) = tx.send((format!("plugin:channel:unregister:{}", name), handle)) {
                    warn!("Failed to enqueue plugin channel unregistration task '{}': {}", name, e);
                }
            }),
        );

        plugin_manager.set_channel_message_tx(plugin_inbound_tx);
    }

    Ok(plugin_manager)
}

/// Shared handles the tool subsystem needs at boot (each a distinct
/// process-wide service wired together during gateway startup).
pub struct ToolSystemDeps {
    pub acp: Arc<AcpControlPlane>,
    pub session_store: Option<Arc<SessionStore>>,
    pub audit_log_dyn: Arc<dyn AuditLogger>,
    pub model_router: Arc<ModelRouter>,
    pub task_registry: Arc<crate::gateway::task_registry::TaskRegistry>,
    pub device_bridge: Option<Arc<dyn crate::device::DeviceBridge>>,
    pub skills_manager: Arc<RwLock<crate::skills::SkillManager>>,
    pub shell_hooks: Arc<ShellHookBridge>,
    /// Secret-store instance handle shared with the gateway.
    pub secrets: Arc<crate::secrets::SecretStoreHandle>,
    /// Layout root shared with the gateway.
    pub paths: Arc<crate::dirs::SyscityPaths>,
}

/// Build the guardian reviewer, if this deployment asked for one.
///
/// The provider comes from the router, which is the same one the agent uses —
/// so the guardian inherits the operator's provider configuration, keys and
/// fallbacks instead of needing its own. A provider that cannot be built is
/// logged and the guardian simply is not installed: a deployment that asked
/// for review still runs its tools, it just runs them without it, and the
/// gate's own approval step is untouched either way.
async fn build_guardian(
    config: &GatewayConfig,
    router: &Arc<ModelRouter>,
) -> Option<Arc<crate::tools::guardian::Guardian>> {
    if !config.security.guardian {
        return None;
    }
    match router.create_default_provider().await {
        Ok(provider) => {
            info!(
                model = config
                    .security
                    .guardian_model
                    .as_deref()
                    .unwrap_or("(provider default)"),
                "guardian review enabled for calls reaching human approval"
            );
            Some(Arc::new(crate::tools::guardian::Guardian::new(
                provider,
                config.security.guardian_model.clone(),
            )))
        }
        Err(e) => {
            warn!(error = %e, "guardian enabled but no provider could be built; reviews are off");
            None
        }
    }
}

/// Layer the built-in security policy hooks onto the ones the shell-hook
/// bridge produced.
///
/// The bridge stays first, and that order is load-bearing:
/// [`ToolHooks::run_policy`] returns the first `Deny` or `NeedsApproval` it
/// meets and never walks back, so registering a built-in ask ahead of it
/// could mask an operator's `PreToolUse` deny. The bridge's plain `Allow`
/// *abstains* rather than claiming, so the built-ins still get their say
/// after it, and a built-in `Deny` still wins over a bridge `AllowByHook` —
/// a claim does not short-circuit the fold.
///
/// Both hooks are off by default, so an upgrade composes nothing and the
/// `ToolHooks` value is the bridge's, unchanged.
fn with_security_hooks(config: &GatewayConfig, base: ToolHooks) -> ToolHooks {
    use crate::tools::sandbox_interceptor::SandboxInterceptor;
    use crate::tools::shell_safety::{shell_safety_policy_with_posture, SafeBinList};

    let mut hooks = base;
    if config.security.shell_safety {
        // Cheapest and most specific first: pure string analysis, and it only
        // speaks about the command tools.
        let policy = shell_safety_policy_with_posture(
            SafeBinList::new(),
            config.security.shell_safety_unknown_binary,
        );
        hooks = hooks.policy(move |name, args, ctx| policy(name, args, ctx));
    }
    if config.security.sandbox_interceptor {
        let policy = SandboxInterceptor::with_defaults().as_policy_hook();
        hooks = hooks.policy(move |name, args, ctx| policy(name, args, ctx));
    }
    hooks
}

/// Initialize the full tool subsystem.
pub async fn init_tools(config: &GatewayConfig, deps: ToolSystemDeps) -> crate::Result<ToolsInit> {
    let ToolSystemDeps {
        acp,
        session_store,
        audit_log_dyn,
        model_router,
        task_registry,
        device_bridge,
        skills_manager,
        shell_hooks,
        secrets,
        paths,
    } = deps;
    let (mcp_manager, mcp_event_rx) = init_mcp_manager(secrets.clone()).await;
    let connector_manager = Arc::new(crate::mcp::ConnectorManager::new(
        paths.connectors_dir(),
        mcp_manager.clone(),
        Arc::new(crate::skills::SkillStorage::new(paths.clone())?),
        // kind=cloud connectors route through the cloud MCP relay only when
        // cloud mode is enabled (§2.7 double gate: feature + cloud.enabled).
        #[cfg(feature = "cloud")]
        config.cloud.enabled.then(|| config.cloud.api_base.clone()),
        secrets.clone(),
        paths.clone(),
    ));
    let approval_queue = Arc::new(ApprovalQueue::new());
    let ask_queue = Arc::new(AskQueue::new());
    // The permission gate's shared runtime: config defaults now, session
    // overrides and `permissions.*` config writes later.
    let permissions = Arc::new(crate::tools::PermissionsRuntime::from_config(&config.permissions));
    // `[computer.vision]`, published before anything can read a screen. The
    // tools that read it have no config in hand — `screen_ocr`, the image
    // tool, a step's read-back, the phone's OCR — and used to look in the
    // default model directory whatever `model_dir` said.
    crate::computer::vision::model_download::install_settings(&config.computer.vision);
    let memory_manager_holder: Arc<RwLock<Option<Arc<MemoryManager>>>> =
        Arc::new(RwLock::new(None));

    // One browser pool for the whole gateway. The browser tool and the
    // computer session's page rung have to reach the same pages, and two
    // pools would be two browsers with no page in common.
    #[cfg(feature = "browser")]
    let browser_pool = Arc::new(crate::browser::BrowserPool::with_profiles(
        config.browser.pool.clone(),
        config.browser.profiles.clone(),
    ));

    let tool_registry = Arc::new(
        crate::gateway::create_default_tool_registry(
            crate::gateway::agent_spawn::ToolRegistryArgs {
                acp: acp.clone(),
                mcp_manager: mcp_manager.clone(),
                approval_queue: approval_queue.clone(),
                skills_write_approval: config.skills.write_approval,
                ask_queue: ask_queue.clone(),
                session_store: session_store.clone(),
                memory_manager: memory_manager_holder.clone(),
                capabilities: config.capabilities.clone(),
                audit_log: audit_log_dyn,
                content_filter: Some(Arc::new(ContentFilter::default())),
                search_config: config.search.clone(),
                // DeepSeek's Search API is authenticated by the same key as
                // its chat models. Resolve it once, here, so `[search]` does
                // not have to repeat a key the config already holds (possibly
                // behind a secret-store reference).
                deepseek_search_key: match config.providers.get("deepseek") {
                    Some(p) => {
                        let key = p.effective_key(Some(&secrets)).await;
                        (!key.trim().is_empty()).then_some(key)
                    }
                    None => None,
                },
                #[cfg(feature = "browser")]
                browser_pool: browser_pool.clone(),
                #[cfg(feature = "cloud")]
                cloud_config: config.cloud.clone(),
                device_bridge,
                skills_manager,
                tool_hooks: with_security_hooks(config, shell_hooks.tool_hooks()),
                secrets: secrets.clone(),
                paths: paths.clone(),
                permissions,
                browser_allow_private: config.security.browser_allow_private,
                guardian: build_guardian(config, &model_router).await,
                // `host` is the switch: with it set, every desktop action goes
                // to that machine (see `init_computer_adapter`), so this host's
                // GUI tool sets would drive the wrong computer.
                remote_desktop: config.computer.remote_control.host.is_some(),
            },
        )
        .await?,
    );

    let computer_adapter =
        init_computer_adapter(config, tool_registry.clone(), paths.clone()).await;

    // Register ComputerTool with the adapter (or None if unavailable).
    //
    // The recording handle is the gateway's, so a `computer.record_start` can
    // capture the actions an agent turn's copy of this tool takes; the two are
    // different objects sharing one recording.
    let recording = Arc::new(crate::planner::workflow::Recording::new());
    // And so is the per-app boundary: one list, handed to the tool here and to
    // every session a run or a replay builds, so tightening it reaches all of
    // them rather than only the next one to be constructed.
    let allow_apps = Arc::new(crate::computer::app_scope::AppAllowlist::new(
        config.computer.allow_apps.clone(),
    ));
    // One admission boundary per gateway: the tool, runs and replays must not
    // interleave desktop input, while a separate gateway instance stays
    // independent.
    let desktop_authority = crate::computer::DesktopAuthority::new();
    // Whether a step may read a typed value back off the screen. Derived from
    // `[computer.vision]`, so `mode = "off"` turns the tree into the only
    // input in every sense, and a model_dir the resolver already trusts is the
    // one the read-back looks in.
    let read_back = crate::computer::session::ReadBack::from_vision_config(&config.computer.vision);
    if let Some(ref adapter) = computer_adapter {
        #[cfg(feature = "browser")]
        let computer = crate::tools::computer::ComputerTool::new(Some(adapter.clone()))
            .with_page_actor(Arc::new(crate::browser::BrowserPageActor::new(
                browser_pool.clone(),
                config.browser.pool.default_profile.clone(),
            )))
            .with_recording(recording.clone())
            .with_allow_apps(allow_apps.clone())
            .with_desktop_authority(desktop_authority.clone())
            .with_read_back(read_back.clone())
            .with_snapshot_paths(config.computer.snapshot_paths.clone());
        #[cfg(not(feature = "browser"))]
        let computer = crate::tools::computer::ComputerTool::new(Some(adapter.clone()))
            .with_recording(recording.clone())
            .with_allow_apps(allow_apps.clone())
            .with_desktop_authority(desktop_authority.clone())
            .with_read_back(read_back.clone())
            .with_snapshot_paths(config.computer.snapshot_paths.clone());
        tool_registry.register_dynamic(Arc::new(computer));
    } else {
        tool_registry.register_dynamic(Arc::new(
            crate::tools::computer::ComputerTool::new(None)
                .with_recording(recording.clone())
                .with_allow_apps(allow_apps.clone())
                .with_desktop_authority(desktop_authority.clone())
                .with_read_back(read_back.clone())
                .with_snapshot_paths(config.computer.snapshot_paths.clone()),
        ));
    }

    // Register screen-state tools (screenshot + UI tree + optional OCR).
    #[cfg(feature = "vision")]
    let shared_ocr = crate::tools::screen_state::new_shared_ocr();
    tool_registry.register_dynamic(Arc::new(crate::tools::screen_state::ScreenStateTool::new(
        computer_adapter.clone(),
        #[cfg(feature = "vision")]
        shared_ocr.clone(),
        #[cfg(feature = "vision")]
        crate::tools::screen_state::new_shared_ui_detector(),
    )));
    #[cfg(feature = "vision")]
    tool_registry.register_dynamic(Arc::new(crate::tools::screen_state::ScreenOcrTool::new(
        computer_adapter.clone(),
        shared_ocr,
    )));
    #[cfg(feature = "vision")]
    tool_registry.register_dynamic(Arc::new(crate::tools::screen_state::ScreenUiDetectTool::new(
        computer_adapter.clone(),
        crate::tools::screen_state::new_shared_ui_detector(),
    )));

    // Create shared planner handle and register PlannerTool.
    let planner_handle: Arc<std::sync::RwLock<Option<Arc<crate::planner::GoalPlanner>>>> =
        Arc::new(std::sync::RwLock::new(None));
    tool_registry.register_dynamic(Arc::new(crate::tools::planner::PlannerTool::new(
        planner_handle.clone(),
    )));

    let channels = Arc::new(RwLock::new(HashMap::<String, Arc<dyn Channel>>::new()));
    let plugin_manager = init_plugin_manager(
        config,
        tool_registry.clone(),
        model_router,
        channels.clone(),
        task_registry,
        &paths,
    )
    .await?;
    let canvas_manager = Arc::new(CanvasManager::new());
    let channel_extensions = Arc::new(RwLock::new(ChannelExtensionRegistry::new()));

    Ok(ToolsInit {
        mcp_manager,
        connector_manager,
        mcp_event_rx,
        approval_queue,
        ask_queue,
        memory_manager_holder,
        tool_registry,
        computer_adapter,
        computer_recording: recording,
        computer_allow_apps: allow_apps,
        computer_authority: desktop_authority,
        planner_handle,
        plugin_manager,
        canvas_manager,
        channels,
        channel_extensions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::hooks::ToolPolicyDecision;
    use serde_json::json;

    fn config() -> GatewayConfig {
        GatewayConfig::default()
    }

    /// The whole point of the knobs: an upgrade that changes nothing in its
    /// config must compose nothing.
    #[tokio::test]
    async fn no_knob_means_the_bridge_bundle_comes_back_untouched() {
        let hooks = with_security_hooks(&config(), ToolHooks::new());
        let decision = hooks
            .run_policy("shell", &json!({"command": "rm -rf /"}), &Default::default())
            .await;
        assert!(
            decision.is_allow(),
            "nothing is installed by default, so nothing has an opinion: {decision:?}"
        );
    }

    #[tokio::test]
    async fn enabling_shell_safety_installs_it() {
        let mut config = config();
        config.security.shell_safety = true;
        let hooks = with_security_hooks(&config, ToolHooks::new());

        let decide = async |command: &str| {
            hooks
                .run_policy("shell", &json!({ "command": command }), &Default::default())
                .await
        };
        assert!(decide("rm -rf /").await.is_deny(), "dangerous patterns are refused");
        assert!(decide("sudo reboot").await.is_needs_approval(), "risk asks");
        assert!(decide("ls -la").await.is_allow(), "a safe binary is cleared");
    }

    #[tokio::test]
    async fn enabling_the_interceptor_installs_it() {
        let mut config = config();
        config.security.sandbox_interceptor = true;
        let hooks = with_security_hooks(&config, ToolHooks::new());
        let decision = hooks
            .run_policy("shell", &json!({"command": "rm -rf ./build"}), &Default::default())
            .await;
        assert!(
            decision.is_deny(),
            "the default set blocks the bare name, not just rm -rf /: {decision:?}"
        );
    }

    /// Order, and the reason for it: a built-in ask must not stand in front of
    /// an operator's own deny.
    #[tokio::test]
    async fn an_operator_deny_is_not_masked_by_a_built_in_ask() {
        let base = ToolHooks::new().policy(|_, _, _| async {
            ToolPolicyDecision::Deny {
                reason: "operator says no".to_string(),
            }
        });
        let mut config = config();
        config.security.shell_safety = true;

        let decision = with_security_hooks(&config, base)
            .run_policy("shell", &json!({ "command": "sudo reboot" }), &Default::default())
            .await;
        assert!(decision.is_deny(), "the bridge's deny must win: {decision:?}");
    }

    /// And the other direction: a built-in deny is authoritative even after
    /// the bridge has claimed the call.
    #[tokio::test]
    async fn a_built_in_deny_beats_a_bridge_claim() {
        let base = ToolHooks::new().policy(|_, _, _| async { ToolPolicyDecision::AllowByHook });
        let mut config = config();
        config.security.shell_safety = true;

        let decision = with_security_hooks(&config, base)
            .run_policy("shell", &json!({ "command": "rm -rf /" }), &Default::default())
            .await;
        assert!(decision.is_deny(), "a claim does not short-circuit the fold: {decision:?}");
    }
}
