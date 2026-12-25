//! End-to-End WebSocket Tests
//!
//! Simulates a complete frontend client connecting via WebSocket.

pub use std::collections::VecDeque;
pub use std::path::Path;
use std::sync::Arc;
pub use std::time::Duration;

pub use futures_util::{SinkExt, StreamExt};
pub use serde_json::json;
pub use serial_test::serial;
pub use syscity::dirs::SyscityPaths;
pub use syscity::gateway::protocol::AuthMode;
pub use syscity::gateway::{Gateway, GatewayConfig, GatewayOptions};
pub use syscity::model_router::{ProviderConfig, ProviderType};
pub use syscity::providers::{
    mock::MockProvider, FunctionCall, Message as ProviderMessage, Role, ToolCall,
};
pub use tokio::time::timeout;
pub use tokio_tungstenite::{
    connect_async, connect_async_with_config, tungstenite::protocol::Message,
    tungstenite::protocol::WebSocketConfig,
};
use tracing_subscriber::EnvFilter;

// ── Type Aliases
// ──────────────────────────────────────────────────────────────

pub type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
pub type WsWrite = futures_util::stream::SplitSink<WsStream, Message>;
pub type WsRead = futures_util::stream::SplitStream<WsStream>;

// ── API Key Discovery
// ─────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct LocalProviderConfig {
    pub name: String,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub is_anthropic: bool,
}

/// Parse API configuration from `start_local_*.sh` shell scripts.
pub fn discover_local_providers() -> Vec<LocalProviderConfig> {
    let mut providers = Vec::new();
    let scripts = ["start-local-qwen.sh", "start-local-kimi.sh"];

    for script in &scripts {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(script);
        if !path.exists() {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&path) {
            let mut api_key = None;
            let mut base_url = None;
            let mut model = None;
            let mut is_anthropic = false;

            for line in content.lines() {
                let line = line.trim();
                if line.starts_with("export SYSCITY_API_KEY=") {
                    api_key = line
                        .split('=')
                        .nth(1)
                        .map(|s| s.trim().trim_matches('"').to_string());
                }
                if line.starts_with("export SYSCITY_BASE_URL=") {
                    base_url = line
                        .split('=')
                        .nth(1)
                        .map(|s| s.trim().trim_matches('"').to_string());
                }
                if line.starts_with("export SYSCITY_MODEL=") {
                    model = line
                        .split('=')
                        .nth(1)
                        .map(|s| s.trim().trim_matches('"').to_string());
                }
                if line.starts_with("export SYSCITY_IS_ANTHROPIC=") {
                    is_anthropic = line.contains("true");
                }
            }

            // Default model if not specified in script
            let mdl = model.unwrap_or_else(|| "gpt-4o-mini".to_string());

            if let (Some(key), Some(url)) = (api_key, base_url) {
                let name = if script.contains("qwen") {
                    "qwen".to_string()
                } else if script.contains("kimi") {
                    "kimi".to_string()
                } else {
                    "local".to_string()
                };
                providers.push(LocalProviderConfig {
                    name,
                    api_key: key,
                    base_url: url,
                    model: mdl,
                    is_anthropic,
                });
            }
        }
    }

    providers
}

pub fn pick_test_provider() -> Option<LocalProviderConfig> {
    if let (Ok(key), Ok(name)) = (
        std::env::var("SYSCITY_TEST_PROVIDER_KEY"),
        std::env::var("SYSCITY_TEST_PROVIDER"),
    ) {
        let base_url = std::env::var("SYSCITY_TEST_BASE_URL").unwrap_or_default();
        let model =
            std::env::var("SYSCITY_TEST_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());
        let is_anthropic = name == "anthropic" || name == "kimi";
        return Some(LocalProviderConfig {
            name,
            api_key: key,
            base_url,
            model,
            is_anthropic,
        });
    }

    discover_local_providers().into_iter().next()
}

#[allow(dead_code)]
pub fn skip_if_no_provider() -> Option<LocalProviderConfig> {
    let provider = pick_test_provider();
    if provider.is_none() {
        eprintln!(
            "Skipping LLM test: no provider configured. Set SYSCITY_TEST_PROVIDER_KEY + \
             SYSCITY_TEST_PROVIDER env vars, or create start-local-*.sh scripts in the project \
             root."
        );
    }
    provider
}

// ── Capability Probes
// ─────────────────────────────────────────────────────────

/// Whether this process can actually capture the screen on macOS.
///
/// A Mac does not grant Screen Recording by default: the *binary* that calls
/// `screencapture` needs the permission, so `cargo test` from a fresh terminal
/// (or over SSH, or a CI runner) gets
///
///   screencapture: could not create image from display
///
/// and `macos_screenshot` dutifully reports the tool error. The screenshot E2E
/// tests then fail on a missing `data` object — which reads exactly like a
/// product regression, and cost a debugging session before anyone ran
/// `screencapture` by hand.
///
/// Probed, not assumed: one `screencapture` into a temp file is the only
/// reliable signal (the TCC database is not readable without Full Disk Access,
/// and `CGPreflightScreenCaptureAccess` is not exposed here).
pub fn macos_screen_capture_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        if !cfg!(target_os = "macos") {
            return false;
        }
        let probe =
            std::env::temp_dir().join(format!("syscity_screen_probe_{}.png", std::process::id()));
        let _ = std::fs::remove_file(&probe);
        // stderr is captured, not inherited: `screencapture` prints
        // "could not create image from display" on every non-permitted run,
        // which would otherwise appear interleaved with the test output and
        // look like a tool failure rather than a probe result.
        let ok = std::process::Command::new("/usr/sbin/screencapture")
            .arg("-x")
            .arg(&probe)
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let produced = std::fs::metadata(&probe)
            .map(|m| m.len() > 0)
            .unwrap_or(false);
        let _ = std::fs::remove_file(&probe);
        ok && produced
    })
}

