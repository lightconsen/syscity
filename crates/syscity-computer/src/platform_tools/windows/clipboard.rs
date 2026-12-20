//! Windows clipboard tool: native Win32 clipboard by default; legacy
//! PowerShell path behind `SYSCITY_WINDOWS_NATIVE_CLIPBOARD=0`.

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;
use tokio::time::{timeout, Duration};
use tracing::info;

use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};

/// Read from or write to the Windows clipboard.
#[derive(Debug)]
pub struct ClipboardTool;

impl Default for ClipboardTool {
    fn default() -> Self {
        Self::new()
    }
}

/// Shape a raw clipboard read exactly like the legacy tool did: trim
/// surrounding whitespace, map empty content to `[EMPTY]`, display the empty
/// marker as "Clipboard is empty" and preview long text to 200 chars.
fn clipboard_get_result(raw: &str) -> ToolExecutionResult {
    let text = crate::platform_windows::win32_text::normalize_clipboard_text(raw);
    let length = text.len();
    let display = if text == crate::platform_windows::win32_text::EMPTY_CLIPBOARD_MARKER {
        "Clipboard is empty".to_string()
    } else {
        format!(
            "Clipboard ({} chars): {}",
            length,
            crate::platform_common::preview_chars(&text, 200)
        )
    };
    ToolExecutionResult::success(display).with_data(serde_json::json!({
        "text": text,
        "length": length
    }))
}

/// Legacy success shape for a clipboard write.
fn clipboard_set_success(length: usize) -> ToolExecutionResult {
    ToolExecutionResult::success(format!("Clipboard set ({} chars)", length))
}

impl ClipboardTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for ClipboardTool {
    fn name(&self) -> &str {
        "windows_clipboard"
    }

