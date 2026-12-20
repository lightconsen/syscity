//! AppleScript execution tool for macOS automation.

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::{timeout, Duration};
use tracing::{info, warn};

use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};

/// Which language `osascript` should read the script in.
///
/// Only two are ever useful here. AppleScript drives applications through
/// System Events; JavaScript is the shorter road to the Core Graphics
/// functions AppleScript has no verb for (posting a pointer move).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptLanguage {
    /// The default: `osascript -` with no language flag.
    AppleScript,
    /// `osascript -l JavaScript`.
    JavaScript,
}

impl ScriptLanguage {
    /// The `osascript` arguments that select this language.
    ///
    /// AppleScript is the default, so passing its flag would only be a
    /// second way to say nothing. JavaScript needs both the `-l` option and
    /// its language name; passing only the name makes `osascript` treat
    /// "JavaScript" as the script file path.
    pub fn args(self) -> &'static [&'static str] {
        match self {
            Self::AppleScript => &[],
            Self::JavaScript => &["-l", "JavaScript"],
        }
    }
}

/// Result of an AppleScript execution.
#[derive(Debug, Clone, Serialize)]
pub struct AppleScriptResult {
    pub success: bool,
    pub output: String,
    pub error: Option<String>,
}

/// Execute AppleScript on macOS using `osascript`.
#[derive(Debug)]
pub struct AppleScriptTool;

impl Default for AppleScriptTool {
    fn default() -> Self {
        Self::new()
    }
}

impl AppleScriptTool {
    pub fn new() -> Self {
        Self
    }

    /// Execute an AppleScript string and return the result.
    pub async fn execute_script(script: &str, timeout_secs: u64) -> AppleScriptResult {
        Self::execute_script_in(script, timeout_secs, ScriptLanguage::AppleScript).await
    }

    /// Execute a script in the given language and return the result.
    ///
    /// The JavaScript variant (`osascript -l JavaScript`) is how the adapter
    /// reaches Core Graphics — a pointer move has no AppleScript verb, but
    /// `CGEventPost` is one line of JXA. Routing it through this tool rather
    /// than a second one keeps a single approval gate and a single target
    /// lock in front of everything that drives the screen.
    pub async fn execute_script_in(
        script: &str,
        timeout_secs: u64,
        language: ScriptLanguage,
    ) -> AppleScriptResult {
        info!("Executing {:?} script ({} chars)", language, script.len());

        let script_owned = script.to_string();

        // Spawn child first so we can kill it if the timeout fires. The child
        // is moved into `wait_with_output`; kill_on_drop makes dropping that
        // future on timeout actually terminate the process (the previous
        // manual kill branch never saw the taken handle).
        let mut command = Command::new("osascript");
        command.kill_on_drop(true);
        command.args(language.args());
        let mut child = match command
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                warn!("Failed to spawn osascript: {}", e);
                return AppleScriptResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("Failed to spawn osascript: {}", e)),
                };
            }
        };

        if let Some(mut stdin) = child.stdin.take() {
            if let Err(e) = stdin.write_all(script_owned.as_bytes()).await {
                warn!("Failed to write to osascript stdin: {}", e);
            }
        }

        let mut child_opt = Some(child);
        let wait_result = timeout(Duration::from_secs(timeout_secs), async {
            let Some(c) = child_opt.take() else {
                return Err(std::io::Error::other("child handle missing"));
            };
            c.wait_with_output().await
        })
        .await;

        match wait_result {
            Ok(Ok(output)) => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).to_string();

                AppleScriptResult {
                    success: output.status.success(),
                    output: stdout,
                    error: if output.status.success() || stderr.is_empty() {
                        None
                    } else {
                        Some(stderr)
                    },
                }
            }
            Ok(Err(e)) => {
                warn!("Failed to collect osascript output: {}", e);
                AppleScriptResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("Failed to collect osascript output: {}", e)),
                }
            }
            Err(_) => {
                warn!("osascript timed out after {}s, killing process", timeout_secs);
                if let Some(mut c) = child_opt {
                    let _ = c.kill().await;
                }
                AppleScriptResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("osascript timed out after {} seconds", timeout_secs)),
                }
            }
        }
    }
}

#[async_trait]
impl Tool for AppleScriptTool {
    fn name(&self) -> &str {
        "applescript"
    }

    fn description(&self) -> &str {
        "Execute AppleScript on macOS using `osascript`. Use to automate macOS applications, query \
         UI state, control system settings, or interact with app-specific APIs."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        // Any AppleScript is arbitrary code in the user's session: it can drive
        // apps, change settings, read files and send the result somewhere.
        crate::platform_tools::capabilities::arbitrary_code(&["computer", "macos", "script"])
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Execute AppleScript",
            serde_json::json!({
                "script": {
                    "type": "string",
                    "description": "The AppleScript source code to execute"
                },
                "language": {
                    "type": "string",
                    "enum": ["AppleScript", "JavaScript"],
                    "description": "Script language. AppleScript (default) drives apps through \
                                    System Events; JavaScript reaches Core Graphics functions \
                                    such as CGEventPost.",
                    "default": "AppleScript"
                },
                "timeout": {
                    "type": "integer",
                    "description": "Timeout in seconds",
                    "default": 30
                }
            }),
            vec!["script"],
        )
    }

    async fn execute(
        &self,
        args: Value,
        _context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        // One pointer and one focus: two conversations must not drive this
        // display at once. See `tools::target_lock`.
        let _target = crate::platform_tools::target_lock::TargetLocks::global()
            .lock_across_processes(crate::platform_tools::target_lock::DESKTOP)
            .await;
        let script = args["script"]
            .as_str()
            .ok_or_else(|| crate::ComputerError::Other("Missing 'script' argument".to_string()))?;

        let timeout_secs = args["timeout"].as_u64().unwrap_or(30);

        let language = match args["language"].as_str() {
            Some("JavaScript") | Some("javascript") | Some("jxa") => ScriptLanguage::JavaScript,
            _ => ScriptLanguage::AppleScript,
        };

        let result = Self::execute_script_in(script, timeout_secs, language).await;

        let json = serde_json::to_string_pretty(&result).map_err(crate::ComputerError::from)?;

        if result.success {
            Ok(ToolExecutionResult::success(json).with_data(serde_json::to_value(result)?))
        } else {
            Ok(ToolExecutionResult::error(result.error.clone().unwrap_or_default())
                .with_data(serde_json::to_value(result)?))
        }
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        cfg!(target_os = "macos")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_applescript_tool_creation() {
        let tool = AppleScriptTool::new();
        assert_eq!(tool.name(), "applescript");
        assert!(tool.description().contains("AppleScript"));
    }

    #[test]
    fn javascript_language_passes_the_osascript_l_flag() {
        assert!(ScriptLanguage::AppleScript.args().is_empty());
        assert_eq!(ScriptLanguage::JavaScript.args(), &["-l", "JavaScript"]);
    }
}