/// Skip the calling test unless the platform can really screenshot.
///
/// Every screenshot E2E asserts on the tool's result payload; without Screen
/// Recording that payload cannot exist, so running them would report a product
/// bug that is really a permission the test runner does not have. The skip is
/// loud, and returning `false` lets the caller `return` before building a
/// gateway at all.
pub fn skip_if_no_screen_capture() -> bool {
    if macos_screen_capture_available() {
        return true;
    }
    eprintln!(
        "Skipping screenshot E2E test: `screencapture` cannot read the display. Grant Screen \
         Recording to the terminal/runner, or run on a host with a real session."
    );
    false
}

/// Whether `ffmpeg` is on this host, loudly skipped when it is not.
///
/// The screen-recording E2E spawns ffmpeg for real, so its absence is a
/// capability this host does not have rather than a defect in the code. The
/// message names the fix because the next reader will otherwise assume the
/// test simply does not exist.
pub fn skip_if_no_ffmpeg() -> Option<()> {
    let path = std::env::var("PATH").unwrap_or_default();
    let found = path
        .split(':')
        .any(|dir| !dir.is_empty() && std::path::Path::new(dir).join("ffmpeg").is_file());
    if found {
        return Some(());
    }
    eprintln!(
        "Skipping screen-recording E2E test: `ffmpeg` is not on PATH. Install it \
         (`brew install ffmpeg`) or run on a host that has it."
    );
    None
}

// ── Gateway Setup
// ─────────────────────────────────────────────────────────────

/// Keep the OS keyring out of the e2e run.
///
/// An integration test links the library built normally, so the library's own
/// `cfg(test)` guard does not apply and `probe_keyring()` would reach the
/// developer's real keychain — on macOS that is a password prompt, once per
/// run, before the first test even starts. The 0600 file store takes over, as
/// it does whenever the probe fails.
///
/// Called from every gateway the harness builds, so no test has to remember.
pub fn isolate_keyring() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("SYSCITY_DISABLE_KEYRING", "1"));
}

/// SQLite URL for a test database path, normalized for Windows separators.
pub fn test_sqlite_url(path: &std::path::Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    format!("sqlite:{path}")
}

pub fn test_config(port: u16, with_provider: bool) -> GatewayConfig {
    isolate_keyring();
    let mut config = GatewayConfig::default();
    config.host = "127.0.0.1".to_string();
    config.port = port;
    config.storage.storage_type = "sqlite".to_string();
    let db_path = std::env::temp_dir().join(format!("syscity_e2e_ws_test_{}.db", port));
    let _ = std::fs::remove_file(&db_path);
    config.storage.database_url = Some(test_sqlite_url(&db_path));
    config.security.auth_mode = AuthMode::None;
    // The simulator connects as an anonymous local client and exercises
    // admin-tier commands (`/mcp`, `/debug`) — `commands.execute` routes those
    // to the admin scope. Anonymous access no longer carries `admin` by
    // default, so the harness opts in explicitly, which is the documented way
    // to run a fully-capable local client.
    config.security.local_scopes = vec![
        "chat".to_string(),
        "read".to_string(),
        "write".to_string(),
        "admin".to_string(),
    ];
    config.plugins.enabled = false;
    config.channels.clear();
    config.vector_memory.enabled = false;

    if with_provider {
        if let Some(provider) = pick_test_provider() {
            let provider_type = if provider.is_anthropic {
                ProviderType::Anthropic
            } else {
                ProviderType::OpenAi
            };
            let provider_config = ProviderConfig {
                provider_type,
                models: vec![provider.model.clone()],
                default_model: provider.model.clone(),
                api_key: provider.api_key.into(),
                api_keys: vec![],
                auth_profile: None,
                oauth: None,
                base_url: if provider.base_url.is_empty() {
                    None
                } else {
                    Some(provider.base_url)
                },
                timeout: Duration::from_secs(60),
                max_retries: 3,
                retry_delay_ms: 1000,
                cache_ttl: None,
            };
            config
                .providers
                .insert(provider.name.clone(), provider_config);
            config.model_provider = provider.name;
            config.model = provider.model;
        }
    }
    config
}

// ── Gateway startup ─────────────────────────────────────────────
//
// e2e tests spawn an in-process gateway whose `info!`/`warn!` logs would
// otherwise go nowhere (tests install no tracing subscriber). We install a
// buffered subscriber once per process: it captures gateway logs (bounded)
// and only dumps them to stderr when a gateway fails to start, so a CI
// failure shows the failing startup step instead of a bare timeout panic.
// `RUST_LOG` widens the default `warn,syscity=info` filter.

/// Startup wait window — 30s, aligned with the SQLite pool `acquire_timeout`
/// in `DelegationTaskStore` so a contended pool connection cannot outlive the
/// wait and read as a spurious "did not start" failure.
pub const GATEWAY_START_TIMEOUT: Duration = Duration::from_secs(30);

