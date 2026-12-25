//! External controller sidecar fallback.
//!
//! Some desktops (or hardened hosts) cannot use the in-process native adapter
//! reliably. A sidecar controller runs as a separate process and speaks a
//! small JSON-lines RPC protocol over stdio:
//!
//! ```text
//! -> {"id":1,"method":"screenshot","params":{"region":null}}
//! <- {"id":1,"ok":true,"result":{"base64":"...","width":1280,"height":720}}
//! ```
//!
//! [`SidecarComputerAdapter`] wraps the native adapter and switches to the
//! sidecar when the native path returns an error (fallback mode, the default)
//! or before trying native (prefer mode). Configuration comes from the
//! environment so no on-disk config change is required:
//!
//! - `SYSCITY_COMPUTER_SIDECAR`: executable path (enables the wrapper)
//! - `SYSCITY_COMPUTER_SIDECAR_ARGS`: whitespace-separated arguments
//! - `SYSCITY_COMPUTER_SIDECAR_MODE`: `fallback` (default) or `prefer`
//! - `SYSCITY_COMPUTER_SIDECAR_TIMEOUT_MS`: per-call timeout (default 30000)
//!
//! The sidecar is spawned lazily, restarted after a crash, and killed when
//! the adapter is dropped.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::element_index::ActionTarget;
use crate::{
    ActionResult, CleanupState, ClickTarget, ComputerAdapter, ComputerError, DesktopAction,
    DisplayGeometry, HitTestResult, ObservationBinding, Point, PreflightRequest, PreflightVerdict,
    Rect, Result, Screenshot, UiElement, WaitCondition,
};

/// How the sidecar participates in an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidecarMode {
    /// Try the native adapter first; call the sidecar only when it fails.
    Fallback,
    /// Call the sidecar first; fall back to native when the sidecar fails.
    Prefer,
}

/// Environment-driven sidecar configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarConfig {
    pub command: String,
    pub args: Vec<String>,
    pub mode: SidecarMode,
    pub timeout: Duration,
}

impl SidecarConfig {
    /// Read configuration from the process environment. `None` when
    /// `SYSCITY_COMPUTER_SIDECAR` is unset or empty.
    pub fn from_env() -> Option<Self> {
        let command = std::env::var("SYSCITY_COMPUTER_SIDECAR")
            .ok()?
            .trim()
            .to_string();
        if command.is_empty() {
            return None;
        }
        let args = std::env::var("SYSCITY_COMPUTER_SIDECAR_ARGS")
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let mode = match std::env::var("SYSCITY_COMPUTER_SIDECAR_MODE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "prefer" => SidecarMode::Prefer,
            _ => SidecarMode::Fallback,
        };
        let timeout = std::env::var("SYSCITY_COMPUTER_SIDECAR_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
            .unwrap_or(Duration::from_secs(30));
        Some(Self { command, args, mode, timeout })
    }
}

#[derive(Debug, Serialize)]
struct SidecarRequest<'a> {
    id: u64,
    method: &'a str,
    params: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct SidecarResponse {
    #[allow(dead_code)]
    id: u64,
    ok: bool,
    #[serde(default)]
    result: serde_json::Value,
    #[serde(default)]
    error: Option<String>,
}

struct SidecarProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl SidecarProcess {
    async fn spawn(config: &SidecarConfig) -> Result<Self> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|e| {
            ComputerError::ToolFailed(format!(
                "failed to spawn computer sidecar '{}': {e}",
                config.command
            ))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ComputerError::ToolFailed("sidecar stdin unavailable".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ComputerError::ToolFailed("sidecar stdout unavailable".to_string()))?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        })
    }

    async fn call(
        &mut self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let request = SidecarRequest { id, method, params };
        let mut line = serde_json::to_string(&request)
            .map_err(|e| ComputerError::ToolFailed(format!("sidecar request encode: {e}")))?;
        line.push('\n');
        let exchange = async {
            self.stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|e| ComputerError::ToolFailed(format!("sidecar write failed: {e}")))?;
            self.stdin
                .flush()
                .await
                .map_err(|e| ComputerError::ToolFailed(format!("sidecar flush failed: {e}")))?;
            let mut response_line = String::new();
            let read = self
                .stdout
                .read_line(&mut response_line)
                .await
                .map_err(|e| ComputerError::ToolFailed(format!("sidecar read failed: {e}")))?;
            if read == 0 {
                return Err(ComputerError::ToolFailed("sidecar closed its stdout".to_string()));
            }
            let response: SidecarResponse = serde_json::from_str(&response_line)
                .map_err(|e| ComputerError::ToolFailed(format!("sidecar response decode: {e}")))?;
            if response.id != id {
                return Err(ComputerError::ToolFailed(format!(
                    "sidecar response id {} does not match request id {id}",
                    response.id
                )));
            }
            if response.ok {
                Ok(response.result)
            } else {
                Err(ComputerError::ToolFailed(format!(
                    "sidecar {method} failed: {}",
                    response
                        .error
                        .unwrap_or_else(|| "unknown error".to_string())
                )))
            }
        };
        tokio::time::timeout(timeout, exchange).await.map_err(|_| {
            ComputerError::ToolFailed(format!(
                "sidecar {method} timed out after {} ms",
                timeout.as_millis()
            ))
        })?
    }
}

