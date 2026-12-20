//! Windows notification tool — send desktop notifications.
//!
//! Native Win32 tray-balloon delivery through `Shell_NotifyIconW` on a hidden
//! owner window by default; the legacy PowerShell `NotifyIcon.ShowBalloonTip`
//! path remains behind `SYSCITY_WINDOWS_NATIVE_NOTIFICATION=0`. Listening to
//! notifications is not supported without a dedicated Win32 COM listener.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tokio::time::{timeout, Duration};
use tracing::{info, warn};

use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};

/// Action types for notification management.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationAction {
    /// Display a desktop (toast) notification.
    Send,
    /// Monitor incoming notifications (not supported on Windows via
    /// PowerShell).
    Listen,
}

/// Tool for sending desktop notifications on Windows.
#[derive(Debug)]
pub struct NotificationTool;

impl Default for NotificationTool {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationTool {
    pub fn new() -> Self {
        Self
    }

    async fn run_cmd(cmd: &str, args: &[&str], timeout_secs: u64) -> Option<(bool, String)> {
        let result =
            timeout(Duration::from_secs(timeout_secs), Command::new(cmd).args(args).output()).await;

        match result {
            Ok(Ok(output)) => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                let combined = if stderr.is_empty() {
                    stdout
                } else {
                    format!("{stdout}\n{stderr}")
                };
                Some((output.status.success(), combined))
            }
            Ok(Err(e)) => {
                warn!("Failed to run {}: {}", cmd, e);
                None
            }
            Err(_) => {
                warn!("{} timed out", cmd);
                None
            }
        }
    }

    /// Dispatch a native balloon notification on a blocking thread, bounded by
    /// the legacy 15-second command budget.
    #[cfg(target_os = "windows")]
    async fn do_send_native(title: &str, message: &str) -> (bool, String) {
        let title = title.to_string();
        let message = message.to_string();
        let task = tokio::task::spawn_blocking(move || {
            crate::platform_windows::win32::send_balloon_notification(&title, &message)
        });
        match timeout(Duration::from_secs(15), task).await {
            Ok(Ok(Ok(()))) => (true, String::new()),
            Ok(Ok(Err(detail))) => {
                warn!("Native Windows notification failed: {detail}");
                (false, detail)
            }
            Ok(Err(error)) => {
                warn!("Native Windows notification task failed: {error}");
                (false, format!("Native notification task failed: {error}"))
            }
            Err(_) => {
                warn!("Native Windows notification timed out");
                (false, "Native notification timed out".to_string())
            }
        }
    }

    /// Shape a send outcome in the legacy result/data contract.
    fn notification_send_result(success: bool, output: String) -> ToolExecutionResult {
        let data = serde_json::json!({
            "action": "send",
            "success": success,
            "output": output.clone(),
        });
        if success {
            ToolExecutionResult::success("Notification send completed").with_data(data)
        } else {
            ToolExecutionResult::error(output).with_data(data)
        }
    }

    async fn do_send(title: &str, message: &str) -> (bool, String) {
        // Use PowerShell to create a Windows toast notification via
        // the System.Windows.Forms NotifyIcon (works on all Windows versions).
        let ps_script = format!(
            r#"
            Add-Type -AssemblyName System.Windows.Forms
            $icon = New-Object System.Windows.Forms.NotifyIcon
            $icon.Icon = [System.Drawing.SystemIcons]::Information
            $icon.BalloonTipTitle = {}
            $icon.BalloonTipText = {}
            $icon.Visible = $true
            $icon.ShowBalloonTip(5000)
            Start-Sleep -Milliseconds 200
            $icon.Dispose()
            "#,
            crate::platform_common::powershell_literal(title),
            crate::platform_common::powershell_literal(message),
        );

        match Self::run_cmd("powershell", &["-NoProfile", "-Command", &ps_script], 15).await {
            Some((success, output)) => (success, output),
            None => (false, "Failed to execute PowerShell notification script".to_string()),
        }
    }
}

