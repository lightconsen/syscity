//! Shared helpers for platform adapters and embedding tool backends.

use serde_json::Value;

use crate::backend::{PlatformBackend, PlatformTool};
use crate::types::{Rect, Screenshot};
pub use crate::wait::{wait_for_condition, WaitHost};
/// Whether any GUI display server is available on this host.
pub fn has_display_server() -> bool {
    has_x11() || has_wayland() || cfg!(target_os = "macos") || cfg!(target_os = "windows")
}

/// Detect X11.
pub fn has_x11() -> bool {
    std::env::var("DISPLAY").is_ok() && std::env::var("WAYLAND_DISPLAY").is_err()
}

/// Detect Wayland.
pub fn has_wayland() -> bool {
    std::env::var("WAYLAND_DISPLAY").is_ok()
}

/// Escape text for embedding inside an AppleScript string literal (the caller
/// supplies the surrounding quotes). AppleScript treats both backslash and
/// double-quote as string delimiters; an unescaped quote ends the literal and
/// lets the rest of the text run as AppleScript.
pub fn apple_script_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out
}

/// Render text as a PowerShell single-quoted string literal. Inside single
/// quotes PowerShell does not expand variables or `$()` subexpressions; the
/// only escape needed is doubling a single quote.
pub fn powershell_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Character- (not byte-) bounded preview, safe for non-ASCII clipboard/log
/// text. A byte slice at a fixed offset panics when a multi-byte character
/// straddles it.
pub fn preview_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() > max_chars {
        format!("{}...", text.chars().take(max_chars).collect::<String>())
    } else {
        text.to_string()
    }
}

/// A screenshot tool's `region` argument, as a rectangle in screen points.
///
/// The computer adapters send the structured `{"x","y","width","height"}`
/// object, while every screenshot CLI these tools drive takes text in a
/// grammar of its own (`x,y,w,h`, `x,y WxH`, …). The *parsing* lives here
/// rather than in each platform so the shapes cannot drift: three adapters and
/// four tools all have to agree on what a region is, and a tool that silently
/// ignores one turns a close-up into a full-screen capture that the caller then
/// mistakes for a crop. Formatting for a particular CLI stays with that CLI,
/// because only it knows its separators.
///
/// `None` means "no usable region" — absent, malformed, or non-positive in
/// either dimension. Refusing is deliberate: a capture of a rectangle nobody
/// asked for is a wrong answer the caller cannot detect, while a missing crop
/// is at worst a wider view.
pub fn screenshot_region(args: &serde_json::Value) -> Option<(i64, i64, i64, i64)> {
    let region = args.get("region")?;
    if let Some(text) = region.as_str() {
        let parts: Vec<&str> = text.split([' ', ',', 'x']).map(str::trim).collect();
        let parts: Vec<&str> = parts.into_iter().filter(|p| !p.is_empty()).collect();
        if parts.len() != 4 {
            return None;
        }
        let values: Option<Vec<i64>> = parts.iter().map(|p| p.parse::<i64>().ok()).collect();
        return four(values?);
    }
    let x = region.get("x")?.as_i64()?;
    let y = region.get("y")?.as_i64()?;
    let width = region.get("width")?.as_i64()?;
    let height = region.get("height")?.as_i64()?;
    four(vec![x, y, width, height])
}

/// [`screenshot_region`], formatted as `x,y,w,h` — the form `maim -g`,
/// `import -crop` and `screencapture -R` all take.
pub fn screenshot_region_commas(args: &serde_json::Value) -> Option<String> {
    let (x, y, width, height) = screenshot_region(args)?;
    Some(format!("{x},{y},{width},{height}"))
}

/// [`screenshot_region`], formatted as `x,y WxH` — the form `grim -g` takes.
pub fn screenshot_region_grim(args: &serde_json::Value) -> Option<String> {
    let (x, y, width, height) = screenshot_region(args)?;
    Some(format!("{x},{y} {width}x{height}"))
}

/// Unpack four values and reject a rectangle with no area.
fn four(values: Vec<i64>) -> Option<(i64, i64, i64, i64)> {
    let [x, y, width, height]: [i64; 4] = values.try_into().ok()?;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some((x, y, width, height))
}