/// A native adapter with an external controller sidecar fallback.
pub struct SidecarComputerAdapter {
    primary: Arc<dyn ComputerAdapter>,
    config: SidecarConfig,
    process: Mutex<Option<SidecarProcess>>,
}

impl SidecarComputerAdapter {
    pub fn new(primary: Box<dyn ComputerAdapter>, config: SidecarConfig) -> Self {
        Self {
            primary: Arc::from(primary),
            config,
            process: Mutex::new(None),
        }
    }

    /// Wrap a native adapter when `SYSCITY_COMPUTER_SIDECAR` is configured.
    pub fn wrap_from_env(primary: Box<dyn ComputerAdapter>) -> Box<dyn ComputerAdapter> {
        match SidecarConfig::from_env() {
            Some(config) => Box::new(Self::new(primary, config)),
            None => primary,
        }
    }

    async fn call_sidecar(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let mut guard = self.process.lock().await;
        if guard.is_none() {
            *guard = Some(SidecarProcess::spawn(&self.config).await?);
        }
        let process = guard.as_mut().expect("process was just ensured");
        match process
            .call(method, params.clone(), self.config.timeout)
            .await
        {
            Ok(result) => Ok(result),
            Err(first_error) => {
                // Restart once: a crashed or wedged sidecar should not poison
                // the rest of the session.
                if let Err(error) = process.child.kill().await {
                    tracing::debug!("[computer] sidecar kill after failure: {error}");
                }
                let mut restarted = SidecarProcess::spawn(&self.config).await?;
                match restarted.call(method, params, self.config.timeout).await {
                    Ok(result) => {
                        *guard = Some(restarted);
                        Ok(result)
                    }
                    Err(second_error) => Err(ComputerError::ToolFailed(format!(
                        "sidecar call failed ({first_error}) and restart failed ({second_error})"
                    ))),
                }
            }
        }
    }

    async fn with_fallback<T, Fut>(
        &self,
        method: &str,
        params: serde_json::Value,
        primary: Fut,
    ) -> Result<T>
    where
        T: SidecarDecode,
        Fut: std::future::Future<Output = Result<T>>,
    {
        match self.config.mode {
            SidecarMode::Fallback => match primary.await {
                Ok(value) => Ok(value),
                Err(primary_error) => match self.call_sidecar(method, params).await {
                    Ok(result) => T::decode(result),
                    Err(sidecar_error) => Err(ComputerError::ToolFailed(format!(
                        "native path failed ({primary_error}); sidecar fallback failed \
                         ({sidecar_error})"
                    ))),
                },
            },
            SidecarMode::Prefer => match self.call_sidecar(method, params).await {
                Ok(result) => T::decode(result),
                Err(_) => primary.await,
            },
        }
    }
}

/// Decode a sidecar `result` payload into the adapter's return type.
trait SidecarDecode: Sized {
    fn decode(value: serde_json::Value) -> Result<Self>;
}

