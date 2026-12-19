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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observe_is_read_only_and_never_asks() {
        let caps = observe(&["accessibility"]);
        assert!(caps.read_only);
        assert!(!caps.requires_approval);
        assert_eq!(caps.risk_level, RiskLevel::Low);
    }
    #[test]
    fn every_writing_constructor_requires_approval() {
        // The hole this module closes: a tool that acts on the world must not
        // inherit `requires_approval: false`.
        for caps in [
            desktop_input(&["computer"]),
            arbitrary_code(&["shell"]),
            clipboard_write(&["clipboard"]),
            system_change(&["system"]),
        ] {
            assert!(caps.requires_approval, "{caps:?} must require approval");
            assert!(!caps.read_only);
            assert!(!caps.idempotent);
        }
    }
    #[test]
    fn desktop_input_does_not_deduplicate() {
        // Clicking the same coordinates twice advances a carousel twice. The
        // dedup guard would swallow the second click and report the task done.
        let caps = desktop_input(&["computer", "desktop"]);
        assert!(!caps.deduplicate_identical_calls);
        assert_eq!(caps.risk_level, RiskLevel::Medium);
    }
    #[test]
    fn arbitrary_code_outranks_plain_input() {
        assert_eq!(arbitrary_code(&["shell"]).risk_level, RiskLevel::High);
        assert_eq!(desktop_input(&["computer"]).risk_level, RiskLevel::Medium);
    }
    #[test]
    fn a_notice_is_mild_but_not_read_only() {
        // It changes what the person sees, so `read_only` would be a lie — and
        // an approval prompt for a toast would train people to click through.
        let caps = notice(&["notification"]);
        assert!(!caps.read_only);
        assert!(!caps.requires_approval);
        assert_eq!(caps.risk_level, RiskLevel::Low);
    }
}
