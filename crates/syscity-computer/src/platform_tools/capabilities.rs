//! Capability constructors for platform tools.

use super::sdk::{RiskLevel, ToolCapabilities};

/// Reads the screen or the accessibility tree, and changes nothing.
///
/// Safe to repeat, safe to run unattended: a second screenshot of the same
/// screen costs time and shows the same thing.
pub fn observe(categories: &[&str]) -> ToolCapabilities {
    ToolCapabilities {
        read_only: true,
        risk_level: RiskLevel::Low,
        categories: categories.iter().map(|c| c.to_string()).collect(),
        ..Default::default()
    }
}

/// Delivers input to the live desktop: pointer moves, keystrokes, focus changes.
///
/// `requires_approval` is true because these act on whatever is on screen *now*;
/// a repeat is a second click, not a retry. `deduplicate_identical_calls` is off
/// for the same reason — the generic "same tool, same arguments" guard would end
/// a turn on the second click of a carousel arrow and report the task unsolved.
pub fn desktop_input(categories: &[&str]) -> ToolCapabilities {
    ToolCapabilities {
        requires_approval: true,
        risk_level: RiskLevel::Medium,
        categories: categories.iter().map(|c| c.to_string()).collect(),
        idempotent: false,
        deduplicate_identical_calls: false,
        ..Default::default()
    }
}

/// Runs arbitrary code or commands on the host (AppleScript, PowerShell, a shell).
///
/// `High`, not `Medium`: there is no bound on what the payload can do, and it is
/// not limited to the screen.
pub fn arbitrary_code(categories: &[&str]) -> ToolCapabilities {
    ToolCapabilities {
        requires_approval: true,
        risk_level: RiskLevel::High,
        categories: categories.iter().map(|c| c.to_string()).collect(),
        idempotent: false,
        deduplicate_identical_calls: false,
        ..Default::default()
    }
}

/// Writes to the clipboard.
///
/// The clipboard is shared with the person at the machine: overwriting it
/// destroys what they copied, and whatever is put there may be pasted into
/// something that trusts its source. Medium + approval.
pub fn clipboard_write(categories: &[&str]) -> ToolCapabilities {
    ToolCapabilities {
        requires_approval: true,
        risk_level: RiskLevel::Medium,
        categories: categories.iter().map(|c| c.to_string()).collect(),
        ..Default::default()
    }
}

/// Changes system state without touching the pointer (services, packages, users).
///
/// `High`: a wrong argument here is not undoable with Ctrl-Z and can take the
/// machine down.
pub fn system_change(categories: &[&str]) -> ToolCapabilities {
    ToolCapabilities {
        requires_approval: true,
        risk_level: RiskLevel::High,
        categories: categories.iter().map(|c| c.to_string()).collect(),
        idempotent: false,
        ..Default::default()
    }
}

/// A visible side effect that cannot touch the pointer or run code: a toast.
///
/// Not `read_only` (it changes what the person sees), but not worth an approval
/// prompt either — a notification is the mildest thing a desktop tool can do,
/// and gating it would train people to approve without reading.
pub fn notice(categories: &[&str]) -> ToolCapabilities {
    ToolCapabilities {
        risk_level: RiskLevel::Low,
        categories: categories.iter().map(|c| c.to_string()).collect(),
        ..Default::default()
    }
}