impl SidecarDecode for Screenshot {
    fn decode(value: serde_json::Value) -> Result<Self> {
        let object = value.as_object().ok_or_else(|| {
            ComputerError::ToolFailed("sidecar screenshot result is not an object".to_string())
        })?;
        let base64 = object
            .get("base64")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ComputerError::ToolFailed("sidecar screenshot missing base64".to_string())
            })?
            .to_string();
        let width = object
            .get("width")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                ComputerError::ToolFailed("sidecar screenshot missing width".to_string())
            })? as u32;
        let height = object
            .get("height")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                ComputerError::ToolFailed("sidecar screenshot missing height".to_string())
            })? as u32;
        Ok(Screenshot::new(base64, width, height))
    }
}

impl SidecarDecode for ActionResult {
    fn decode(value: serde_json::Value) -> Result<Self> {
        serde_json::from_value(value)
            .map_err(|e| ComputerError::ToolFailed(format!("sidecar action result decode: {e}")))
    }
}

impl SidecarDecode for Vec<UiElement> {
    fn decode(value: serde_json::Value) -> Result<Self> {
        serde_json::from_value(value)
            .map_err(|e| ComputerError::ToolFailed(format!("sidecar ui tree decode: {e}")))
    }
}

fn action_to_method(action: &DesktopAction) -> &'static str {
    match action {
        DesktopAction::Screenshot { .. } => "screenshot",
        DesktopAction::ReadUiTree { .. } => "read_ui_tree",
        _ => "execute",
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for SidecarComputerAdapter {
    async fn screenshot(&self, region: Option<Rect>) -> Result<Screenshot> {
        let params = serde_json::json!({ "region": region });
        let primary = self.primary.screenshot(region);
        self.with_fallback("screenshot", params, primary).await
    }

    async fn read_ui_tree(&self, app: Option<&str>) -> Result<Vec<UiElement>> {
        let params = serde_json::json!({ "app": app });
        let primary = self.primary.read_ui_tree(app);
        self.with_fallback("read_ui_tree", params, primary).await
    }

    async fn execute(&self, action: DesktopAction) -> Result<ActionResult> {
        let method = action_to_method(&action);
        let params = serde_json::json!({ "action": action });
        let primary = self.primary.execute(action);
        self.with_fallback(method, params, primary).await
    }

    async fn preflight(&self, request: &PreflightRequest) -> Result<PreflightVerdict> {
        let params = serde_json::json!({ "request": request });
        match self.config.mode {
            SidecarMode::Fallback => match self.primary.preflight(request).await {
                Ok(verdict) => Ok(verdict),
                Err(primary_error) => match self.call_sidecar("preflight", params).await {
                    Ok(result) => serde_json::from_value(result).map_err(|e| {
                        ComputerError::ToolFailed(format!("sidecar preflight decode: {e}"))
                    }),
                    Err(_) => Err(primary_error),
                },
            },
            SidecarMode::Prefer => match self.call_sidecar("preflight", params).await {
                Ok(result) => serde_json::from_value(result).map_err(|e| {
                    ComputerError::ToolFailed(format!("sidecar preflight decode: {e}"))
                }),
                Err(_) => self.primary.preflight(request).await,
            },
        }
    }

    async fn active_app(&self) -> Option<String> {
        if self.config.mode == SidecarMode::Prefer {
            if let Ok(result) = self.call_sidecar("active_app", serde_json::json!({})).await {
                return result.as_str().map(str::to_string);
            }
        }
        match self.primary.active_app().await {
            Some(app) => Some(app),
            None => match self.call_sidecar("active_app", serde_json::json!({})).await {
                Ok(result) => result.as_str().map(str::to_string),
                Err(_) => None,
            },
        }
    }

    async fn hit_test(&self, point: Point, target: Option<&ActionTarget>) -> HitTestResult {
        let primary = self.primary.hit_test(point, target).await;
        if primary != HitTestResult::Unknown {
            return primary;
        }
        let params = serde_json::json!({ "point": point });
        match self.call_sidecar("hit_test", params).await {
            Ok(serde_json::Value::String(kind)) if kind == "reaches_target" => {
                HitTestResult::ReachesTarget
            }
            Ok(value) => match value.get("intercepted_by") {
                Some(occluder) => serde_json::from_value(occluder.clone())
                    .map(HitTestResult::InterceptedBy)
                    .unwrap_or(HitTestResult::Unknown),
                None => HitTestResult::Unknown,
            },
            Err(_) => HitTestResult::Unknown,
        }
    }

    async fn display_geometry(&self) -> Result<DisplayGeometry> {
        let primary = self.primary.display_geometry().await;
        match primary {
            Ok(geometry) if !geometry.displays.is_empty() => Ok(geometry),
            Ok(geometry) => match self
                .call_sidecar("display_geometry", serde_json::json!({}))
                .await
            {
                Ok(result) => serde_json::from_value(result).map_err(|e| {
                    ComputerError::ToolFailed(format!("sidecar geometry decode: {e}"))
                }),
                Err(_) => Ok(geometry),
            },
            Err(error) => match self
                .call_sidecar("display_geometry", serde_json::json!({}))
                .await
            {
                Ok(result) => serde_json::from_value(result).map_err(|e| {
                    ComputerError::ToolFailed(format!("sidecar geometry decode: {e}"))
                }),
                Err(_) => Err(error),
            },
        }
    }

    async fn wait_for(&self, condition: WaitCondition, timeout: Duration) -> Result<bool> {
        let primary = self.primary.wait_for(condition.clone(), timeout).await;
        match primary {
            Ok(true) => Ok(true),
            Ok(false) => {
                let params = serde_json::json!({ "condition": condition, "timeout_ms": timeout.as_millis() as u64 });
                match self.call_sidecar("wait_for", params).await {
                    Ok(result) => Ok(result.as_bool().unwrap_or(false)),
                    Err(_) => Ok(false),
                }
            }
            Err(error) => {
                let params = serde_json::json!({ "condition": condition, "timeout_ms": timeout.as_millis() as u64 });
                match self.call_sidecar("wait_for", params).await {
                    Ok(result) => Ok(result.as_bool().unwrap_or(false)),
                    Err(_) => Err(error),
                }
            }
        }
    }

    fn input_ready(&self) -> bool {
        self.primary.input_ready()
    }

    fn cleanup_state(&self) -> CleanupState {
        self.primary.cleanup_state()
    }

    fn target_os(&self) -> Option<&'static str> {
        self.primary.target_os()
    }

    fn ime_composition(&self) -> Option<crate::types::ImeComposition> {
        self.primary.ime_composition()
    }

    fn native_frame_stream(&self) -> Option<tokio::sync::mpsc::Receiver<Screenshot>> {
        self.primary.native_frame_stream()
    }

    fn supports_app_identity(&self) -> bool {
        self.primary.supports_app_identity()
    }

    fn active_app_identity(&self) -> Option<crate::app_scope::AppTargetIdentity> {
        self.primary.active_app_identity()
    }

    fn application_identity_at(&self, point: Point) -> Option<crate::app_scope::AppTargetIdentity> {
        self.primary.application_identity_at(point)
    }

    fn target_identity(
        &self,
        target: Option<&ActionTarget>,
    ) -> Option<crate::app_scope::AppTargetIdentity> {
        self.primary.target_identity(target)
    }

    fn target_protected(&self, target: Option<&ActionTarget>) -> bool {
        self.primary.target_protected(target)
    }

    fn supports_background_input(&self) -> bool {
        self.primary.supports_background_input()
    }

    async fn perform_background(
        &self,
        action: &DesktopAction,
        target: Option<&ActionTarget>,
    ) -> Result<ActionResult> {
        self.primary.perform_background(action, target).await
    }

    async fn perform_ax_action(
        &self,
        target: &ActionTarget,
        action: crate::AxAction,
    ) -> Result<ActionResult> {
        match self.primary.perform_ax_action(target, action.clone()).await {
            Ok(result) => Ok(result),
            Err(primary_error) => {
                let params = serde_json::json!({ "target": target, "action": action });
                match self.call_sidecar("perform_ax_action", params).await {
                    Ok(result) => ActionResult::decode(result),
                    Err(_) => Err(primary_error),
                }
            }
        }
    }

    fn observation_binding(&self) -> Option<ObservationBinding> {
        self.primary.observation_binding()
    }

    fn preflight_handles_occlusion(&self) -> bool {
        self.primary.preflight_handles_occlusion()
    }

    async fn click_at(&self, point: Point, button: crate::MouseButton) -> Result<ActionResult> {
        self.execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(point),
            button,
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MouseButton, Tri};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailingPrimary {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ComputerAdapter for FailingPrimary {
        async fn wait_for(&self, _condition: WaitCondition, _timeout: Duration) -> Result<bool> {
            Ok(false)
        }

        async fn screenshot(&self, _region: Option<Rect>) -> Result<Screenshot> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(ComputerError::ScreenshotFailed("primary broken".to_string()))
        }

        async fn execute(&self, _action: DesktopAction) -> Result<ActionResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(ComputerError::UnsupportedPlatform("primary unsupported".to_string()))
        }

        async fn read_ui_tree(&self, _app: Option<&str>) -> Result<Vec<UiElement>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![UiElement {
                id: "native".to_string(),
                role: "window".to_string(),
                label: Some("native".to_string()),
                value: None,
                bounds: None,
                enabled: Tri::Unknown,
                focused: Tri::Unknown,
                actions: None,
                children: Vec::new(),
                children_count: None,
                truncated: false,
                protected: false,
            }])
        }

        async fn perform_ax_action(
            &self,
            _target: &ActionTarget,
            _action: crate::AxAction,
        ) -> Result<ActionResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(ComputerError::UnsupportedPlatform("no ax".to_string()))
        }
    }

    struct StablePrimary;

    #[async_trait::async_trait]
    impl ComputerAdapter for StablePrimary {
        async fn wait_for(&self, _condition: WaitCondition, _timeout: Duration) -> Result<bool> {
            Ok(false)
        }

        async fn screenshot(&self, _region: Option<Rect>) -> Result<Screenshot> {
            Ok(Screenshot::new("bmF0aXZl".to_string(), 99, 88))
        }

        async fn execute(&self, _action: DesktopAction) -> Result<ActionResult> {
            Ok(ActionResult::success("native did it"))
        }

        async fn read_ui_tree(&self, _app: Option<&str>) -> Result<Vec<UiElement>> {
            Ok(Vec::new())
        }

        async fn perform_ax_action(
            &self,
            _target: &ActionTarget,
            _action: crate::AxAction,
        ) -> Result<ActionResult> {
            Ok(ActionResult::success("native ax"))
        }
    }

    struct FakeScript {
        command: String,
        args: Vec<String>,
        dir: tempfile::TempDir,
    }

    impl FakeScript {
        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn push_arg(&mut self, arg: impl Into<String>) {
            self.args.push(arg.into());
        }
    }

    fn fake_script(python: &str, powershell: &str) -> FakeScript {
        let dir = tempfile::tempdir().expect("temp sidecar dir");
        if cfg!(windows) {
            let path = dir.path().join("sidecar.ps1");
            std::fs::write(&path, powershell).expect("write fake sidecar");
            FakeScript {
                command: "powershell.exe".to_string(),
                args: vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-ExecutionPolicy".to_string(),
                    "Bypass".to_string(),
                    "-File".to_string(),
                    path.to_string_lossy().into_owned(),
                ],
                dir,
            }
        } else {
            let path = dir.path().join("sidecar.py");
            std::fs::write(&path, python).expect("write fake sidecar");
            FakeScript {
                command: "python3".to_string(),
                args: vec![path.to_string_lossy().into_owned()],
                dir,
            }
        }
    }

    fn config(script: &FakeScript, mode: SidecarMode, timeout: Duration) -> SidecarConfig {
        SidecarConfig {
            command: script.command.clone(),
            args: script.args.clone(),
            mode,
            timeout,
        }
    }

    const RESPONDER_PY: &str = r#"