    fn description(&self) -> &str {
        "Read from or write to the Windows clipboard. Supports Unicode text content. Uses native \
         Win32 by default; `SYSCITY_WINDOWS_NATIVE_CLIPBOARD=0` selects the legacy PowerShell \
         path. Use 'get' to read, 'set' to write."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        crate::platform_tools::capabilities::clipboard_write(&["computer", "windows", "clipboard"])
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
        info!("Windows clipboard action: {}", action);

        match action {
            "get" => {
                #[cfg(target_os = "windows")]
                if crate::platform_windows::env::WindowsNativeSwitches::from_env().native_clipboard
                {
                    let task = tokio::task::spawn_blocking(
                        crate::platform_windows::win32::clipboard_read_text,
                    );
                    let outcome = timeout(Duration::from_secs(5), task).await;
                    return Ok(match outcome {
                        Err(_) => {
                            ToolExecutionResult::error("Clipboard read timed out".to_string())
                        }
                        Ok(Err(join_error)) => ToolExecutionResult::error(format!(
                            "Get-Clipboard failed: native clipboard task failed: {join_error}"
                        )),
                        Ok(Ok(Err(detail))) => {
                            ToolExecutionResult::error(format!("Get-Clipboard failed: {detail}"))
                        }
                        Ok(Ok(Ok(raw))) => clipboard_get_result(&raw),
                    });
                }

                let script = r#"
Add-Type -AssemblyName System.Windows.Forms
$text = [System.Windows.Forms.Clipboard]::GetText()
if ($text -eq $null -or $text -eq '') {
    "[EMPTY]"
} else {
    $text
}
"#;
                let output = timeout(
                    Duration::from_secs(5),
                    Command::new("powershell")
                        .args([
                            "-NoProfile",
                            "-ExecutionPolicy",
                            "Bypass",
                            "-Command",
                            script,
                        ])
                        .output(),
                )
                .await;

                match output {
                    Ok(Ok(out)) if out.status.success() => {
                        let raw = String::from_utf8_lossy(&out.stdout);
                        Ok(clipboard_get_result(&raw))
                    }
                    Ok(Ok(out)) => {
                        let stderr = String::from_utf8_lossy(&out.stderr);
                        Ok(ToolExecutionResult::error(format!("Get-Clipboard failed: {}", stderr)))
                    }
                    Ok(Err(e)) => {
                        Ok(ToolExecutionResult::error(format!("Failed to run PowerShell: {}", e)))
                    }
                    Err(_) => {
                        Ok(ToolExecutionResult::error("Clipboard read timed out".to_string()))
                    }
                }
            }
            "set" => {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                #[cfg(target_os = "windows")]
                if crate::platform_windows::env::WindowsNativeSwitches::from_env().native_clipboard
                {
                    let for_task = text.clone();
                    let task = tokio::task::spawn_blocking(move || {
                        crate::platform_windows::win32::clipboard_write_text(&for_task)
                    });
                    let outcome = timeout(Duration::from_secs(5), task).await;
                    return Ok(match outcome {
                        Err(_) => {
                            ToolExecutionResult::error("Clipboard write timed out".to_string())
                        }
                        Ok(Err(join_error)) => ToolExecutionResult::error(format!(
                            "Set-Clipboard failed: native clipboard task failed: {join_error}"
                        )),
                        Ok(Ok(Err(detail))) => {
                            ToolExecutionResult::error(format!("Set-Clipboard failed: {detail}"))
                        }
                        Ok(Ok(Ok(()))) => clipboard_set_success(text.len()),
                    });
                }

                let script = format!(
                    r#"
Add-Type -AssemblyName System.Windows.Forms
[System.Windows.Forms.Clipboard]::SetText('{}')
"#,
                    text.replace("'", "''")
                );
                let output = timeout(
                    Duration::from_secs(5),
                    Command::new("powershell")
                        .args([
                            "-NoProfile",
                            "-ExecutionPolicy",
                            "Bypass",
                            "-Command",
                            &script,
                        ])
                        .output(),
                )
                .await;

                match output {
                    Ok(Ok(out)) if out.status.success() => Ok(clipboard_set_success(text.len())),
                    Ok(Ok(out)) => {
                        let stderr = String::from_utf8_lossy(&out.stderr);
                        Ok(ToolExecutionResult::error(format!("Set-Clipboard failed: {}", stderr)))
                    }
                    Ok(Err(e)) => {
                        Ok(ToolExecutionResult::error(format!("Failed to run PowerShell: {}", e)))
                    }
                    Err(_) => {
                        Ok(ToolExecutionResult::error("Clipboard write timed out".to_string()))
                    }
                }
            }
            _ => Ok(ToolExecutionResult::error(format!(
                "Unknown action: {}. Use 'get' or 'set'.",
                action
            ))),
        }
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        cfg!(target_os = "windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clipboard_tool_creation() {
        let tool = ClipboardTool::new();
        assert_eq!(tool.name(), "windows_clipboard");
    }

    #[test]
    fn clipboard_get_result_normalizes_empty_as_marker() {
        let result = clipboard_get_result(" \r\n");
        assert!(result.success);
        assert_eq!(result.output, "Clipboard is empty");
        let data = result.data.expect("structured payload");
        assert_eq!(data["text"], "[EMPTY]");
        assert_eq!(data["length"], 7);
    }

    #[test]
    fn clipboard_get_result_trims_text_previews_long_values_and_reports_bytes() {
        let result = clipboard_get_result("  hello \n");
        assert_eq!(result.output, "Clipboard (5 chars): hello");
        let data = result.data.expect("structured payload");
        assert_eq!(data["text"], "hello");
        assert_eq!(data["length"], 5);

        let long = "a".repeat(210);
        let long_result = clipboard_get_result(&long);
        assert_eq!(long_result.output, format!("Clipboard (210 chars): {}...", "a".repeat(200)));

        let multi = "é".repeat(205);
        let multi_result = clipboard_get_result(&multi);
        assert_eq!(multi_result.output, format!("Clipboard (410 chars): {}...", "é".repeat(200)));
    }

    #[test]
    fn clipboard_set_result_reports_length_without_extra_data() {
        let empty = clipboard_set_success(0);
        assert!(empty.success);
        assert_eq!(empty.output, "Clipboard set (0 chars)");
        assert!(empty.data.is_none());

        let result = clipboard_set_success(12);
        assert!(result.success);
        assert_eq!(result.output, "Clipboard set (12 chars)");
        assert!(result.data.is_none());
    }
}