#[async_trait]
impl Tool for NotificationTool {
    fn name(&self) -> &str {
        "windows_notification"
    }

    fn description(&self) -> &str {
        "Send desktop notifications on Windows. Uses native Win32 tray balloons by default \
         (title and body are truncated to the shell's 63- and 255-code-unit limits); \
         `SYSCITY_WINDOWS_NATIVE_NOTIFICATION=0` selects the legacy PowerShell NotifyIcon path. \
         Supports title and message. Listening to notifications is not available on Windows."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        crate::platform_tools::capabilities::notice(&["computer", "windows", "notification"])
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Send a desktop notification",
            serde_json::json!({
                "action": {
                    "type": "string",
                    "description": "Action: 'send' to display a notification (listen is not supported)",
                    "enum": ["send", "listen"]
                },
                "title": {
                    "type": "string",
                    "description": "Notification title (required for 'send')"
                },
                "message": {
                    "type": "string",
                    "description": "Notification body message (required for 'send')"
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
        let action_str = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("send");

        if action_str == "listen" {
            return Ok(ToolExecutionResult::error(
                "Listening to notifications is not supported on Windows. Use 'send' to display \
                 a notification instead."
                    .to_string(),
            ));
        }

        let title = args.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let message = args.get("message").and_then(|v| v.as_str()).unwrap_or("");

        if title.is_empty() || message.is_empty() {
            return Ok(ToolExecutionResult::error(
                "'title' and 'message' are required for send action".to_string(),
            ));
        }

        info!("Sending Windows notification: {} — {}", title, message);
        #[cfg(target_os = "windows")]
        if crate::platform_windows::env::WindowsNativeSwitches::from_env().native_notification {
            let (success, output) = Self::do_send_native(title, message).await;
            return Ok(Self::notification_send_result(success, output));
        }
        let (success, output) = Self::do_send(title, message).await;
        Ok(Self::notification_send_result(success, output))
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        cfg!(target_os = "windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_notification_tool_name() {
        let tool = NotificationTool::new();
        assert_eq!(tool.name(), "windows_notification");
    }

    #[test]
    fn test_notification_tool_schema() {
        let tool = NotificationTool::new();
        let schema = tool.parameters_schema();
        assert!(schema.get("properties").is_some());
    }

    #[test]
    fn send_result_preserves_success_and_failure_shapes() {
        let ok = NotificationTool::notification_send_result(true, String::new());
        assert!(ok.success);
        assert_eq!(ok.output, "Notification send completed");
        assert!(ok.error.is_none());
        let data = ok.data.expect("structured payload");
        assert_eq!(data["action"], "send");
        assert_eq!(data["success"], true);
        assert_eq!(data["output"], "");

        let failed_raw = "Shell_NotifyIconW(NIM_MODIFY) failed with error 0".to_string();
        let failed = NotificationTool::notification_send_result(false, failed_raw.clone());
        assert!(!failed.success);
        assert_eq!(failed.output, "");
        assert_eq!(failed.error.as_deref(), Some(failed_raw.as_str()));
        let data = failed.data.expect("structured payload");
        assert_eq!(data["action"], "send");
        assert_eq!(data["success"], false);
        assert_eq!(data["output"], failed_raw);
    }

    #[test]
    fn balloon_fields_truncate_to_shell_limits_on_scalar_boundaries() {
        use crate::platform_windows::win32_text::write_utf16_field;
        let mut title = [0u16; 64];
        assert_eq!(write_utf16_field(&"T".repeat(100), &mut title), 63);
        assert_eq!(title[63], 0);
        let mut body = [0u16; 256];
        assert_eq!(write_utf16_field(&"B".repeat(300), &mut body), 255);
        assert_eq!(body[255], 0);

        let mut emoji_title = [0u16; 4];
        assert_eq!(write_utf16_field("ab\u{1F600}", &mut emoji_title), 2);
        assert_eq!(emoji_title, [b'a' as u16, b'b' as u16, 0, 0]);
    }
}
