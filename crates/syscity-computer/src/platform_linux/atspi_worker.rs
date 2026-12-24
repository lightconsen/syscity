//! Persistent AT-SPI semantic worker protocol and client.
//!
//! One long-lived Python/PyGObject worker speaks newline-delimited JSON over
//! stdin/stdout. Every read, look and mutation is a request with a request id
//! and deadline; a worker restart or D-Bus session change bumps the provider
//! generation, invalidating every token and look issued before it. No read
//! starts a fresh Python process.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use tracing::warn;

/// Backend name recorded in diagnostics and bindings.
pub const BACKEND_ATSPI_NATIVE: &str = "atspi_worker";
/// Legacy per-read pyatspi backend name.
pub const BACKEND_ATSPI_LEGACY: &str = "atspi_legacy_cli";
/// Default request deadline.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_millis(5_000);

/// Whether the native persistent AT-SPI path is enabled.
///
/// `SYSCITY_LINUX_NATIVE_ATSPI=0` forces the legacy reader.
pub fn native_atspi_enabled() -> bool {
    match std::env::var("SYSCITY_LINUX_NATIVE_ATSPI") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"),
        Err(_) => true,
    }
}

/// Environment prerequisites for the persistent AT-SPI worker.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtspiEnvironment {
    /// `DBUS_SESSION_BUS_ADDRESS`; never synthesized from another user's bus.
    pub bus_address: Option<String>,
    pub display: Option<String>,
    pub wayland_display: Option<String>,
    /// `None` means not probed locally (worker handshake decides).
    pub typelib_available: Option<bool>,
}

impl AtspiEnvironment {
    pub fn from_env() -> Self {
        Self {
            bus_address: std::env::var("DBUS_SESSION_BUS_ADDRESS")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            display: std::env::var("DISPLAY")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            wayland_display: std::env::var("WAYLAND_DISPLAY")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            typelib_available: probe_typelib(),
        }
    }

    /// Environment reasons the worker cannot run. Empty means environment
    /// prerequisites pass (the handshake still has to prove registry access).
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self
            .bus_address
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
        {
            problems.push("DBUS_SESSION_BUS_ADDRESS is not set".to_string());
        }
        if self
            .display
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
            && self
                .wayland_display
                .as_deref()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
        {
            problems.push("neither DISPLAY nor WAYLAND_DISPLAY is set".to_string());
        }
        if self.typelib_available == Some(false) {
            problems.push("Atspi-2.0 typelib was not found".to_string());
        }
        problems
    }
}

fn probe_typelib() -> Option<bool> {
    let mut dirs: Vec<std::path::PathBuf> = std::env::var_os("GI_TYPELIB_PATH")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    for base in [
        "/usr/lib/x86_64-linux-gnu/girepository-1.0",
        "/usr/lib/aarch64-linux-gnu/girepository-1.0",
        "/usr/lib64/girepository-1.0",
        "/usr/lib/girepository-1.0",
        "/usr/local/lib/girepository-1.0",
    ] {
        dirs.push(std::path::PathBuf::from(base));
    }
    if dirs.iter().any(|d| d.join("Atspi-2.0.typelib").is_file()) {
        Some(true)
    } else {
        Some(false)
    }
}

/// Exact selector for an application root. At least one criterion must be
/// present; all present criteria must match. There is deliberately no
/// "active", "focused" or fuzzy-title selector: a click aimed at app A must
/// never land in app B because B happened to be in front.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_pid: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessible_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_token: Option<String>,
    /// Exact application name (never substring/fuzzy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
}

impl RootSelector {
    pub fn by_pid(pid: i32) -> Self {
        Self {
            app_pid: Some(pid),
            ..Default::default()
        }
    }

    pub fn by_accessible_id(id: impl Into<String>) -> Self {
        Self {
            accessible_id: Some(id.into()),
            ..Default::default()
        }
    }

    pub fn by_window_token(token: impl Into<String>) -> Self {
        Self {
            window_token: Some(token.into()),
            ..Default::default()
        }
    }

    pub fn with_process_generation(mut self, generation: u64) -> Self {
        self.process_generation = Some(generation);
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.app_pid.is_none()
            && self.accessible_id.is_none()
            && self.window_token.is_none()
            && self.app_name.is_none()
        {
            return Err(
                "root selector needs an exact app_pid, accessible_id, window_token or app_name"
                    .to_string(),
            );
        }
        Ok(())
    }
}

/// Raw worker operations. All operations are token-bound; no operation takes
/// screen coordinates or key events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkerOp {
    Hello,
    ResolveApp {
        selector: RootSelector,
    },
    GetNode {
        token: String,
    },
    GetChildren {
        token: String,
        start: u32,
        count: u32,
    },
    DoAction {
        token: String,
        index: u32,
        name: String,
    },
    SetText {
        token: String,
        text: String,
    },
    SetValue {
        token: String,
        value: f64,
    },
    SetSelected {
        token: String,
        selected: bool,
    },
    GrabFocus {
        token: String,
    },
    ReadText {
        token: String,
        max_chars: u32,
    },
    ReadValue {
        token: String,
    },
    Release {
        token: String,
    },
    Cancel {
        target_request_id: u64,
    },
}

/// A request as serialized to the worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerRequest {
    pub id: u64,
    #[serde(flatten)]
    pub op: WorkerOp,
    pub deadline_ms: u64,
}

/// Worker reply before payload validation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerResponse {
    pub id: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub payload: serde_json::Value,
}

/// Errors from a worker exchange. Timeout/disconnect/bus-change invalidate
/// the generation so old look tokens can never be used again.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkerError {
    #[error("AT-SPI worker request timed out")]
    Timeout,
    #[error("AT-SPI worker disconnected: {0}")]
    Disconnected(String),
    #[error("AT-SPI worker protocol error: {0}")]
    Protocol(String),
    #[error("AT-SPI worker error: {0}")]
    Remote(String),
    #[error(
        "AT-SPI worker mutation error: {message} (started={started:?}, returned={returned:?})"
    )]
    RemoteAt {
        message: String,
        started: Option<bool>,
        returned: Option<bool>,
    },
    #[error("AT-SPI session bus changed: {0}")]
    BusChanged(String),
    #[error("AT-SPI worker is not ready: {0}")]
    NotReady(String),
    #[error("AT-SPI worker request was cancelled")]
    Cancelled,
    #[error("AT-SPI worker unavailable: {0}")]
    Unavailable(String),
}

