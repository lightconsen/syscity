//! Linux Wayland clipboard tool using `wl-copy` / `wl-paste`.

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;
use tokio::time::{timeout, Duration};
use tracing::{info, warn};

use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};

/// Read from or write to the Wayland clipboard using `wl-clipboard`.
#[derive(Debug)]
pub struct ClipboardTool;

impl Default for ClipboardTool {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for ClipboardTool {
    fn name(&self) -> &str {
        "linux_wayland_clipboard"
    }

    fn description(&self) -> &str {
        "Read from or write to the Wayland clipboard using wl-clipboard. Supports text content. \
         Use 'get' to read, 'set' to write."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        crate::platform_tools::capabilities::clipboard_write(&["computer", "wayland", "clipboard"])
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Read or write clipboard content",
            serde_json::json!({
                "action": {
                    "type": "string",
                    "description": "Action: 'get' to read, 'set' to write",
                    "enum": ["get", "set"]
                },
                "text": {
                    "type": "string",
                    "description": "Text to write (required for 'set')"
                }
            }),
            vec!["action"],
        )
    }

    async fn execute(
        &self,
        args: Value,
        _context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("get");

        info!("Wayland clipboard action: {}", action);

        let caps = crate::platform_linux::wayland::probe();
        let diagnostics = caps.diagnostics();
        let required = match action {
            "get" => Some((&caps.clipboard_read, "read")),
            "set" => Some((&caps.clipboard_write, "write")),
            _ => None,
        };
        if let Some((capability, verb)) = required {
            if !capability.available {
                let reason = capability
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("Wayland clipboard {verb} unavailable"));
                let message =
                    format!("Wayland clipboard {verb} unavailable: {reason}. {diagnostics}");
                return Ok(ToolExecutionResult::error(message).with_data(serde_json::json!({
                    "backend": "wayland_cli",
                    "capability_available": false,
                    "action": action,
                    "reason": reason,
                    "diagnostics": diagnostics,
                    "capabilities": caps,
                })));
            }
        }

        match action {
            "get" => {
                let output = timeout(
                    Duration::from_secs(5),
                    Command::new("wl-paste").args(["--no-newline"]).output(),
                )
                .await;

                match output {
                    Ok(Ok(out)) if out.status.success() => {
                        let text = String::from_utf8_lossy(&out.stdout);
                        Ok(ToolExecutionResult::success(format!(
                            "Clipboard content ({} chars): {}",
                            text.len(),
                            crate::platform_common::preview_chars(&text, 200)
                        ))
                        .with_data(serde_json::json!({
                            "text": text.as_ref(),
                            "length": text.len(),
                            "backend": "wayland_cli",
                            "diagnostics": diagnostics
                        })))
                    }
                    Ok(Ok(out)) => {
                        let stderr = String::from_utf8_lossy(&out.stderr);
                        Ok(ToolExecutionResult::error(format!("wl-paste failed: {}", stderr)))
                    }
                    Ok(Err(e)) => {
                        Ok(ToolExecutionResult::error(format!("Failed to run wl-paste: {}", e)))
                    }
                    Err(_) => Ok(ToolExecutionResult::error("wl-paste timed out".to_string())),
                }
            }
            "set" => {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                let output = timeout(Duration::from_secs(5), async {
                    let mut child = Command::new("wl-copy")
                        .stdin(std::process::Stdio::piped())
                        .spawn()?;
                    use tokio::io::AsyncWriteExt;
                    if let Some(mut stdin) = child.stdin.take() {
                        if let Err(e) = stdin.write_all(text.as_bytes()).await {
                            warn!("Failed to write to wl-copy stdin: {}", e);
                        }
                        if let Err(e) = stdin.shutdown().await {
                            warn!("Failed to shutdown wl-copy stdin: {}", e);
                        }
                    }
                    child.wait().await
                })
                .await;

                match output {
                    Ok(Ok(status)) if status.success() => Ok(ToolExecutionResult::success(
                        format!("Clipboard set ({} chars)", text.len()),
                    )
                    .with_data(serde_json::json!({
                        "length": text.len(),
                        "backend": "wayland_cli",
                        "diagnostics": diagnostics
                    }))),
                    Ok(Ok(_)) => {
                        Ok(ToolExecutionResult::error("wl-copy exited with error".to_string()))
                    }
                    Ok(Err(e)) => {
                        Ok(ToolExecutionResult::error(format!("wl-copy process error: {}", e)))
                    }
                    Err(_) => Ok(ToolExecutionResult::error("wl-copy timed out".to_string())),
                }
            }
            _ => Ok(ToolExecutionResult::error(format!(
                "Unknown action: {}. Use 'get' or 'set'.",
                action
            ))),
        }
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        std::env::var("WAYLAND_DISPLAY").is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clipboard_tool_creation() {
        let tool = ClipboardTool::new();
        assert_eq!(tool.name(), "linux_wayland_clipboard");
    }
}