/// Width and height from a PNG `IHDR` or a JPEG `SOFn` header.
///
/// The screenshot tools know what they captured but do not all say so: the
/// macOS tool reports `width`/`height`, the x11, Wayland and Windows tools emit
/// only the payload. Reading the size off the bytes gives every adapter one
/// answer that cannot disagree with the picture being sent.
///
/// `(0, 0)` for anything whose header is not recognised. That is the honest
/// result for a payload nobody parsed — inventing a plausible size would make
/// a broken capture look like a working one.
pub fn image_dimensions(data: &[u8]) -> (u32, u32) {
    // PNG: signature + IHDR chunk — width at offset 16, height at offset 20.
    if data.len() >= 24 && data[..8] == [137, 80, 78, 71, 13, 10, 26, 10] {
        let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        return (w, h);
    }
    // JPEG: find the SOF marker (0xFF 0xC0..0xC3 and 0xC5..0xC7 all carry it).
    if data.len() > 4 && data[0] == 0xFF && data[1] == 0xD8 {
        let mut i = 2;
        while i + 4 < data.len() {
            if data[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = data[i + 1];
            if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7) {
                // Segment: length (2), precision (1), height (2), width (2).
                if i + 9 < data.len() {
                    let h = u16::from_be_bytes([data[i + 5], data[i + 6]]);
                    let w = u16::from_be_bytes([data[i + 7], data[i + 8]]);
                    return (w as u32, h as u32);
                }
                return (0, 0);
            }
            // Standalone markers carry no length.
            if (0xD0..=0xD9).contains(&marker) || marker == 0x01 {
                i += 2;
                continue;
            }
            if i + 2 >= data.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
            if seg_len < 2 {
                break;
            }
            i += 2 + seg_len;
        }
    }
    (0, 0)
}

