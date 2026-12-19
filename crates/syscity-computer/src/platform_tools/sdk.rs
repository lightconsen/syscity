//! Tool capability metadata mirrored for driver-crate platform tools.

use serde::{Deserialize, Serialize};

/// Risk level for tool calls requiring approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    /// Low risk - informational, read-only.
    Low = 0,
    /// Medium risk - modifies state but recoverable.
    Medium = 1,
    /// High risk - destructive or security-sensitive.
    High = 2,
    /// Critical risk - irreversible or system-level.
    Critical = 3,
}

impl RiskLevel {
    /// Human-readable description.
    pub fn description(&self) -> &'static str {
        match self {
            RiskLevel::Low => "Low risk",
            RiskLevel::Medium => "Medium risk",
            RiskLevel::High => "High risk",
            RiskLevel::Critical => "Critical risk",
        }
    }
}

/// Capabilities advertised by a tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolCapabilities {
    /// Whether this tool requires human approval.
    pub requires_approval: bool,
    /// Whether this tool can run in a sandbox.
    pub sandboxed: bool,
    /// Whether this tool supports streaming output.
    pub streaming: bool,
    /// Risk level classification.
    pub risk_level: RiskLevel,
    /// Categories (e.g. ["file", "system", "network"]).
    pub categories: Vec<String>,
    /// Whether running this call twice has the same effect as running it once.
    pub idempotent: bool,
    /// How this tool's effect can be undone, if it can.
    pub compensation: Option<&'static str>,
    /// True when this call only observes state and never mutates anything.
    pub read_only: bool,
    /// Whether an identical `(tool, arguments)` pair later in the same turn is a no-op.
    pub deduplicate_identical_calls: bool,
    /// Whether this tool may run at the same time as another call in the same batch.
    pub may_run_concurrently: bool,
}

impl Default for ToolCapabilities {
    fn default() -> Self {
        Self {
            requires_approval: false,
            sandboxed: false,
            streaming: false,
            risk_level: RiskLevel::Low,
            categories: vec![],
            idempotent: false,
            compensation: None,
            read_only: false,
            deduplicate_identical_calls: true,
            may_run_concurrently: false,
        }
    }
}