import json, sys
ACTIONS = {
    "execute": {"success": True, "message": "sidecar did it", "screenshot_after": None, "data": None, "evidence": None},
    "perform_ax_action": {"success": True, "message": "sidecar ax", "screenshot_after": None, "data": None, "evidence": None},
}
for line in sys.stdin:
    req = json.loads(line)
    method = req["method"]
    if method == "screenshot":
        result, ok = {"base64": "cG5n", "width": 4, "height": 3}, True
    elif method in ACTIONS:
        result, ok = ACTIONS[method], True
    else:
        result, ok = None, False
    sys.stdout.write(json.dumps({"id": req["id"], "ok": ok, "result": result, "error": None if ok else "no"}) + "\n")
    sys.stdout.flush()
"#;

    const RESPONDER_PS: &str = r#"
$ErrorActionPreference = 'Stop'
while ($true) {
  $line = [Console]::In.ReadLine()
  if ($null -eq $line) { break }
  $req = $line | ConvertFrom-Json
  $ok = $false
  $result = $null
  $errorText = 'no'
  if ($req.method -eq 'screenshot') {
    $result = @{ base64 = 'cG5n'; width = 4; height = 3 }
    $ok = $true
    $errorText = $null
  } elseif ($req.method -eq 'execute') {
    $result = @{ success = $true; message = 'sidecar did it'; screenshot_after = $null; data = $null; evidence = $null }
    $ok = $true
    $errorText = $null
  } elseif ($req.method -eq 'perform_ax_action') {
    $result = @{ success = $true; message = 'sidecar ax'; screenshot_after = $null; data = $null; evidence = $null }
    $ok = $true
    $errorText = $null
  }
  $resp = @{ id = $req.id; ok = $ok; result = $result; error = $errorText } | ConvertTo-Json -Compress -Depth 8
  [Console]::Out.WriteLine($resp)
  [Console]::Out.Flush()
}
"#;

    #[tokio::test]
    async fn sidecar_handles_screenshot_when_primary_fails() {
        let script = fake_script(RESPONDER_PY, RESPONDER_PS);
        let primary = FailingPrimary { calls: AtomicUsize::new(0) };
        let adapter = SidecarComputerAdapter::new(
            Box::new(primary),
            config(&script, SidecarMode::Fallback, Duration::from_secs(5)),
        );
        let shot = adapter.screenshot(None).await.expect("sidecar screenshot");
        assert_eq!(shot.width, 4);
        assert_eq!(shot.height, 3);
    }

    #[tokio::test]
    async fn sidecar_fallback_keeps_primary_success() {
        let script = fake_script(RESPONDER_PY, RESPONDER_PS);
        let primary = Arc::new(FailingPrimary { calls: AtomicUsize::new(0) });
        let adapter = SidecarComputerAdapter::new(
            Box::new(ArcPrimary(primary.clone())),
            config(&script, SidecarMode::Fallback, Duration::from_secs(5)),
        );
        let tree = adapter.read_ui_tree(None).await.expect("primary tree");
        assert_eq!(tree[0].label.as_deref(), Some("native"));
        assert_eq!(primary.calls.load(Ordering::SeqCst), 1);
    }

    struct ArcPrimary(Arc<FailingPrimary>);
    #[async_trait::async_trait]
    impl ComputerAdapter for ArcPrimary {
        async fn wait_for(&self, condition: WaitCondition, timeout: Duration) -> Result<bool> {
            self.0.wait_for(condition, timeout).await
        }

        async fn screenshot(&self, region: Option<Rect>) -> Result<Screenshot> {
            self.0.screenshot(region).await
        }
        async fn execute(&self, action: DesktopAction) -> Result<ActionResult> {
            self.0.execute(action).await
        }
        async fn read_ui_tree(&self, app: Option<&str>) -> Result<Vec<UiElement>> {
            self.0.read_ui_tree(app).await
        }
        async fn perform_ax_action(
            &self,
            target: &ActionTarget,
            action: crate::AxAction,
        ) -> Result<ActionResult> {
            self.0.perform_ax_action(target, action).await
        }
    }

    #[tokio::test]
    async fn sidecar_action_and_ax_fallback_decode_results() {
        let script = fake_script(RESPONDER_PY, RESPONDER_PS);
        let primary = FailingPrimary { calls: AtomicUsize::new(0) };
        let adapter = SidecarComputerAdapter::new(
            Box::new(primary),
            config(&script, SidecarMode::Fallback, Duration::from_secs(5)),
        );
        let result = adapter
            .execute(DesktopAction::Click {
                target: ClickTarget::Coordinate(Point::new(1, 2)),
                button: MouseButton::Left,
            })
            .await
            .expect("sidecar action");
        assert!(result.success);
        assert_eq!(result.message, "sidecar did it");
        let target = ActionTarget::point(1, 2);
        let result = adapter
            .perform_ax_action(&target, crate::AxAction::Focus)
            .await
            .expect("sidecar ax");
        assert_eq!(result.message, "sidecar ax");
    }

    #[tokio::test]
    async fn sidecar_prefer_uses_sidecar_first_and_falls_back_to_primary() {
        let script = fake_script(RESPONDER_PY, RESPONDER_PS);
        let adapter = SidecarComputerAdapter::new(
            Box::new(StablePrimary),
            config(&script, SidecarMode::Prefer, Duration::from_secs(5)),
        );
        let shot = adapter
            .screenshot(None)
            .await
            .expect("preferred sidecar screenshot");
        assert_eq!((shot.width, shot.height), (4, 3));

        let missing = SidecarConfig {
            command: format!("syscity-missing-sidecar-{}", std::process::id()),
            args: Vec::new(),
            mode: SidecarMode::Prefer,
            timeout: Duration::from_millis(200),
        };
        let adapter = SidecarComputerAdapter::new(Box::new(StablePrimary), missing);
        let shot = adapter
            .screenshot(None)
            .await
            .expect("primary fallback in prefer mode");
        assert_eq!((shot.width, shot.height), (99, 88));
    }

    const RESTART_PY: &str = r#"