/// Ask the OS for a free TCP port (bind to :0, read the assignment, release).
///
/// E2E tests used to hardcode ports in the 40xxx/41xxx range. On Linux that
/// band sits inside the ephemeral port range (`net.ipv4.ip_local_port_range`
/// is `32768 60999` on GitHub's runners), so *any* outgoing connection in the
/// process — a wiremock client, a provider probe, a leftover socket — can take
/// the number first and the gateway bind then fails with EADDRINUSE. It never
/// reproduced on macOS, whose ephemeral range starts at 49152, which is why
/// these flaked in CI only. Nothing hardcodes a port now.
///
/// The brief release-then-rebind race is preferable to the certain collision.
pub fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("binding 127.0.0.1:0 for an ephemeral port");
    listener
        .local_addr()
        .expect("local_addr on a just-bound listener")
        .port()
}

/// Cap on captured log bytes. Bounds memory in long-running chat tests while
/// keeping the tail (the part relevant to a failure) available.
const LOG_BUFFER_CAP: usize = 4 * 1024 * 1024;

/// Global captured tracing output, appended by `CaptureWriter`.
static LOG_BUFFER: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());

/// `io::Write` sink that appends into `LOG_BUFFER`, keeping at most
/// `LOG_BUFFER_CAP` bytes (dropping the head when full).
#[derive(Clone, Default)]
struct CaptureWriter;

impl std::io::Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = match LOG_BUFFER.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.len() >= LOG_BUFFER_CAP {
            guard.clear();
            guard.extend_from_slice(b"[logs truncated: capture buffer full]\n");
        }
        let available = LOG_BUFFER_CAP.saturating_sub(guard.len());
        let take = buf.len().min(available);
        guard.extend_from_slice(&buf[..take]);
        if take < buf.len() {
            guard.extend_from_slice(b"[logs truncated]\n");
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Install the buffered tracing subscriber once. Idempotent across the
/// parallel test processes' threads (a second `try_init` is a no-op).
fn init_test_tracing() {
    let filter = match EnvFilter::try_from_default_env() {
        Ok(filter) => filter,
        Err(_) => EnvFilter::new("warn,syscity=info"),
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        // `with_writer` accepts a closure returning a `Write`; each returned
        // writer appends into the shared `LOG_BUFFER` via `CaptureWriter`.
        .with_writer(|| CaptureWriter)
        .with_ansi(false)
        .try_init();
}

/// Print captured logs to stderr and clear the buffer. Called only when a
/// gateway fails to start, so the failing startup step is visible in CI.
pub fn dump_captured_logs() {
    let mut guard = match LOG_BUFFER.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let captured = std::mem::take(&mut *guard);
    drop(guard);
    if captured.is_empty() {
        return;
    }
    eprint!(
        "--- captured tracing logs (set RUST_LOG to widen filter) ---\n{}",
        String::from_utf8_lossy(&captured)
    );
    eprintln!("--- end captured logs ---");
}

/// Spawn `gateway.start()` in a task and wait for its WS listener to accept
/// connections.
///
/// `start()`'s `Result` is captured over a oneshot channel so a timeout can
/// distinguish "start() returned Err (step N)" from "start() still running",
/// and any captured gateway logs are dumped before panicking.

/// Answer tool approvals the way an interactive UI does.
///
/// Tools that advertise `requires_approval` are gated wherever a question can
/// reach a human, and these gateways carry a question queue — so without an
/// approver a turn waits for a decision while the test waits for `chat.final`,
/// and the failure reads as a timeout rather than as a missing approver.
/// Approving everything is what a permissive user at a UI does; the call still
/// travels through the queue and its audit entry, so the gate is exercised
/// rather than bypassed.
fn spawn_auto_approver(port: u16) {
    tokio::spawn(async move {
        let mut client = FrontendSimulator::connect(port).await;
        loop {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let frame = client
                .request("approvals.list", serde_json::json!({}))
                .await;
            // The envelope carries `payload`, not `result` — reading the wrong
            // field is how the first version of this approved nothing while
            // polling faithfully.
            let pending = frame
                .get("payload")
                .and_then(|r| r.get("approvals"))
                .and_then(|a| a.as_array())
                .cloned()
                .unwrap_or_default();
            for item in pending {
                if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                    client
                        .request("approvals.approve", serde_json::json!({ "id": id }))
                        .await;
                }
            }
        }
    });
}

pub async fn start_gateway_and_wait(port: u16, gateway: Gateway) {
    start_gateway_and_wait_opts(port, gateway, true).await;
}

/// Start a gateway and wait for the WS listener, optionally spawning the
/// auto-approver. Tests that assert on the approval flow itself (the
/// `approval.required` event, deny blocking the turn) must pass `false` —
/// an auto-approver would resolve the request before the test sees it.
pub async fn start_gateway_and_wait_opts(port: u16, gateway: Gateway, auto_approve: bool) {
    init_test_tracing();

    // Tests run sequentially and each gateway is intentionally left running
    // while its test finishes. Keep at most one alive: otherwise ~150 leaked
    // gateways exhaust SQLite locks/file descriptors on macOS runners and
    // later tests fail with EAGAIN ("Resource temporarily unavailable").
    static ACTIVE: std::sync::OnceLock<tokio::sync::Mutex<Option<Arc<Gateway>>>> =
        std::sync::OnceLock::new();
    let active = ACTIVE.get_or_init(|| tokio::sync::Mutex::new(None));
    if let Some(previous) = active.lock().await.take() {
        let _ = previous.stop().await;
    }
    let gateway = Arc::new(gateway);
    *active.lock().await = Some(gateway.clone());

    let url = format!("ws://127.0.0.1:{}/ws", port);
    let (started_tx, mut started_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let result = gateway.start().await;
        let _ = started_tx.send(result);
    });

    let deadline = tokio::time::Instant::now() + GATEWAY_START_TIMEOUT;
    let mut last_connect_err = None;
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_secs(5), connect_async(&url)).await {
            Ok(Ok(_)) => {
                // Every test gateway gets one, so a chat that needs an approval
                // to keep going is not mistaken for a hang.
                if auto_approve {
                    spawn_auto_approver(port);
                }
                return;
            }
            Ok(Err(e)) => last_connect_err = Some(e.to_string()),
            Err(_) => last_connect_err = Some("connect timed out".to_string()),
        }
        // If `start()` already returned (typically a fast failure like a bind
        // error), report it now instead of polling for the full window.
        if let Ok(started) = started_rx.try_recv() {
            panic_gateway_start(Some(started), &last_connect_err);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Deadline reached without a listener. Report whether `start()` has
    // returned in the meantime, or is still running.
    match started_rx.try_recv() {
        Ok(started) => panic_gateway_start(Some(started), &last_connect_err),
        Err(_) => panic_gateway_start(None, &last_connect_err),
    }
}