/// Build a [`Screenshot`] from the `data` a screenshot tool returned.
///
/// This is the join that used to be written out by hand in every platform
/// adapter, and the reason it is one function now is that writing it three
/// times let it be wrong twice: the x11 and Windows adapters read a `base64`
/// key their tools have never emitted (they send `image_base64`), so every
/// capture on those platforms came back empty — no picture, no close-up, no
/// hover measurement — while reporting success. A hand-built struct also has to
/// remember `digest`, and two of the three literals had already been left
/// behind by the field's introduction.
///
/// Both key spellings are accepted because the desktop tools and the mobile
/// tools have always differed on this, and an adapter that guesses wrong about
/// which one it is talking to loses the whole frame.
pub fn screenshot_from_tool_data(data: Option<&serde_json::Value>) -> crate::Screenshot {
    let base64 = data
        .and_then(|d| {
            d.get("image_base64")
                .or_else(|| d.get("base64"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or_default()
        .to_string();

    // Measure the bytes rather than trusting a reported size: a tool that
    // forgot to report one would otherwise hand the caller a 0×0 picture that
    // still has pixels, and every scale computation downstream divides by it.
    let (width, height) = crate::types::base64_bytes(&base64)
        .map(|bytes| image_dimensions(&bytes))
        .filter(|(w, h)| *w != 0 && *h != 0)
        .unwrap_or_else(|| {
            let reported = |key: &str| {
                data.and_then(|d| d.get(key))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32
            };
            (reported("width"), reported("height"))
        });

    let mut screenshot = crate::Screenshot::new(base64, width, height);
    screenshot.file_path = data
        .and_then(|d| d.get("file_path"))
        .and_then(|v| v.as_str())
        .map(std::path::PathBuf::from);
    screenshot
}

/// Resolve a click target against an adapter's snapshot cache, lazily
/// re-reading the tree for label/native-id targets that are not in memory.
///
/// Shared by every desktop adapter: the mac/Windows/Linux copies were
/// identical and would drift on the lazy re-read rule.
pub async fn resolve_snapshot_target<A: crate::ComputerAdapter + ?Sized>(
    adapter: &A,
    snapshots: &crate::element_index::SnapshotCache,
    target: &crate::types::ClickTarget,
) -> crate::Result<crate::element_index::ActionTarget> {
    use crate::element_index::{parse_element_id, ActionTarget, ResolveError};
    use crate::types::ClickTarget;
    if let ClickTarget::Coordinate(p) = target {
        return Ok(ActionTarget::point(p.x, p.y));
    }
    // Snapshot-path ids must resolve against the snapshot that produced them.
    // Only a platform id or a label may trigger a lazy re-read.
    let lazy = match target {
        ClickTarget::ElementId(id) => parse_element_id(id).is_none(),
        _ => true,
    };
    let mut resolution = snapshots.resolve(target).await;
    if lazy && matches!(resolution, Err(ResolveError::NotFound(_)) | Err(ResolveError::NoSnapshot))
    {
        adapter.read_ui_tree(None).await?;
        resolution = snapshots.resolve(target).await;
    }
    resolution.map_err(|e| e.into_computer_error())
}

/// Invoke a platform screenshot tool through the backend and decode its
/// standard payload.
pub async fn screenshot_via_tool(
    backend: &dyn PlatformBackend,
    tool: PlatformTool,
    region: Option<Rect>,
) -> crate::Result<Screenshot> {
    let args = if let Some(r) = region {
        serde_json::json!({
            "region": { "x": r.x, "y": r.y, "width": r.width, "height": r.height }
        })
    } else {
        serde_json::json!({})
    };
    let result = backend
        .execute(tool, args)
        .await
        .ok_or_else(|| crate::ComputerError::ToolFailed("screenshot tool not found".to_string()))?
        .map_err(crate::ComputerError::ToolFailed)?;
    if !result.success {
        return Err(crate::ComputerError::ScreenshotFailed(result.error.unwrap_or_default()));
    }
    Ok(screenshot_from_tool_data(result.data.as_ref()))
}

/// Run an accessibility platform tool and return its `data` payload.
pub async fn accessibility_via_tool(
    backend: &dyn PlatformBackend,
    tool: PlatformTool,
    args: Value,
) -> crate::Result<Value> {
    let result = backend
        .execute(tool, args)
        .await
        .ok_or_else(|| {
            crate::ComputerError::ToolFailed("accessibility tool not found".to_string())
        })?
        .map_err(crate::ComputerError::ToolFailed)?;
    if !result.success {
        let message = result.error.clone().unwrap_or_default();
        return Err(crate::accessibility_read_error(result.data.as_ref(), &message, false));
    }
    Ok(result.data.unwrap_or(Value::Null))
}

/// Run a desktop-control action through the backend and map the tool result
/// into the adapter's `ActionResult`.
pub async fn run_action_tool(
    backend: &dyn PlatformBackend,
    tool: PlatformTool,
    args: Value,
    tool_missing: &str,
) -> crate::Result<crate::ActionResult> {
    let result = backend
        .execute(tool, args)
        .await
        .ok_or_else(|| crate::ComputerError::ToolFailed(tool_missing.to_string()))?
        .map_err(crate::ComputerError::ToolFailed)?;
    if !result.success {
        return Err(crate::ComputerError::ToolFailed(
            result
                .error
                .unwrap_or_else(|| "the action reported failure without a reason".to_string()),
        ));
    }
    Ok(crate::ActionResult::success(result.output))
}

/// Check whether a command answers on PATH.
pub fn has_command(cmd: &str) -> bool {
    std::process::Command::new(cmd)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Result of running one external command with optional wall-clock timeout.
#[derive(Debug, Clone)]
pub struct ProcessOutput {
    pub status: Option<std::process::ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}

/// Process execution abstraction for mobile ADB/libimobiledevice helpers.
#[async_trait::async_trait]
pub trait ProcessBackend: Send + Sync {
    async fn run_argv(
        &self,
        argv: &[String],
        timeout: Option<std::time::Duration>,
    ) -> std::io::Result<ProcessOutput>;
}

static PROCESS_BACKEND: std::sync::OnceLock<std::sync::Arc<dyn ProcessBackend>> =
    std::sync::OnceLock::new();

/// Install the host process backend (syscity installs one preserving APK/IOS
/// process-runner behaviour). Returns false if already installed.
pub fn install_process_backend(backend: std::sync::Arc<dyn ProcessBackend>) -> bool {
    PROCESS_BACKEND.set(backend).is_ok()
}

struct TokioProcessBackend;

#[async_trait::async_trait]
impl ProcessBackend for TokioProcessBackend {
    async fn run_argv(
        &self,
        argv: &[String],
        timeout: Option<std::time::Duration>,
    ) -> std::io::Result<ProcessOutput> {
        use tokio::io::AsyncReadExt as _;
        use tokio::process::Command;

        let (program, args) = argv
            .split_first()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty argv"))?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn()?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("missing stdout pipe"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| std::io::Error::other("missing stderr pipe"))?;
        let out_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            stdout.read_to_end(&mut buf).await.map(|_| buf)
        });
        let err_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            stderr.read_to_end(&mut buf).await.map(|_| buf)
        });

        let (status, timed_out) = if let Some(limit) = timeout {
            match tokio::time::timeout(limit, child.wait()).await {
                Ok(result) => (Some(result?), false),
                Err(_) => {
                    let _kill = child.kill().await;
                    let _wait = child.wait().await;
                    (None, true)
                }
            }
        } else {
            (Some(child.wait().await?), false)
        };
        let stdout = out_task
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))??;
        let stderr = err_task
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))??;
        Ok(ProcessOutput {
            status,
            stdout,
            stderr,
            timed_out,
        })
    }
}

