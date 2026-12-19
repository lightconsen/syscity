//! Log analyzer tool — read and search system and application logs.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tokio::time::{timeout, Duration};

use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};

/// Action types for log analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogAction {
    Read,
    Search,
    Follow,
}

/// A single log line.
#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
    pub timestamp: Option<String>,
    pub unit: Option<String>,
    pub level: Option<String>,
    pub message: String,
}

/// Tool for reading and searching system logs.
#[derive(Debug)]
pub struct LogAnalyzerTool;

impl Default for LogAnalyzerTool {
    fn default() -> Self {
        Self::new()
    }
}

impl LogAnalyzerTool {
    pub fn new() -> Self {
        Self
    }

    async fn read_journalctl(
        service: Option<&str>,
        lines: usize,
        since: Option<&str>,
    ) -> Vec<LogLine> {
        let lines_str = lines.to_string();
        let mut args: Vec<&str> = vec!["--no-pager", "-n", &lines_str];
        if let Some(svc) = service {
            args.push("-u");
            args.push(svc);
        }
        if let Some(s) = since {
            args.push("--since");
            args.push(s);
        }

        let result =
            timeout(Duration::from_secs(15), Command::new("journalctl").args(&args).output()).await;

        match result {
            Ok(Ok(output)) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                stdout
                    .lines()
                    .map(|line| {
                        // Try to parse: "Jan 15 10:23:00 hostname service[level]: message"
                        // or systemd-style: "Jan 15 10:23:00 app[1234]: message"
                        // Slice by checked char boundaries: a non-ASCII line
                        // whose byte 15/16 lands inside a character must not
                        // panic this parser.
                        let (Some(ts), Some(rest)) = (line.get(..15), line.get(16..)) else {
                            return LogLine {
                                timestamp: None,
                                unit: None,
                                level: None,
                                message: line.to_string(),
                            };
                        };
                        // Find first ':' to separate prefix from message
                        if let Some(pos) = rest.find(':') {
                            let prefix = &rest[..pos];
                            let message = rest[pos + 1..].trim().to_string();
                            // Extract unit and level from prefix like "nginx[1234]" or "app[1234]:"
                            let unit = prefix.split('[').next().map(|s| s.to_string());
                            let level = None; // journalctl doesn't always include level inline
                            LogLine {
                                timestamp: Some(ts.to_string()),
                                unit,
                                level,
                                message,
                            }
                        } else {
                            LogLine {
                                timestamp: Some(ts.to_string()),
                                unit: None,
                                level: None,
                                message: rest.to_string(),
                            }
                        }
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    async fn grep_logs(pattern: &str, path: Option<&str>, lines: usize) -> Vec<LogLine> {
        // Run the programs directly with argv (no shell): `pattern` and `path`
        // are caller-supplied, and interpolating them into `$SHELL -c` turned
        // a search term into arbitrary command execution.
        let result = if let Some(p) = path {
            timeout(
                Duration::from_secs(15),
                Command::new("grep")
                    .args(["-i", "--"])
                    .arg(pattern)
                    .arg(p)
                    .output(),
            )
            .await
        } else {
            timeout(Duration::from_secs(15), Command::new("journalctl").arg("--no-pager").output())
                .await
        };

        let Ok(Ok(output)) = result else {
            return Vec::new();
        };
        if !output.status.success() && output.status.code() != Some(1) {
            // grep exits 1 for "no matches"; any other failure is a real error
            // and has no lines worth reporting.
            return Vec::new();
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let needle = pattern.to_lowercase();
        let mut matched: Vec<LogLine> = stdout
            .lines()
            // For the journalctl source the filter happens here rather than
            // through a shell pipeline. grep already filtered its own lines;
            // applying the same contains check is idempotent on those.
            .filter(|line| line.to_lowercase().contains(&needle))
            .map(|line| LogLine {
                timestamp: None,
                unit: None,
                level: None,
                message: line.to_string(),
            })
            .collect();
        if matched.len() > lines {
            matched = matched.split_off(matched.len() - lines);
        }
        matched
    }
}

#[async_trait]
impl Tool for LogAnalyzerTool {
    fn name(&self) -> &str {
        "log_analyzer"
    }

    fn description(&self) -> &str {
        "Read and search system logs using journalctl or grep. Supports reading recent logs, \
         filtering by service, time range, and pattern search."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        crate::platform_tools::capabilities::observe(&["linux", "admin", "logs"])
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Analyze system logs",
            serde_json::json!({
                "action": {
                    "type": "string",
                    "description": "Action: read | search | follow",
                    "enum": ["read", "search", "follow"]
                },
                "service": {
                    "type": "string",
                    "description": "Service name filter (e.g. nginx, sshd). Only for 'read' action with journalctl."
                },
                "lines": {
                    "type": "integer",
                    "description": "Maximum lines to return",
                    "default": 50
                },
                "since": {
                    "type": "string",
                    "description": "Time range for 'read' (e.g. '1 hour ago', '2024-01-01'). journalctl syntax."
                },
                "pattern": {
                    "type": "string",
                    "description": "Search pattern for 'search' action (case-insensitive grep)."
                },
                "path": {
                    "type": "string",
                    "description": "Log file path for 'search' (e.g. /var/log/nginx/error.log). If omitted, searches journalctl."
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
            .unwrap_or("read");
        let action = match action_str {
            "search" => LogAction::Search,
            "follow" => LogAction::Follow,
            _ => LogAction::Read,
        };

        let lines = args.get("lines").and_then(|v| v.as_i64()).unwrap_or(50) as usize;

        let logs = match action {
            LogAction::Read => {
                let service = args.get("service").and_then(|v| v.as_str());
                let since = args.get("since").and_then(|v| v.as_str());
                Self::read_journalctl(service, lines, since).await
            }
            LogAction::Search => {
                let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
                let path = args.get("path").and_then(|v| v.as_str());
                if pattern.is_empty() {
                    return Ok(ToolExecutionResult::error(
                        "'pattern' is required for search action".to_string(),
                    ));
                }
                Self::grep_logs(pattern, path, lines).await
            }
            LogAction::Follow => {
                // Follow is read-only; return a limited read instead
                let service = args.get("service").and_then(|v| v.as_str());
                Self::read_journalctl(service, lines, None).await
            }
        };

        if logs.is_empty() {
            return Ok(ToolExecutionResult::success("No logs found".to_string()));
        }

        let data = serde_json::json!({
            "lines": logs.len(),
            "logs": logs,
        });

        Ok(ToolExecutionResult::success(format!("Retrieved {} log lines", logs.len()))
            .with_data(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_log_analyzer_tool_name() {
        let tool = LogAnalyzerTool::new();
        assert_eq!(tool.name(), "log_analyzer");
    }

    #[test]
    fn test_log_analyzer_schema() {
        let tool = LogAnalyzerTool::new();
        let schema = tool.parameters_schema();
        assert!(schema.get("properties").is_some());
    }

    /// The search pattern is passed to `grep` as an argv element, never
    /// interpolated into a shell string.
    #[tokio::test]
    async fn search_treats_the_pattern_as_data_not_shell() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("log.txt");
        tokio::fs::write(&path, "alpha beta\nneedle here\n")
            .await
            .expect("write");
        let path = path.to_string_lossy().to_string();

        let found = LogAnalyzerTool::grep_logs("needle", Some(&path), 10).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.contains("needle"));

        let marker = dir.path().join("injected");
        let payload = format!("'; touch {}; echo '", marker.display());
        let injected = LogAnalyzerTool::grep_logs(&payload, Some(&path), 10).await;
        assert!(injected.is_empty());
        assert!(!marker.exists(), "a shell metacharacter pattern executed a command");
    }
}