/// Panic with a diagnostic distinguishing `start()`'s result from "still
/// running", dumping any captured gateway logs.
fn panic_gateway_start(
    started: Option<syscity::Result<()>>,
    last_connect_err: &Option<String>,
) -> ! {
    let mut msg = format!("Gateway startup failed (last connect error: {:?})", last_connect_err);
    match started {
        Some(Ok(())) => {
            msg.push_str("; gateway.start() returned Ok but never bound the WS listener")
        }
        Some(Err(e)) => msg.push_str(&format!("; gateway.start() returned an error: {e}")),
        None => msg.push_str(&format!(
            "; gateway.start() is still running after the {}-second wait window",
            GATEWAY_START_TIMEOUT.as_secs()
        )),
    }
    dump_captured_logs();
    panic!("{msg}");
}

/// Layout root every e2e gateway gets: a temp dir, created once per process.
///
/// Without it a gateway derives its layout from `SYSCITY_HOME` / `~/.syscity`,
/// so the suite writes into the developer's real state — sessions, memory, and
/// anything a test persists. CI cannot catch that (a fresh container has no real
/// `~/.syscity` to damage); locally it surfaces as the *next* run behaving
/// differently, which is how a provider credential written by one run kept
/// authorizing the provider in the following one.
///
/// Shared across tests rather than per-test: every test already shares a
/// process, and per-test roots would mean threading a handle through each
/// helper. The cost is that a persisted value outlives its test, so tests
/// asserting "nothing stored yet" must key on a name only they use (see
/// `provider_oauth_tests`).
pub fn test_paths_root() -> Arc<SyscityPaths> {
    static ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let root = ROOT.get_or_init(|| tempfile::tempdir().expect("temp layout root for e2e"));
    let paths = Arc::new(SyscityPaths::from_root(root.path()));

    // Publish it as the process default as well, so tools calling the `dirs::…`
    // free functions (rather than taking the gateway's paths) agree with it.
    // Another test target may have installed one already; the gateways below get
    // theirs explicitly either way.
    let _already_installed = syscity::dirs::set_default_paths(paths.clone());

    paths
}

/// Name and arguments for the host's general-purpose command tool.
///
/// The shell tool is `/bin/sh` on Unix; Windows exposes PowerShell through its
/// own tool. Tests that need a real command use this pair so the same journey
/// runs on every CI platform.
pub fn shell_tool_name() -> &'static str {
    if cfg!(windows) {
        "windows_powershell"
    } else {
        "shell"
    }
}

pub fn shell_tool_arguments(command: &str) -> serde_json::Value {
    if cfg!(windows) {
        json!({ "script": command })
    } else {
        json!({ "command": command })
    }
}

/// A command that writes `content` to `path` with the host command tool.
pub fn shell_write_command(path: &std::path::Path, content: &str) -> String {
    if cfg!(windows) {
        // Use the full path with forward slashes: PowerShell treats it as one
        // literal argument, avoiding escaping differences between hosts.
        let path = path.to_string_lossy().replace('\\', "/");
        format!("Set-Content -LiteralPath '{}' -Value '{}'", path, content)
    } else {
        format!("echo {} > '{}'", content, path.display())
    }
}

/// Command that prints exact text (used by shell hooks returning JSON).
pub fn shell_print_command(text: &str) -> String {
    if cfg!(windows) {
        format!("Write-Output '{}'", text.replace('\'', "''"))
    } else {
        format!("printf '%s' '{}'", text.replace('\'', "'\\''"))
    }
}