fn process_backend() -> std::sync::Arc<dyn ProcessBackend> {
    PROCESS_BACKEND
        .get()
        .cloned()
        .unwrap_or_else(|| std::sync::Arc::new(TokioProcessBackend))
}

/// Run `cmd` with `args` through the host process backend.
pub async fn run_cmd(
    cmd: &str,
    args: &[&str],
) -> std::io::Result<(std::process::ExitStatus, String, String)> {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(cmd.to_string());
    argv.extend(args.iter().map(|s| s.to_string()));
    let out = process_backend().run_argv(&argv, None).await?;
    let status = out
        .status
        .ok_or_else(|| std::io::Error::other("process aborted without a status"))?;
    Ok((
        status,
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

/// Run `cmd` with `args` and return stdout as raw bytes.
pub async fn run_cmd_bytes(
    cmd: &str,
    args: &[&str],
) -> std::io::Result<(std::process::ExitStatus, Vec<u8>, String)> {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(cmd.to_string());
    argv.extend(args.iter().map(|s| s.to_string()));
    let out = process_backend().run_argv(&argv, None).await?;
    let status = out
        .status
        .ok_or_else(|| std::io::Error::other("process aborted without a status"))?;
    Ok((status, out.stdout, String::from_utf8_lossy(&out.stderr).into_owned()))
}

/// Run an argv vector (including argv[0]) with no timeout.
pub async fn run_cmd_with_argv(
    argv: &[String],
) -> std::io::Result<(std::process::ExitStatus, String, String)> {
    let out = process_backend().run_argv(argv, None).await?;
    let status = out
        .status
        .ok_or_else(|| std::io::Error::other("process aborted without a status"))?;
    Ok((
        status,
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

/// What a timeout-bounded command run observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Finished {
        status: std::process::ExitStatus,
        stdout: String,
        stderr: String,
    },
    TimedOut {
        stdout: String,
        stderr: String,
    },
    Failed(String),
}

/// Run `cmd` with `args` and a wall-clock timeout.
pub async fn run_cmd_timeout(cmd: &str, args: &[&str], timeout: std::time::Duration) -> RunOutcome {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(cmd.to_string());
    argv.extend(args.iter().map(|s| s.to_string()));
    match process_backend().run_argv(&argv, Some(timeout)).await {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            if out.timed_out {
                RunOutcome::TimedOut { stdout, stderr }
            } else if let Some(status) = out.status {
                RunOutcome::Finished { status, stdout, stderr }
            } else {
                RunOutcome::TimedOut { stdout, stderr }
            }
        }
        Err(e) => RunOutcome::Failed(e.to_string()),
    }
}