impl WorkerError {
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_) | Self::RemoteAt { .. })
    }
}

/// A transport framing requests to one worker process or a test fake.
pub trait WorkerTransport: Send {
    fn exchange(
        &mut self,
        request: &WorkerRequest,
        deadline: Duration,
    ) -> Result<WorkerResponse, WorkerError>;
}

/// Handshake data returned by `Hello`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerHello {
    pub typelib: bool,
    pub bus_address: String,
    #[serde(default)]
    pub display: Option<String>,
    #[serde(default)]
    pub wayland_display: Option<String>,
    pub registry_children: u32,
    #[serde(default)]
    pub worker_pid: u32,
    pub backend: String,
}

/// Provider readiness result, also used by preflight diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtspiReadiness {
    pub ready: bool,
    pub backend: String,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub worker_slot: u64,
    #[serde(default)]
    pub registry_children: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

impl AtspiReadiness {
    pub fn unavailable(backend: &str, reasons: Vec<String>) -> Self {
        Self {
            ready: false,
            backend: backend.to_string(),
            generation: 0,
            worker_slot: 0,
            registry_children: None,
            reasons,
        }
    }
}

/// Evaluate environment + handshake into readiness.
pub fn evaluate_readiness(env: &AtspiEnvironment, hello: Option<&WorkerHello>) -> AtspiReadiness {
    let mut reasons = Vec::new();
    let Some(h) = hello else {
        reasons = env.problems();
        reasons.push("worker handshake has not completed".to_string());
        return AtspiReadiness {
            ready: false,
            backend: BACKEND_ATSPI_NATIVE.to_string(),
            generation: 0,
            worker_slot: 0,
            registry_children: None,
            reasons,
        };
    };
    let env_bus_ok = env
        .bus_address
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if !env_bus_ok || h.bus_address.trim().is_empty() {
        reasons.push("DBUS_SESSION_BUS_ADDRESS is not set for the worker".to_string());
    }
    if h.display.as_deref().unwrap_or("").trim().is_empty()
        && h.wayland_display.as_deref().unwrap_or("").trim().is_empty()
    {
        reasons.push("worker has neither DISPLAY nor WAYLAND_DISPLAY".to_string());
    }
    if !h.typelib {
        reasons.push("Atspi-2.0 typelib is not importable".to_string());
    }
    AtspiReadiness {
        ready: reasons.is_empty(),
        backend: if h.backend.trim().is_empty() {
            BACKEND_ATSPI_NATIVE.to_string()
        } else {
            h.backend.clone()
        },
        generation: 0,
        worker_slot: 0,
        registry_children: Some(h.registry_children),
        reasons,
    }
}

/// Global provider generation sequence shared by all worker slots in the
/// process. Monotonic so an old generation can never alias a new one.
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

/// Client state for one persistent worker. All calls are synchronous; async
/// adapters call them inside `spawn_blocking`.
pub struct WorkerClient<T: WorkerTransport> {
    transport: Option<T>,
    env: AtspiEnvironment,
    ready: bool,
    generation: u64,
    worker_slot: u64,
    bus_address: Option<String>,
    next_request_id: u64,
    hello: Option<WorkerHello>,
    last_error: Option<String>,
    cancelled: VecDeque<u64>,
    default_timeout: Duration,
    /// DBUS_SESSION_BUS_ADDRESS observed in this process at handshake time,
    /// when present. Tests using synthetic environments leave it `None` so a
    /// host bus variable cannot invalidate a fake session.
    process_bus_at_hello: Option<String>,
}