/// Command that appends exact text to a file.
pub fn shell_append_command(path: &std::path::Path, text: &str) -> String {
    if cfg!(windows) {
        let path = path.to_string_lossy().replace('\\', "/");
        format!("Add-Content -LiteralPath '{}' -Value '{}'", path, text.replace('\'', "''"))
    } else {
        format!("printf '%s' '{}' >> '{}'", text.replace('\'', "'\\''"), path.display())
    }
}

/// Command that reads a file (used by goal conditions).
pub fn shell_read_command(path: &str) -> String {
    if cfg!(windows) {
        format!("Get-Content -Raw -LiteralPath '{}'", path.replace('\'', "''"))
    } else {
        format!("cat '{}'", path.replace('\'', "'\\''"))
    }
}

/// A failing command that sleeps first, keeping a goal alive for one round.
pub fn shell_sleep_fail_command(seconds: u64) -> String {
    if cfg!(windows) {
        format!("Start-Sleep -Seconds {seconds}; exit 1")
    } else {
        format!("sleep {seconds}; exit 1")
    }
}

/// Command that prints `count` copies of `ch` followed by a newline.
pub fn shell_repeat_line_command(ch: char, count: usize) -> String {
    if cfg!(windows) {
        format!("Write-Output ('{}' * {count})", ch)
    } else {
        format!("head -c {count} /dev/zero | tr '\\0' '{ch}'; echo")
    }
}

/// Build a gateway that cannot touch the real `~/.syscity`.
///
/// Every e2e gateway goes through here — `Gateway::new` would resolve the real
/// home (see [`test_paths_root`]).
pub async fn new_test_gateway(config: GatewayConfig) -> Gateway {
    isolate_keyring();
    Gateway::with_options(
        config,
        None,
        GatewayOptions {
            paths: Some(test_paths_root()),
            ..Default::default()
        },
    )
    .await
    .expect("Failed to create test gateway")
}

pub async fn start_test_gateway(port: u16, with_provider: bool) {
    let config = test_config(port, with_provider);
    let gateway = new_test_gateway(config).await;
    start_gateway_and_wait(port, gateway).await;
}

/// Register a mock provider instance and its owned model so routing resolves
/// `model_id` -> the "mock" provider (the provider owns its models now; there
/// are no aliases).
pub async fn register_mock_provider_with_model(
    router: &std::sync::Arc<syscity::model_router::ModelRouter>,
    mock: MockProvider,
    model_id: &str,
) {
    router
        .add_provider_instance("mock", std::sync::Arc::new(mock))
        .await
        .expect("Failed to register mock provider");
    router
        .model_catalog
        .add_source(Box::new(syscity::model_router::model_catalog::StaticModelSource::new(
            "mock",
            vec![("mock".to_string(), model_id.to_string())],
        )))
        .await;
    let _ = router.model_catalog.discover().await;
}

/// Start a test Gateway with a programmable MockProvider injected.
///
/// The `mock` is pre-configured with responses (sequence or callback) and
/// registered as the default provider under the name "mock".
pub async fn start_test_gateway_with_mock(port: u16, mock: MockProvider) {
    let mut config = test_config(port, false);
    config.model_provider = "mock".to_string();
    config.model = "mock-model".to_string();

    let gateway = new_test_gateway(config).await;

    let router = gateway.model_router();
    // Register the mock provider and its owned model so routing resolves
    // "mock-model" -> mock provider.
    register_mock_provider_with_model(&router, mock, "mock-model").await;

    start_gateway_and_wait(port, gateway).await;
}

// ── Mock Provider Builders ───────────────────────────────────────────────────

/// Build a MockProvider that drives a two-turn tool conversation.
///
/// First turn emits a `ToolCall` for `expected_tool` (arguments `{}`).
/// Second turn returns a final answer after seeing the tool result.
/// Handles NOCACHE cache-check prompts automatically.
pub fn tool_mock_provider(expected_tool: &str) -> MockProvider {
    let tool = expected_tool.to_string();
    MockProvider::new().with_callback(move |messages| {
        if messages.len() == 1 && messages[0].content.contains("NOCACHE") {
            return ProviderMessage::assistant("NOCACHE");
        }
        let has_tool_result = messages.iter().any(|m| m.role == Role::Tool);
        if has_tool_result {
            return ProviderMessage::assistant("Done! I've completed the task.");
        }
        ProviderMessage::assistant("I'll help with that.").with_tool_calls(vec![ToolCall {
            id: "call_1".to_string(),
            call_type: "function".to_string(),
            function: FunctionCall {
                name: tool.clone(),
                arguments: "{}".to_string(),
            },
            index: None,
            result: None,
        }])
    })
}

/// Build a MockProvider for simple LLM streaming tests.
///
/// Returns a fixed response for normal prompts.
/// Handles NOCACHE cache-check prompts automatically.
pub fn llm_mock_provider_for_streaming() -> MockProvider {
    MockProvider::new().with_callback(|messages| {
        if messages.len() == 1 && messages[0].content.contains("NOCACHE") {
            return ProviderMessage::assistant("NOCACHE");
        }
        ProviderMessage::assistant("pong-from-llm")
    })
}