import json, os, sys, time
marker = sys.argv[1]
mode = sys.argv[2]
if not os.path.exists(marker):
    open(marker, "w").close()
    if mode == "sleep":
        time.sleep(20)
    sys.exit(0)
for line in sys.stdin:
    req = json.loads(line)
    result = {"base64": "cG5n", "width": 4, "height": 3}
    sys.stdout.write(json.dumps({"id": req["id"], "ok": True, "result": result, "error": None}) + "\n")
    sys.stdout.flush()
"#;

    const RESTART_PS: &str = r#"
$marker = $args[0]
$mode = $args[1]
if (-not (Test-Path $marker)) {
  Set-Content -Path $marker -Value ''
  if ($mode -eq 'sleep') { Start-Sleep -Seconds 20 }
  exit 0
}
while ($true) {
  $line = [Console]::In.ReadLine()
  if ($null -eq $line) { break }
  $req = $line | ConvertFrom-Json
  $result = @{ base64 = 'cG5n'; width = 4; height = 3 }
  $resp = @{ id = $req.id; ok = $true; result = $result; error = $null } | ConvertTo-Json -Compress -Depth 6
  [Console]::Out.WriteLine($resp)
  [Console]::Out.Flush()
}
"#;

    async fn restart_after_first_failure(mode: &str) -> Screenshot {
        let mut script = fake_script(RESTART_PY, RESTART_PS);
        let marker = script.path("restart-marker");
        script.push_arg(marker.to_string_lossy().into_owned());
        script.push_arg(mode.to_string());
        let timeout = if cfg!(windows) {
            Duration::from_secs(5)
        } else {
            Duration::from_millis(300)
        };
        let adapter = SidecarComputerAdapter::new(
            Box::new(FailingPrimary { calls: AtomicUsize::new(0) }),
            config(&script, SidecarMode::Fallback, timeout),
        );
        adapter
            .screenshot(None)
            .await
            .expect("restarted sidecar screenshot")
    }

    #[tokio::test]
    async fn sidecar_restarts_after_timeout() {
        let shot = restart_after_first_failure("sleep").await;
        assert_eq!((shot.width, shot.height), (4, 3));
    }

    #[tokio::test]
    async fn sidecar_restarts_after_crash() {
        let shot = restart_after_first_failure("crash").await;
        assert_eq!((shot.width, shot.height), (4, 3));
    }
}