impl<T: WorkerTransport> WorkerClient<T> {
    pub fn new(transport: T, env: AtspiEnvironment) -> Self {
        Self {
            transport: Some(transport),
            env,
            ready: false,
            generation: 0,
            worker_slot: 0,
            bus_address: None,
            next_request_id: 0,
            hello: None,
            last_error: None,
            cancelled: VecDeque::new(),
            default_timeout: DEFAULT_REQUEST_TIMEOUT,
            process_bus_at_hello: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = timeout;
        self
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.default_timeout = timeout;
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn worker_slot(&self) -> u64 {
        self.worker_slot
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn hello(&self) -> Option<&WorkerHello> {
        self.hello.as_ref()
    }

    /// Access the active transport (tests inspect recorded requests).
    pub fn transport(&self) -> Option<&T> {
        self.transport.as_ref()
    }

    pub fn cancelled_ids(&self) -> &VecDeque<u64> {
        &self.cancelled
    }

    /// Perform the handshake on the current transport; bumps generation and
    /// worker slot so any look from a prior worker is invalidated.
    pub fn handshake(&mut self) -> Result<AtspiReadiness, WorkerError> {
        let env_problems = self.env.problems();
        if !env_problems.is_empty() {
            self.ready = false;
            self.last_error = Some(env_problems.join("; "));
            return Err(WorkerError::Unavailable(env_problems.join("; ")));
        }
        let timeout = self.default_timeout;
        let id = self.next_id();
        let request = WorkerRequest {
            id,
            op: WorkerOp::Hello,
            deadline_ms: deadline_ms(timeout),
        };
        let transport = self
            .transport
            .as_mut()
            .ok_or_else(|| WorkerError::Unavailable("no worker transport".to_string()))?;
        let response = match transport.exchange(&request, timeout) {
            Ok(response) => response,
            Err(error) => return Err(self.fail(error)),
        };
        if response.id != id {
            return Err(self.fail(WorkerError::Protocol(format!(
                "response id {} does not match request id {id}",
                response.id
            ))));
        }
        if !response.ok {
            let message = response
                .error
                .unwrap_or_else(|| "worker hello failed without a reason".to_string());
            return Err(self.fail(WorkerError::Remote(message)));
        }
        let hello: WorkerHello = serde_json::from_value(response.payload.clone())
            .map_err(|e| WorkerError::Protocol(format!("hello payload: {e}")))?;
        let readiness = evaluate_readiness(&self.env, Some(&hello));
        if !readiness.ready {
            self.ready = false;
            let reasons = readiness.reasons.join("; ");
            self.last_error = Some(reasons.clone());
            self.hello = Some(hello);
            return Err(WorkerError::Unavailable(reasons));
        }
        // A worker on a different bus address than the one we were bound to
        // is a new provider generation regardless of restart.
        if let Some(previous) = &self.bus_address {
            if previous != &hello.bus_address {
                self.generation = next_generation();
            }
        }
        self.generation = next_generation();
        self.worker_slot = self.worker_slot.saturating_add(1);
        self.bus_address = Some(hello.bus_address.clone());
        self.process_bus_at_hello = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
        self.hello = Some(hello);
        self.ready = true;
        self.last_error = None;
        let mut out = readiness;
        out.generation = self.generation;
        out.worker_slot = self.worker_slot;
        out.registry_children = self.hello.as_ref().map(|h| h.registry_children);
        Ok(out)
    }

    /// Replace the worker transport (restart) and handshake again. If the
    /// handshake fails the client stays unready with generation bumped.
    pub fn restart(&mut self, transport: T) -> Result<AtspiReadiness, WorkerError> {
        self.transport = Some(transport);
        self.ready = false;
        self.generation = next_generation();
        self.handshake()
    }

    /// Record that the session bus address changed underneath the worker.
    /// The worker is invalidated immediately; every old look is stale.
    pub fn note_bus_changed(&mut self, new_address: impl Into<String>) -> u64 {
        let new_address = new_address.into();
        self.generation = next_generation();
        self.worker_slot = self.worker_slot.saturating_add(1);
        self.ready = false;
        self.bus_address = Some(new_address);
        self.env.bus_address = self.bus_address.clone();
        self.hello = None;
        self.transport = None;
        self.generation
    }

    /// Mark the worker inoperable without a replacement transport.
    pub fn disconnect(&mut self, reason: impl Into<String>) {
        self.generation = next_generation();
        self.ready = false;
        self.transport = None;
        self.hello = None;
        self.last_error = Some(reason.into());
    }

    fn fail(&mut self, error: WorkerError) -> WorkerError {
        self.ready = false;
        self.last_error = Some(error.to_string());
        if matches!(
            error,
            WorkerError::Timeout | WorkerError::Disconnected(_) | WorkerError::BusChanged(_)
        ) {
            self.generation = next_generation();
            self.hello = None;
        }
        error
    }

    fn next_id(&mut self) -> u64 {
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.next_request_id
    }

    /// Send one request with a deadline. Request ids are monotonic; a timeout
    /// records the id as cancelled and invalidates the generation.
    pub fn call(
        &mut self,
        op: WorkerOp,
        timeout: Option<Duration>,
    ) -> Result<WorkerResponse, WorkerError> {
        if !self.ready {
            return Err(WorkerError::NotReady(
                self.last_error
                    .clone()
                    .unwrap_or_else(|| "worker handshake has not completed".into()),
            ));
        }
        let timeout = timeout.unwrap_or(self.default_timeout);
        let id = self.next_id();
        let request = WorkerRequest {
            id,
            op,
            deadline_ms: deadline_ms(timeout),
        };
        let transport = self
            .transport
            .as_mut()
            .ok_or_else(|| WorkerError::NotReady("worker transport is gone".to_string()))?;
        match transport.exchange(&request, timeout) {
            Ok(response) => {
                if response.id != id {
                    return Err(self.fail(WorkerError::Protocol(format!(
                        "response id {} does not match request id {id}",
                        response.id
                    ))));
                }
                if !response.ok {
                    let message = response
                        .error
                        .unwrap_or_else(|| "worker returned an error without a reason".into());
                    let started = response.payload.get("started").and_then(|v| v.as_bool());
                    let returned = response.payload.get("returned").and_then(|v| v.as_bool());
                    if started.is_some() || returned.is_some() {
                        return Err(WorkerError::RemoteAt { message, started, returned });
                    }
                    return Err(WorkerError::Remote(message));
                }
                Ok(response)
            }
            Err(error) => {
                if error.is_remote() {
                    // The worker answered; an optional field or mutation
                    // call failed. It stays ready so callers can under-report
                    // that field (mutation stage is carried in RemoteAt).
                    return Err(error);
                }
                match &error {
                    WorkerError::Timeout => {
                        self.cancelled.push_back(id);
                        while self.cancelled.len() > 32 {
                            self.cancelled.pop_front();
                        }
                    }
                    WorkerError::BusChanged(_) => {
                        self.transport = None;
                    }
                    _ => {}
                }
                Err(self.fail(error))
            }
        }
    }

    /// Parse a response payload, failing with a protocol error (does not kill
    /// the worker: a malformed optional field is under-reported by callers).
    pub fn parse_payload<R: serde::de::DeserializeOwned>(
        response: &WorkerResponse,
    ) -> Result<R, WorkerError> {
        serde_json::from_value(response.payload.clone())
            .map_err(|e| WorkerError::Protocol(format!("worker payload: {e}")))
    }

    pub fn env(&self) -> &AtspiEnvironment {
        &self.env
    }

    pub fn bus_address(&self) -> Option<&str> {
        self.bus_address.as_deref()
    }

    /// Check whether the current worker still sees the same bus address and
    /// session prerequisites. A change bumps generation and returns false.
    pub fn verify_session(&mut self) -> bool {
        if !self.ready {
            return false;
        }
        let now = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
        if let (Some(now), Some(bound), Some(observed)) =
            (now, self.bus_address.as_deref(), self.process_bus_at_hello.as_deref())
        {
            if observed == bound && now != bound {
                self.note_bus_changed(now);
                return false;
            }
        }
        true
    }
}

fn deadline_ms(timeout: Duration) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    now.saturating_add(timeout.as_millis() as u64)
}

/// `python3` worker process transport (persistent, line-delimited JSON).
#[cfg(target_os = "linux")]
pub struct ProcessWorkerTransport {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    lines: std::sync::mpsc::Receiver<std::io::Result<String>>,
}

#[cfg(target_os = "linux")]
impl ProcessWorkerTransport {
    pub fn spawn() -> Result<Self, WorkerError> {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let mut child = Command::new("python3")
            .arg("-u")
            .arg("-c")
            .arg(python_worker_script())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| WorkerError::Unavailable(format!("spawn python3 worker: {e}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| WorkerError::Unavailable("worker stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| WorkerError::Unavailable("worker stdout unavailable".into()))?;
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("atspi-worker-stdout".to_string())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    let done = line.is_err();
                    if tx.send(line).is_err() || done {
                        break;
                    }
                }
            })
            .map_err(|e| WorkerError::Unavailable(format!("worker reader thread: {e}")))?;
        Ok(Self { child, stdin, lines })
    }