/// Build a MockProvider for LLM tool-invocation tests.
///
/// First turn emits a `ToolCall` for the given tool name.
/// Second turn returns a final answer after seeing the tool result.
/// Handles NOCACHE cache-check prompts automatically.
pub fn llm_mock_provider_for_tool(tool_name: &str) -> MockProvider {
    let tool = tool_name.to_string();
    MockProvider::new().with_callback(move |messages| {
        if messages.len() == 1 && messages[0].content.contains("NOCACHE") {
            return ProviderMessage::assistant("NOCACHE");
        }
        let has_tool_result = messages.iter().any(|m| m.role == Role::Tool);
        if has_tool_result {
            return ProviderMessage::assistant("Done!");
        }
        ProviderMessage::assistant("Let me check that.").with_tool_calls(vec![ToolCall {
            id: "call_1".to_string(),
            call_type: "function".to_string(),
            function: FunctionCall {
                name: tool.clone(),
                arguments: "{}".to_string(),
            },
            index: None,
            result: None,
        }])
    })
}

// ── Frontend Simulator
// ────────────────────────────────────────────────────────

/// Simulates a web frontend connected over WebSocket.
pub struct FrontendSimulator {
    pub write: WsWrite,
    pub read: WsRead,
    pub session_id: Option<String>,
    event_buffer: VecDeque<serde_json::Value>,
}

impl FrontendSimulator {
    pub async fn connect(port: u16) -> Self {
        Self::connect_url(format!("ws://127.0.0.1:{}/ws", port)).await
    }

    /// Connect with a short-lived upgrade ticket in the query string — the
    /// flow the REST `/api/v1/ws-ticket` endpoint exists for.
    pub async fn connect_with_ticket(port: u16, ticket: &str) -> Self {
        Self::connect_url(format!("ws://127.0.0.1:{}/ws?ticket={}", port, ticket)).await
    }

    /// Connect to an explicit WS URL with the shared token in **both** the
    /// upgrade query string and the handshake frame — under `AuthMode::Token`
    /// the gateway validates the upgrade and then re-validates the frame
    /// (`ws/handshake.rs::resolve_token_auth`), so a token-mode client must
    /// present it twice.
    pub async fn connect_token(port: u16, token: &str) -> Self {
        Self::connect_url_with_auth(
            format!("ws://127.0.0.1:{}/ws?token={}", port, token),
            json!({ "token": token }),
        )
        .await
    }

    /// Connect to an explicit WS URL and complete the `connect` handshake.
    pub async fn connect_url(url: String) -> Self {
        Self::connect_url_with_auth(url, json!({})).await
    }

    /// Connect with an explicit `auth` payload in the handshake frame.
    async fn connect_url_with_auth(url: String, auth: serde_json::Value) -> Self {
        // 0.30 made `WebSocketConfig` non-exhaustive, so it can only be built
        // through these setters rather than a struct literal. Both sizes are
        // 128 MB — large enough for a screenshot's base64 in one message.
        let config = WebSocketConfig::default()
            .max_frame_size(Some(128 << 20))
            .max_message_size(Some(128 << 20));
        let (ws_stream, _) = connect_async_with_config(&url, Some(config), false)
            .await
            .expect("Failed to connect to WebSocket");
        let (mut write, mut read) = ws_stream.split();

        let connect_req = json!({
            "type": "req",
            "id": "connect-1",
            "method": "connect",
            "params": {
                "protocol_version": 1,
                "scopes": ["chat", "read", "write", "admin"],
                "auth": auth
            }
        });
        write
            .send(Message::Text(connect_req.to_string().into()))
            .await
            .unwrap();

        let msg = read.next().await.unwrap().unwrap();
        let response: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert!(
            response.get("ok").and_then(|v| v.as_bool()) == Some(true),
            "Handshake failed: {:?}",
            response.get("error")
        );

        Self {
            write,
            read,
            session_id: None,
            event_buffer: VecDeque::new(),
        }
    }

    /// Send a frame without waiting for its response — for tests that need a
    /// burst rather than a round trip.
    pub async fn send_raw_frame(&mut self, frame: &str) {
        let _ = self
            .write
            .send(Message::Text(frame.to_string().into()))
            .await;
    }

    /// Read the next `res` frame, or `None` when the connection ends.
    pub async fn read_response(&mut self) -> Option<serde_json::Value> {
        timeout(Duration::from_secs(5), async {
            while let Some(msg) = self.read.next().await {
                let Ok(msg) = msg else { return None };
                if let Message::Text(text) = msg {
                    if let Ok(frame) = serde_json::from_str::<serde_json::Value>(&text) {
                        if frame.get("type").and_then(|v| v.as_str()) == Some("res") {
                            return Some(frame);
                        }
                        self.event_buffer.push_back(frame);
                    }
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
    }

    /// Send a raw text frame and read the next `res` frame.
    ///
    /// For protocol-abuse tests: the point is what the gateway sends *back* to
    /// a frame it cannot parse.
    pub async fn send_raw_and_read_response(&mut self, frame: &str) -> serde_json::Value {
        self.write
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
        timeout(Duration::from_secs(10), async {
            while let Some(msg) = self.read.next().await {
                if let Message::Text(text) = msg.unwrap() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                        if v.get("type").and_then(|t| t.as_str()) == Some("res") {
                            return v;
                        }
                    }
                }
            }
            panic!("connection closed before answering the frame");
        })
        .await
        .expect("timed out waiting for a response to a malformed frame")
    }

    pub async fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let req_id = format!("req-{}", uuid::Uuid::new_v4());
        let req = json!({
            "type": "req",
            "id": &req_id,
            "method": method,
            "params": params,
        });
        self.write
            .send(Message::Text(req.to_string().into()))
            .await
            .unwrap();

        let resp = timeout(Duration::from_secs(10), async {
            while let Some(msg) = self.read.next().await {
                let msg = msg.unwrap();
                if let Message::Text(text) = msg {
                    if let Ok(frame) = serde_json::from_str::<serde_json::Value>(&text) {
                        if frame.get("type").and_then(|v| v.as_str()) == Some("res")
                            && frame.get("id").and_then(|v| v.as_str()) == Some(&req_id)
                        {
                            return frame;
                        }
                        self.event_buffer.push_back(frame);
                    }
                }
            }
            panic!("WebSocket closed before response received");
        })
        .await
        .expect("Timeout waiting for response");

        resp
    }

    pub async fn wait_for_event(
        &mut self,
        event_name: &str,
        timeout_secs: u64,
    ) -> Option<serde_json::Value> {
        for i in 0..self.event_buffer.len() {
            if self.event_buffer[i].get("type").and_then(|v| v.as_str()) == Some("event")
                && self.event_buffer[i].get("event").and_then(|v| v.as_str()) == Some(event_name)
            {
                let event = self.event_buffer.remove(i).unwrap();
                return event.get("payload").cloned();
            }
        }

        let result = timeout(Duration::from_secs(timeout_secs), async {
            while let Some(msg) = self.read.next().await {
                let msg = msg.unwrap();
                if let Message::Text(text) = msg {
                    if let Ok(frame) = serde_json::from_str::<serde_json::Value>(&text) {
                        if frame.get("type").and_then(|v| v.as_str()) == Some("event") {
                            if frame.get("event").and_then(|v| v.as_str()) == Some(event_name) {
                                return frame.get("payload").cloned();
                            }
                        }
                        self.event_buffer.push_back(frame);
                    }
                }
            }
            None
        })
        .await;

        result.unwrap_or(None)
    }

    #[allow(dead_code)]
    pub async fn collect_events(
        &mut self,
        event_name: &str,
        timeout_secs: u64,
    ) -> Vec<serde_json::Value> {
        let result = timeout(Duration::from_secs(timeout_secs), async {
            let mut events = Vec::new();
            while let Some(msg) = self.read.next().await {
                let msg = msg.unwrap();
                if let Message::Text(text) = msg {
                    if let Ok(event) = serde_json::from_str::<serde_json::Value>(&text) {
                        if event.get("type").and_then(|v| v.as_str()) == Some("event") {
                            if event.get("event").and_then(|v| v.as_str()) == Some(event_name) {
                                if let Some(payload) = event.get("payload").cloned() {
                                    events.push(payload);
                                }
                            }
                        }
                    }
                }
            }
            events
        })
        .await;

        result.unwrap_or_default()
    }

    pub async fn create_session(&mut self) -> String {
        let resp = self.request("sessions.create", json!({})).await;
        assert!(
            resp.get("ok").and_then(|v| v.as_bool()) == Some(true),
            "sessions.create failed: {:?}",
            resp.get("error")
        );
        let sid = resp
            .get("payload")
            .unwrap()
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        self.session_id = Some(sid.clone());
        sid
    }

    pub async fn list_sessions(&mut self) -> Vec<serde_json::Value> {
        let resp = self.request("sessions.list", json!(null)).await;
        assert!(resp.get("ok").and_then(|v| v.as_bool()) == Some(true));
        resp.get("payload")
            .unwrap()
            .get("sessions")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    }

    pub async fn delete_session(&mut self, session_id: &str) {
        let resp = self
            .request("sessions.delete", json!({"session_id": session_id}))
            .await;
        assert!(resp.get("ok").and_then(|v| v.as_bool()) == Some(true));
    }

    pub async fn subscribe(&mut self, session_ids: Vec<String>) {
        let resp = self
            .request("sessions.subscribe", json!({"session_ids": session_ids}))
            .await;
        assert!(resp.get("ok").and_then(|v| v.as_bool()) == Some(true));
    }

    pub async fn unsubscribe(&mut self, session_ids: Vec<String>) {
        let resp = self
            .request("sessions.unsubscribe", json!({"session_ids": session_ids}))
            .await;
        assert!(resp.get("ok").and_then(|v| v.as_bool()) == Some(true));
    }

    pub async fn send_chat(&mut self, session_id: &str, message: &str) {
        let resp = self
            .request("chat.send", json!({"session_id": session_id, "message": message}))
            .await;
        assert!(resp.get("ok").and_then(|v| v.as_bool()) == Some(true));
    }

    pub async fn get_history(&mut self, session_id: &str) -> Vec<serde_json::Value> {
        let resp = self
            .request("chat.history", json!({"session_id": session_id}))
            .await;
        assert!(
            resp.get("ok").and_then(|v| v.as_bool()) == Some(true),
            "chat.history failed: {:?}",
            resp.get("error")
        );
        resp.get("payload")
            .unwrap()
            .get("messages")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    }

    pub async fn execute_command(&mut self, command: &str) -> serde_json::Value {
        self.request("commands.execute", json!({"command": command}))
            .await
    }
}

pub fn resp_payload(resp: &serde_json::Value) -> Option<&serde_json::Value> {
    resp.get("payload")
}

// ── Chat-Triggered Tool Test Helper
// ───────────────────────────────────────────

/// Helper: send a chat prompt and collect events, returning tool.result
/// payloads. The test passes as long as chat.final arrives within the timeout.
pub async fn run_tool_chat_test(
    port: u16,
    prompt: &str,
    expected_tool: &str,
) -> Vec<serde_json::Value> {
    if pick_test_provider().is_some() {
        start_test_gateway(port, true).await;
    } else {
        start_test_gateway_with_mock(port, tool_mock_provider(expected_tool)).await;
    }
    let mut client = FrontendSimulator::connect(port).await;

    let sid = client.create_session().await;
    client.subscribe(vec![sid.clone()]).await;

    client.send_chat(&sid, prompt).await;

    let result = timeout(Duration::from_secs(120), async {
        let mut tool_called = false;
        let mut tool_results = Vec::new();
        let mut chat_final = None;

        while let Some(msg) = client.read.next().await {
            let msg = msg.unwrap();
            if let Message::Text(text) = msg {
                if let Ok(event) = serde_json::from_str::<serde_json::Value>(&text) {
                    if event.get("type").and_then(|v| v.as_str()) == Some("event") {
                        let name = event.get("event").and_then(|v| v.as_str());
                        let payload = event.get("payload").cloned();
                        match name {
                            Some("tool.calling") => {
                                if let Some(ref p) = payload {
                                    if p.get("tool_name").and_then(|v| v.as_str())
                                        == Some(expected_tool)
                                    {
                                        tool_called = true;
                                    }
                                }
                            }
                            Some("tool.result") => {
                                if let Some(p) = payload {
                                    tool_results.push(p);
                                }
                            }
                            Some("chat.final") => {
                                chat_final = payload;
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        (tool_called, tool_results, chat_final)
    })
    .await;

    let (tool_called, tool_results, chat_final) =
        result.expect("Timed out waiting for chat.final event");
    assert!(
        tool_called,
        "Expected {} tool to be invoked, but it was not called",
        expected_tool
    );
    assert!(chat_final.is_some(), "Expected chat.final event within 120s");
    assert!(!tool_results.is_empty(), "Expected at least one tool.result event");
    for result in &tool_results {
        assert_eq!(
            result.get("tool_name").and_then(|v| v.as_str()),
            Some(expected_tool),
            "Expected tool_name to be {}, got {:?}",
            expected_tool,
            result.get("tool_name")
        );
        assert!(result.get("result").is_some(), "Expected result field in tool.result");
    }
    tool_results
}

mod admin_ws_tests;
mod agent_tests;
mod approval_journey_tests;
mod ask_user_tests;
#[cfg(feature = "browser")]
mod auth_tests;
mod browser_chat_tests;
mod channel_roundtrip_tests;
mod command_tests;
mod compaction_tests;
mod computer_calculator_tests;
mod computer_play_tests;
mod computer_resume_tests;
mod computer_run_tests;
mod computer_safety_tests;
mod computer_tests;
mod cron_journey_tests;
mod delegation_push_tests;
mod goal_tests;
mod harness_isolation_tests;
mod health_tests;
mod hooks_tests;
mod http_tests;
mod isolation_tests;
mod learning_loop_tests;
mod llm_chat_tests;
mod mcp_chat_tests;
mod mock_chat_tests;
mod planner_dag_tests;
mod planner_tests;
mod post_execute_tests;
mod protocol_tests;
mod provider_oauth_tests;
mod scheduler_journey_tests;
mod screen_recorder_tests;
mod session_tests;
mod skill_catalog_tests;
mod spill_tests;
mod tool_chat_tests;
#[cfg(feature = "vision")]
mod vision_tests;
mod workspace_tests;
mod write_guard_tests;

#[cfg(test)]
mod capability_probe_tests {
    /// The probe must be able to answer both ways.
    ///
    /// A capability probe that always returns `false` silently disables every
    /// test behind it — the same "passed by not running" failure the skip
    /// comment on the CI step warns about. This pins the shape: on macOS the
    /// probe runs `screencapture` for real, so its verdict must equal whether
    /// that command succeeds, and on other platforms it is unconditionally
    /// unavailable (those tests are `ignore`d there anyway).
    #[test]
    fn screen_capture_probe_matches_the_platform() {
        let available = super::macos_screen_capture_available();
        if cfg!(target_os = "macos") {
            // Compare against an independent invocation rather than asserting a
            // fixed value: a machine WITH permission must probe true, one
            // without must probe false. Both are correct; a constant is not.
            let probe = std::env::temp_dir()
                .join(format!("syscity_probe_check_{}.png", std::process::id()));
            let _ = std::fs::remove_file(&probe);
            let exit_ok = std::process::Command::new("/usr/sbin/screencapture")
                .arg("-x")
                .arg(&probe)
                .stderr(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            let produced = std::fs::metadata(&probe)
                .map(|m| m.len() > 0)
                .unwrap_or(false);
            let _ = std::fs::remove_file(&probe);
            assert_eq!(
                available,
                exit_ok && produced,
                "the probe disagreed with a direct screencapture run"
            );
        } else {
            assert!(!available, "non-macOS platforms cannot capture the screen");
        }
    }

    /// The skip helper returns the probe's verdict — the callers rely on
    /// `false` meaning "do not run", never "run anyway".
    #[test]
    fn skip_helper_follows_the_probe() {
        assert_eq!(super::skip_if_no_screen_capture(), super::macos_screen_capture_available());
    }
}