    fn kill_politely(&mut self) {
        if let Err(e) = self.child.kill() {
            warn!(error = %e, "failed to kill AT-SPI worker process");
        }
        if let Err(e) = self.child.wait() {
            warn!(error = %e, "failed to reap AT-SPI worker process");
        }
    }
}

#[cfg(target_os = "linux")]
impl WorkerTransport for ProcessWorkerTransport {
    fn exchange(
        &mut self,
        request: &WorkerRequest,
        deadline: Duration,
    ) -> Result<WorkerResponse, WorkerError> {
        use std::io::Write;

        let line = serde_json::to_string(request)
            .map_err(|e| WorkerError::Protocol(format!("serialize request: {e}")))?;
        if let Err(e) = writeln!(self.stdin, "{line}").and_then(|_| self.stdin.flush()) {
            self.kill_politely();
            return Err(WorkerError::Disconnected(format!("worker stdin: {e}")));
        }
        match self.lines.recv_timeout(deadline) {
            Ok(Ok(line)) => {
                let response: WorkerResponse = serde_json::from_str(&line)
                    .map_err(|e| WorkerError::Protocol(format!("invalid worker reply: {e}")))?;
                Ok(response)
            }
            Ok(Err(e)) => {
                self.kill_politely();
                Err(WorkerError::Disconnected(format!("worker stdout: {e}")))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                self.kill_politely();
                Err(WorkerError::Timeout)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.kill_politely();
                Err(WorkerError::Disconnected("worker stdout closed without a reply".into()))
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for ProcessWorkerTransport {
    fn drop(&mut self) {
        self.kill_politely();
    }
}

/// The persistent Python/PyGObject worker source.
///
/// It is launched once; every request is one JSON line on stdin and one JSON
/// line on stdout. It never reads screen coordinates or synthesizes input.
pub fn python_worker_script() -> &'static str {
    PYTHON_WORKER
}

const PYTHON_WORKER: &str = r#"
import json, os, sys

def fail(req_id, message):
    return {"id": req_id, "ok": False, "error": str(message), "payload": {}}

def ok(req_id, payload):
    return {"id": req_id, "ok": True, "payload": payload}

typelib_ok = False
try:
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi
    typelib_ok = True
except Exception:
    Atspi = None

desktop = None
registry_error = None
if typelib_ok:
    try:
        desktop = Atspi.get_desktop(0)
        if desktop is None:
            registry_error = "AT-SPI registry desktop 0 is not accessible"
    except Exception as exc:
        registry_error = str(exc)

state_enum = getattr(Atspi, "StateType", None) if typelib_ok else None
coord_enum = getattr(Atspi, "CoordType", None) if typelib_ok else None

tokens = {}
next_token = 1

def register(obj):
    global next_token
    token = f"w{next_token}"
    next_token += 1
    tokens[token] = obj
    return token

def child_count(acc):
    getter = getattr(acc, "get_child_count", None)
    if callable(getter):
        return int(getter())
    return int(acc.childCount)

def child_at(acc, index):
    getter = getattr(acc, "get_child_at_index", None)
    if callable(getter):
        return getter(index)
    return acc.getChildAtIndex(index)

def role_name(acc):
    getter = getattr(acc, "get_role_name", None)
    if callable(getter):
        return getter() or ""
    return acc.getRoleName() or ""

def accessible_name(acc):
    getter = getattr(acc, "get_name", None)
    if callable(getter):
        return getter()
    return getattr(acc, "name", None)

def state_set(acc):
    try:
        getter = getattr(acc, "get_state_set", None)
        if callable(getter):
            return getter()
        getter = getattr(acc, "getState", None)
        if callable(getter):
            return getter()
    except Exception:
        pass
    return None

def has_interface(acc, name):
    try:
        return any(str(x).lower() == name.lower() for x in acc.get_interfaces())
    except Exception:
        return False

def parent_of(acc):
    for name in ("get_parent", "getParent"):
        getter = getattr(acc, name, None)
        if callable(getter):
            try:
                return getter()
            except Exception:
                pass
    try:
        return acc.parent
    except Exception:
        return None

def index_in_parent(acc):
    for name in ("get_index_in_parent", "getIndexInParent"):
        getter = getattr(acc, name, None)
        if callable(getter):
            try:
                return int(getter())
            except Exception:
                pass
    parent = parent_of(acc)
    if parent is None:
        return None
    try:
        aid = acc.get_id()
    except Exception:
        aid = None
    for i in range(child_count(parent)):
        try:
            child = child_at(parent, i)
            if child is acc or (aid is not None and child.get_id() == aid):
                return i
        except Exception:
            continue
    return None

def selection_iface(acc):
    for name in ("get_selection_iface", "querySelection"):
        getter = getattr(acc, name, None)
        if callable(getter):
            iface = getter()
            if iface is not None:
                return iface
    raise AttributeError("no Selection interface accessor")

def has_selection(acc):
    if acc is None:
        return False
    if has_interface(acc, "Selection"):
        return True
    for name in ("get_selection_iface", "querySelection"):
        getter = getattr(acc, name, None)
        if callable(getter):
            try:
                if getter() is not None:
                    return True
            except Exception:
                pass
    return False

def action_iface(acc):
    for name in ("get_action_iface", "queryAction"):
        getter = getattr(acc, name, None)
        if callable(getter):
            return getter()
    raise AttributeError("no Action interface accessor")

def action_count(act):
    getter = getattr(act, "get_n_actions", None)
    if callable(getter):
        return int(getter())
    return int(act.nActions)

def action_name(act, index):
    getter = getattr(act, "get_action_name", None)
    if callable(getter):
        return getter(index) or ""
    return act.getName(index) or ""

def do_action(act, index):
    getter = getattr(act, "do_action", None)
    if callable(getter):
        return bool(getter(index))
    return bool(act.doAction(index))

def component_iface(acc):
    for name in ("get_component_iface", "get_component", "queryComponent"):
        getter = getattr(acc, name, None)
        if callable(getter):
            return getter()
    raise AttributeError("no Component interface accessor")

def editable_text_iface(acc):
    for name in ("get_editable_text_iface", "get_editable_text", "queryEditableText"):
        getter = getattr(acc, name, None)
        if callable(getter):
            return getter()
    raise AttributeError("no EditableText interface accessor")

def text_iface(acc):
    for name in ("get_text_iface", "get_text", "queryText"):
        getter = getattr(acc, name, None)
        if callable(getter):
            return getter()
    raise AttributeError("no Text interface accessor")

def value_iface(acc):
    for name in ("get_value_iface", "get_value", "queryValue"):
        getter = getattr(acc, name, None)
        if callable(getter):
            return getter()
    raise AttributeError("no Value interface accessor")

def set_text_content(edit, text):
    getter = getattr(edit, "set_text_contents", None)
    if callable(getter):
        return bool(getter(text))
    return bool(edit.setTextContents(text))

def text_length(text):
    getter = getattr(text, "get_character_count", None)
    if callable(getter):
        return int(getter())
    return int(text.characterCount)

def text_slice(text, start, end):
    getter = getattr(text, "get_text", None)
    if callable(getter):
        return getter(start, end)
    return text.getText(start, end)

def value_current(val):
    getter = getattr(val, "get_current_value", None)
    if callable(getter):
        return float(getter())
    return float(val.currentValue)

def set_value_current(val, number):
    getter = getattr(val, "set_current_value", None)
    if callable(getter):
        return bool(getter(number))
    return bool(val.setCurrentValue(number))

def has_state(states, *names):
    if states is None:
        return False
    for name in names:
        member = getattr(state_enum, name, None) if state_enum is not None else None
        if member is None:
            continue
        try:
            if states.contains(member):
                return True
        except Exception:
            continue
    return False

def is_protected(acc, role):
    if (role or "").lower() in ("password text", "password_text"):
        return True
    # AT-SPI's SENSITIVE state means the widget accepts input (enabled); it is
    # not a privacy marker. Treating it as protected redacted every enabled
    # container and pruned the tree at the window frame. Only an explicit
    # PROTECTED state (when a provider exposes one) or a password role counts.
    states = state_set(acc)
    return has_state(states, "PROTECTED")

def actions_of(acc):
    try:
        act = action_iface(acc)
        n = action_count(act)
    except Exception:
        return []
    out = []
    for i in range(n):
        try:
            name = action_name(act, i)
        except Exception:
            name = ""
        out.append({"index": i, "name": name})
    return out

def supported_interfaces(acc):
    out = []
    try:
        out = [str(i) for i in acc.get_interfaces()]
    except Exception:
        pass
    def has(name):
        return any(x.lower() == name.lower() for x in out)
    # get_interfaces is not available on every binding version; probe safely.
    def probe(query):
        try:
            getter = getattr(acc, query, None)
            if not callable(getter):
                return False
            return getter() is not None
        except Exception:
            return False
    return {
        "action": has("Action") or probe("get_action_iface") or probe("queryAction"),
        "component": has("Component") or probe("get_component_iface") or probe("queryComponent"),
        "editable_text": has("EditableText") or probe("get_editable_text_iface")
        or probe("queryEditableText"),
        "text": has("Text") or probe("get_text_iface") or probe("queryText"),
        "value": has("Value") or probe("get_value_iface") or probe("queryValue"),
        "selection": has_selection(acc) or has_selection(parent_of(acc)),
    }

def geometry(acc):
    try:
        comp = component_iface(acc)
        if coord_enum is not None:
            ext = comp.get_extents(coord_enum.SCREEN)
        else:
            ext = comp.get_extents(0)
        return int(ext.x), int(ext.y), int(ext.width), int(ext.height)
    except Exception:
        try:
            ext = acc.extents
            return int(ext.x), int(ext.y), int(ext.width), int(ext.height)
        except Exception:
            return None

def summary(acc, token):
    role = role_name(acc) or "unknown"
    protected = is_protected(acc, role)
    states = state_set(acc)
    try:
        children = child_count(acc)
    except Exception:
        children = None
    name = "" if protected else (accessible_name(acc) or "")
    out = {
        "token": token,
        "role": role,
        "name": name,
        "protected": protected,
        "states": {
            "enabled": has_state(states, "ENABLED", "SENSITIVE"),
            "focused": has_state(states, "FOCUSED"),
            "focusable": has_state(states, "FOCUSABLE"),
            "editable": has_state(states, "EDITABLE"),
            "read_only": has_state(states, "READ_ONLY"),
            "checked": has_state(states, "CHECKED"),
            "selected": has_state(states, "SELECTED"),
            "expanded": has_state(states, "EXPANDED"),
            "expandable": has_state(states, "EXPANDABLE"),
            "visible": has_state(states, "VISIBLE"),
            "showing": has_state(states, "SHOWING"),
        },
        "interfaces": supported_interfaces(acc),
        "actions": actions_of(acc),
        "child_count": children,
    }
    box = geometry(acc)
    if box is not None:
        out["bounds"] = {"x": box[0], "y": box[1], "width": box[2], "height": box[3]}
    return out

def proc_generation(pid):
    try:
        raw = open(f"/proc/{int(pid)}/stat", "r", encoding="utf-8", errors="replace").read()
        rp = raw.rfind(")")
        fields = raw[rp + 1:].split()
        return int(fields[19])
    except Exception:
        return None

def resolve_app(selector):
    if desktop is None:
        raise RuntimeError(registry_error or "registry unavailable")
    if not any(selector.get(k) is not None for k in
               ("app_pid", "accessible_id", "window_token", "app_name")):
        raise ValueError("empty root selector")
    if selector.get("window_token") is not None:
        tok = selector["window_token"]
        if tok not in tokens:
            raise ValueError(f"window token {tok!r} is not live")
        return tokens[tok]
    matches = []
    for i in range(child_count(desktop)):
        try:
            app = child_at(desktop, i)
        except Exception:
            continue
        if app is None:
            continue
        pid = None
        try:
            pid = int(app.get_process_id())
        except Exception:
            pid = None
        aid = None
        try:
            aid = str(app.get_id())
        except Exception:
            aid = None
        name = None
        try:
            name = accessible_name(app)
        except Exception:
            name = None
        if selector.get("app_pid") is not None and pid != selector["app_pid"]:
            continue
        if selector.get("accessible_id") is not None and aid != str(selector["accessible_id"]):
            continue
        if selector.get("app_name") is not None and name != selector["app_name"]:
            continue
        if selector.get("process_generation") is not None:
            if proc_generation(pid) != selector["process_generation"]:
                continue
        matches.append((app, pid, name))
    if not matches:
        raise LookupError("no application root matches the exact selector")
    if len(matches) > 1:
        raise LookupError(f"ambiguous root selector matched {len(matches)} applications")
    return matches[0]

for line in sys.stdin:
    req_id = None
    op = None
    try:
        req = json.loads(line)
        req_id = req.get("id")
        op = req.get("op")
        if op == "hello":
            children = 0
            if desktop is not None:
                children = child_count(desktop)
            out = ok(req_id, {
                "typelib": typelib_ok,
                "bus_address": os.environ.get("DBUS_SESSION_BUS_ADDRESS", ""),
                "display": os.environ.get("DISPLAY"),
                "wayland_display": os.environ.get("WAYLAND_DISPLAY"),
                "registry_children": children,
                "worker_pid": os.getpid(),
                "backend": "atspi_worker",
            })
        elif op == "cancel":
            out = ok(req_id, {"cancelled": req.get("target_request_id")})
        elif op == "resolve_app":
            match = resolve_app(req.get("selector") or {})
            if isinstance(match, tuple):
                app, pid, name = match
                try:
                    aid = str(app.get_id())
                except Exception:
                    aid = None
                token = register(app)
                out = ok(req_id, {"token": token, "name": name, "app_pid": pid,
                                  "accessible_id": aid,
                                  "process_generation": proc_generation(pid) if pid is not None else None})
            else:
                out = ok(req_id, {"token": req["selector"]["window_token"], "name": None, "app_pid": None,
                                  "accessible_id": None, "process_generation": None})
        elif op == "get_node":
            token = req.get("token")
            acc = tokens.get(token)
            if acc is None:
                raise LookupError(f"unknown token {token!r}")
            out = ok(req_id, summary(acc, token))
        elif op == "get_children":
            token = req.get("token")
            acc = tokens.get(token)
            if acc is None:
                raise LookupError(f"unknown token {token!r}")
            total = child_count(acc)
            start = max(0, int(req.get("start", 0)))
            count = max(0, int(req.get("count", 0)))
            children = []
            for idx in range(start, min(total, start + count)):
                try:
                    child = child_at(acc, idx)
                    if child is None:
                        continue
                    ctok = register(child)
                    children.append(summary(child, ctok))
                except Exception:
                    continue
            out = ok(req_id, {"total": total, "children": children})
        elif op in ("do_action", "set_text", "set_value", "set_selected", "grab_focus"):
            token = req.get("token")
            acc = tokens.get(token)
            if acc is None:
                raise LookupError(f"unknown token {token!r}")
            role = role_name(acc)
            if is_protected(acc, role):
                raise PermissionError("protected control refuses mutation")
            # Pre-validate before the native call so a payload shape error is
            # known not to have started. Once the call starts, any exception
            # reports started=True so the caller treats delivery as uncertain.
            call = None
            if op == "do_action":
                act = action_iface(acc)
                idx = int(req.get("index", -1))
                if idx < 0 or idx >= action_count(act):
                    raise LookupError(f"action index {idx} out of range")
                expected = req.get("name") or ""
                actual = action_name(act, idx)
                if expected and actual != expected:
                    raise LookupError(f"action index {idx} is {actual!r}, not {expected!r}")
                def call(act=act, idx=idx):
                    return do_action(act, idx)
            elif op == "set_text":
                if not has_interface(acc, "EditableText"):
                    raise RuntimeError("element does not support EditableText")
                edit = editable_text_iface(acc)
                text = req.get("text", "")
                def call(edit=edit, text=text):
                    return set_text_content(edit, text)
            elif op == "set_value":
                if not has_interface(acc, "Value"):
                    raise RuntimeError("element does not support Value")
                if has_state(state_set(acc), "READ_ONLY"):
                    raise PermissionError("value is read-only")
                val = value_iface(acc)
                number = float(req.get("value", 0.0))
                def call(val=val, number=number):
                    return set_value_current(val, number)
            elif op == "set_selected":
                parent = parent_of(acc)
                if parent is None or not has_selection(parent):
                    raise RuntimeError("element is not in a Selection container")
                idx = index_in_parent(acc)
                if idx is None:
                    raise RuntimeError("could not determine selection child index")
                sel = selection_iface(parent)
                selected = bool(req.get("selected"))
                def call(sel=sel, idx=idx, selected=selected):
                    if selected:
                        fn = getattr(sel, "select_child", None) or getattr(sel, "selectChild", None)
                    else:
                        fn = getattr(sel, "deselect_child", None) or getattr(sel, "deselectChild", None)
                    if not callable(fn):
                        raise AttributeError("Selection interface has no select/deselect method")
                    return bool(fn(idx))
            else:
                if not has_interface(acc, "Component"):
                    raise RuntimeError("element does not support Component")
                comp = component_iface(acc)
                def call(comp=comp):
                    return bool(comp.grab_focus())
            started = True
            try:
                accepted = call()
                out = ok(req_id, {"started": True, "returned": True, "accepted": accepted})
            except Exception as exc:
                out = {"id": req_id, "ok": False, "error": str(exc),
                       "payload": {"started": True, "returned": False}}
        elif op == "read_text":
            token = req.get("token")
            acc = tokens.get(token)
            if acc is None:
                raise LookupError(f"unknown token {token!r}")
            if is_protected(acc, role_name(acc)):
                raise PermissionError("protected text is not readable")
            limit = max(0, int(req.get("max_chars", 4096)))
            text = text_iface(acc)
            total = text_length(text)
            n = min(limit, total)
            content = text_slice(text, 0, n) if n > 0 else ""
            out = ok(req_id, {"text": content, "truncated": total > n})
        elif op == "read_value":
            token = req.get("token")
            acc = tokens.get(token)
            if acc is None:
                raise LookupError(f"unknown token {token!r}")
            if is_protected(acc, role_name(acc)):
                raise PermissionError("protected value is not readable")
            val = value_iface(acc)
            out = ok(req_id, {"value": value_current(val), "read_only": has_state(state_set(acc), "READ_ONLY")})
        elif op == "release":
            token = req.get("token")
            tokens.pop(token, None)
            out = ok(req_id, {"released": token})
        else:
            out = fail(req_id, f"unknown op {op!r}")
    except Exception as exc:
        if op in ("do_action", "set_text", "set_value", "set_selected", "grab_focus"):
            out = {"id": req_id, "ok": False, "error": str(exc),
                   "payload": {"started": False, "returned": False}}
        else:
            out = fail(req_id, str(exc))
    try:
        sys.stdout.write(json.dumps(out) + "\n")
        sys.stdout.flush()
    except Exception:
        break
"#;

impl<T: WorkerTransport + ?Sized> WorkerTransport for Box<T> {
    fn exchange(
        &mut self,
        request: &WorkerRequest,
        deadline: Duration,
    ) -> Result<WorkerResponse, WorkerError> {
        (**self).exchange(request, deadline)
    }
}

/// Fake transport for deterministic tests. The handler maps each request to
/// a response; requests are recorded so deadlines, request ids and cancel
/// state can be asserted.
type FakeWorkerHandler =
    Box<dyn FnMut(&WorkerRequest) -> Result<WorkerResponse, WorkerError> + Send>;

pub struct FakeWorkerTransport {
    requests: Vec<WorkerRequest>,
    handler: FakeWorkerHandler,
    slot: u64,
}

impl FakeWorkerTransport {
    pub fn new(
        handler: impl FnMut(&WorkerRequest) -> Result<WorkerResponse, WorkerError> + Send + 'static,
    ) -> Self {
        Self {
            requests: Vec::new(),
            handler: Box::new(handler),
            slot: 0,
        }
    }

    pub fn with_hello(mut self) -> Self {
        let mut inner = std::mem::replace(
            &mut self.handler,
            Box::new(|req| {
                Ok(WorkerResponse {
                    id: req.id,
                    ok: false,
                    error: Some("unset".into()),
                    payload: serde_json::Value::Null,
                })
            }),
        );
        self.handler = Box::new(move |req| {
            if matches!(req.op, WorkerOp::Hello) {
                return Ok(WorkerResponse {
                    id: req.id,
                    ok: true,
                    error: None,
                    payload: serde_json::to_value(WorkerHello {
                        typelib: true,
                        bus_address: "unix:path=/run/user/1000/bus".into(),
                        display: Some(":0".into()),
                        wayland_display: None,
                        registry_children: 1,
                        worker_pid: 4242,
                        backend: BACKEND_ATSPI_NATIVE.into(),
                    })
                    .unwrap(),
                });
            }
            inner(req)
        });
        self
    }

    pub fn requests(&self) -> &[WorkerRequest] {
        &self.requests
    }

    pub fn slot(&self) -> u64 {
        self.slot
    }
}

impl WorkerTransport for FakeWorkerTransport {
    fn exchange(
        &mut self,
        request: &WorkerRequest,
        _deadline: Duration,
    ) -> Result<WorkerResponse, WorkerError> {
        self.requests.push(request.clone());
        (self.handler)(request)
    }
}

#[cfg(test)]
pub mod test_support {
    use super::*;

    pub fn ready_env() -> AtspiEnvironment {
        AtspiEnvironment {
            bus_address: Some("unix:path=/run/user/1000/bus".into()),
            display: Some(":0".into()),
            wayland_display: None,
            typelib_available: Some(true),
        }
    }

    pub fn hello_ok(id: u64) -> WorkerResponse {
        WorkerResponse {
            id,
            ok: true,
            error: None,
            payload: serde_json::to_value(WorkerHello {
                typelib: true,
                bus_address: "unix:path=/run/user/1000/bus".into(),
                display: Some(":0".into()),
                wayland_display: None,
                registry_children: 2,
                worker_pid: 4242,
                backend: BACKEND_ATSPI_NATIVE.into(),
            })
            .unwrap(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn client_with<F>(handler: F) -> WorkerClient<FakeWorkerTransport>
    where
        F: FnMut(&WorkerRequest) -> Result<WorkerResponse, WorkerError> + Send + 'static,
    {
        let transport = FakeWorkerTransport::new(handler);
        WorkerClient::new(transport, ready_env())
    }

    #[test]
    fn readiness_requires_bus_display_typelib_and_registry() {
        let mut env = AtspiEnvironment::default();
        let r = evaluate_readiness(&env, None);
        assert!(!r.ready);
        assert!(r
            .reasons
            .iter()
            .any(|x| x.contains("DBUS_SESSION_BUS_ADDRESS")));
        assert!(r.reasons.iter().any(|x| x.contains("DISPLAY")));
        env.bus_address = Some("unix:path=/run/user/1000/bus".into());
        env.display = Some(":0".into());
        env.typelib_available = Some(false);
        let r = evaluate_readiness(&env, None);
        assert!(!r.ready);
        assert!(r.reasons.iter().any(|x| x.contains("Atspi-2.0")));
        env.typelib_available = Some(true);
        let r = evaluate_readiness(&env, None);
        assert!(!r.ready, "handshake must prove registry access");
        let hello = WorkerHello {
            typelib: true,
            bus_address: env.bus_address.clone().unwrap(),
            display: Some(":0".into()),
            wayland_display: None,
            registry_children: 0,
            worker_pid: 1,
            backend: BACKEND_ATSPI_NATIVE.into(),
        };
        let r = evaluate_readiness(&env, Some(&hello));
        assert!(r.ready);
        let mut bad = hello.clone();
        bad.typelib = false;
        assert!(!evaluate_readiness(&env, Some(&bad)).ready);
    }

    #[test]
    fn handshake_assigns_generation_and_request_ids_are_monotonic() {
        let mut c = client_with(|req| match req.op {
            WorkerOp::Hello => Ok(hello_ok(req.id)),
            WorkerOp::ResolveApp { .. } => Ok(WorkerResponse {
                id: req.id,
                ok: true,
                error: None,
                payload: serde_json::json!({"token": "w1"}),
            }),
            _ => Ok(WorkerResponse {
                id: req.id,
                ok: true,
                error: None,
                payload: serde_json::json!({}),
            }),
        });
        let r = c.handshake().unwrap();
        assert!(r.ready);
        assert!(r.generation > 0);
        assert_eq!(r.worker_slot, 1);
        let gen1 = c.generation();
        c.call(
            WorkerOp::ResolveApp {
                selector: RootSelector::by_pid(1),
            },
            None,
        )
        .unwrap();
        c.call(WorkerOp::GetNode { token: "w1".into() }, None)
            .unwrap();
        let ids: Vec<u64> = c
            .transport
            .as_ref()
            .unwrap()
            .requests()
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
        // Requests carry a deadline in the future.
        let reqs = c.transport.as_ref().unwrap().requests();
        for r in reqs {
            assert!(r.deadline_ms > 0);
        }
        assert_eq!(gen1, c.generation());
    }

    #[test]
    fn timeout_records_cancel_and_invalidates_generation() {
        let mut c = client_with(|req| match req.op {
            WorkerOp::Hello => Ok(hello_ok(req.id)),
            _ => Err(WorkerError::Timeout),
        });
        c.handshake().unwrap();
        let gen1 = c.generation();
        let started = std::time::Instant::now();
        let err = c
            .call(
                WorkerOp::DoAction {
                    token: "w1".into(),
                    index: 0,
                    name: "click".into(),
                },
                Some(Duration::from_millis(5)),
            )
            .unwrap_err();
        let _elapsed = started.elapsed();
        assert_eq!(err, WorkerError::Timeout);
        assert!(!c.is_ready());
        assert!(c.generation() > gen1);
        assert_eq!(c.cancelled_ids().back().copied(), Some(2));
    }

    #[test]
    fn restart_bumps_generation_and_worker_slot() {
        let transport = FakeWorkerTransport::new(|req| match req.op {
            WorkerOp::Hello => Ok(hello_ok(req.id)),
            _ => Err(WorkerError::Remote("no".into())),
        });
        let mut c = WorkerClient::new(transport, ready_env());
        c.handshake().unwrap();
        let gen1 = c.generation();
        let slot1 = c.worker_slot();
        let transport2 = FakeWorkerTransport::new(|req| match req.op {
            WorkerOp::Hello => Ok(hello_ok(req.id)),
            _ => Err(WorkerError::Remote("no".into())),
        });
        c.restart(transport2).unwrap();
        assert!(c.generation() > gen1);
        assert_eq!(c.worker_slot(), slot1 + 1);
    }

    #[test]
    fn bus_change_invalidates_worker_and_bumps_generation() {
        let mut c = client_with(|req| Ok(hello_ok(req.id)));
        c.handshake().unwrap();
        let gen1 = c.generation();
        let gen2 = c.note_bus_changed("unix:path=/run/user/1000/bus2");
        assert!(gen2 > gen1);
        assert!(!c.is_ready());
        assert!(c.transport.is_none());
        let err = c
            .call(WorkerOp::GetNode { token: "w1".into() }, None)
            .unwrap_err();
        assert!(matches!(err, WorkerError::NotReady(_)));
    }

    #[test]
    fn mismatched_response_id_is_a_protocol_error() {
        let mut c = client_with(|req| match req.op {
            WorkerOp::Hello => Ok(hello_ok(req.id)),
            _ => Ok(WorkerResponse {
                id: req.id + 100,
                ok: true,
                error: None,
                payload: serde_json::json!({}),
            }),
        });
        c.handshake().unwrap();
        let err = c
            .call(WorkerOp::GetNode { token: "w1".into() }, None)
            .unwrap_err();
        assert!(matches!(err, WorkerError::Protocol(_)));
    }

    #[test]
    fn remote_error_keeps_worker_ready_so_optional_fields_underreport() {
        let mut c = client_with(|req| match req.op {
            WorkerOp::Hello => Ok(hello_ok(req.id)),
            WorkerOp::GetNode { .. } => Err(WorkerError::Remote("optional geometry failed".into())),
            _ => Ok(WorkerResponse {
                id: req.id,
                ok: true,
                error: None,
                payload: serde_json::json!({}),
            }),
        });
        c.handshake().unwrap();
        let err = c
            .call(WorkerOp::GetNode { token: "w1".into() }, None)
            .unwrap_err();
        assert!(err.is_remote());
        assert!(c.is_ready());
    }

    #[test]
    fn hello_failure_keeps_client_not_ready_with_reason() {
        let mut c = client_with(|req| {
            Ok(WorkerResponse {
                id: req.id,
                ok: true,
                error: None,
                payload: serde_json::to_value(WorkerHello {
                    typelib: false,
                    bus_address: "unix:path=/run/user/1000/bus".into(),
                    display: Some(":0".into()),
                    wayland_display: None,
                    registry_children: 0,
                    worker_pid: 1,
                    backend: BACKEND_ATSPI_NATIVE.into(),
                })
                .unwrap(),
            })
        });
        let err = c.handshake().unwrap_err();
        assert!(matches!(err, WorkerError::Unavailable(_)));
        assert!(!c.is_ready());
        assert!(c.last_error().unwrap().contains("Atspi-2.0"));
    }

    #[test]
    fn worker_script_uses_gi_accessors() {
        let script = python_worker_script();
        for call in [
            "get_child_count",
            "get_child_at_index",
            "get_role_name",
            "get_name",
            "get_action_iface",
            "get_component_iface",
            "get_editable_text_iface",
            "get_text_iface",
            "get_value_iface",
            "get_n_actions",
            "get_action_name",
            "do_action",
            "get_extents",
            "set_text_contents",
            "get_character_count",
            "get_text",
            "get_current_value",
            "set_current_value",
        ] {
            assert!(script.contains(call), "worker script must call {call}");
        }
        for helper in [
            "def child_count(acc):",
            "def child_at(acc, index):",
            "def role_name(acc):",
            "def accessible_name(acc):",
            "def selection_iface(acc):",
            "set_selected",
            "return int(acc.childCount)",
            "return acc.getChildAtIndex(index)",
            "return acc.getRoleName() or \"\"",
            "return has_state(states, \"PROTECTED\")",
        ] {
            assert!(script.contains(helper), "worker script must define {helper}");
        }
        assert!(
            !script.contains(r#"has_state(states, "PROTECTED", "SENSITIVE")"#),
            "SENSITIVE is the AT-SPI enabled state, not a privacy marker"
        );
    }

    #[test]
    fn worker_script_is_persistent_not_per_read() {
        let script = python_worker_script();
        assert!(script.contains("for line in sys.stdin:"));
        assert!(script.contains("json.loads(line)"));
        assert!(script.contains("is_protected"));
        assert!(script.contains("read_text"));
        assert!(script.contains("read_value"));
        assert!(script.contains("do_action"));
        // No screen-coordinate or key synthesis escapes in the worker.
        assert!(!script.contains("xdotool"));
        assert!(!script.contains("XTest"));
        assert!(!script.contains("ydotool"));
    }
}
