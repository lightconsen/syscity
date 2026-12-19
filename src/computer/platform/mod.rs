//! Platform tool sets for Syscity — agent-facing exposure and policy.
//!
//! Actual platform tool implementations, platform manifests and constraints
//! live in `syscity-computer`. This module keeps syscity's exposure policy
//! (`CapabilityProfile`, conflict strategy, capability registry) and
//! re-exports the crate definitions under their historical paths.
// INVARIANTS-NONE: platform tool exposure metadata and policy; no local persistent state.

use std::collections::HashSet;

#[cfg(target_os = "macos")]
pub use syscity_computer::platform_sets::MacosToolset;
pub use syscity_computer::platform_sets::{
    all_known_toolsets, host_environment_summary, host_environment_summary_for, AndroidToolset,
    IosToolset, LinuxDesktopWaylandToolset, LinuxDesktopX11Toolset, LinuxToolset, OsControlScope,
    PlatformConstraints, PlatformToolSet, ToolGroupSpec, WindowsToolset,
};

pub use syscity_computer::platform_screen as screen;
pub use syscity_computer::platform_screen::{
    changed_threshold, classify as classify_effect, content_event_matters, place_changed, Effect,
    Judgment, ReadbackVerdict, ScreenSemantics, Signal, TreeDelta, EFFECT_CHANGED,
    EFFECT_PLACE_CHANGED, EFFECT_SMALL_CHANGE, EFFECT_UNCHANGED, EFFECT_UNKNOWN, READBACK_MATCH,
    READBACK_MISMATCH, READBACK_UNKNOWN,
};

pub mod registry;
pub use registry::PlatformCapabilityRegistry;

#[cfg(target_os = "macos")]
pub use syscity_computer::platform_tools::macos;
pub use syscity_computer::platform_tools::{android, ios, linux, wayland, windows, x11};

/// Strategy when two sets register tools with the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolConflictStrategy {
    /// Panic on conflict.
    Reject,
    /// Later registration overrides earlier.
    Override,
}

/// Pre-defined platform tool profiles.
#[derive(Debug, Clone)]
pub enum CapabilityProfile {
    /// Only built-in generic tools, no OS-specific sets.
    Minimal,
    /// Read-only observation only.
    Observer,
    /// Server-oriented sets (no GUI required).
    Server,
    /// Desktop-oriented sets (GUI required).
    Desktop,
    /// All available sets.
    Full,
    /// Explicit list of set IDs.
    Custom(Vec<String>),
}

impl CapabilityProfile {
    /// Apply the profile by disabling sets that don't match.
    pub fn apply(&self, registry: &mut PlatformCapabilityRegistry) {
        match self {
            CapabilityProfile::Minimal => {
                let ids: Vec<String> = registry
                    .all_sets()
                    .iter()
                    .map(|s| s.id().to_string())
                    .collect();
                for id in ids {
                    registry.disable(&id);
                }
            }
            CapabilityProfile::Observer => {
                let ids: Vec<String> = registry
                    .all_sets()
                    .iter()
                    .filter(|s| s.scope() != OsControlScope::ReadOnly)
                    .map(|s| s.id().to_string())
                    .collect();
                for id in ids {
                    registry.disable(&id);
                }
            }
            CapabilityProfile::Server => {
                let ids: Vec<String> = registry
                    .all_sets()
                    .iter()
                    .filter(|s| s.constraints().requires_gui)
                    .map(|s| s.id().to_string())
                    .collect();
                for id in ids {
                    registry.disable(&id);
                }
            }
            CapabilityProfile::Desktop => {
                let ids: Vec<String> = registry
                    .all_sets()
                    .iter()
                    .filter(|s| !s.constraints().requires_gui)
                    .map(|s| s.id().to_string())
                    .collect();
                for id in ids {
                    registry.disable(&id);
                }
            }
            CapabilityProfile::Full => {
                // Default — enable everything that passes env checks.
            }
            CapabilityProfile::Custom(ids) => {
                let id_set: HashSet<String> = ids.iter().cloned().collect();
                let to_disable: Vec<String> = registry
                    .all_sets()
                    .iter()
                    .filter(|s| !id_set.contains(s.id()))
                    .map(|s| s.id().to_string())
                    .collect();
                for id in to_disable {
                    registry.disable(&id);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {

    /// Every compiled set, not just the ones this host would register.
    ///
    /// `all_known_toolsets()` filters by `cfg(target_os)`, so on a macOS runner
    /// it would leave the Windows and Linux sets unexamined — exactly the ones
    /// whose declarations a macOS developer cannot otherwise check. The modules
    /// are compiled on every platform, so the sets can be built directly.
    fn every_compiled_toolset() -> Vec<Box<dyn crate::computer::platform::PlatformToolSet>> {
        use crate::computer::platform as p;
        vec![
            Box::new(p::LinuxToolset::new()),
            Box::new(p::LinuxDesktopX11Toolset::new()),
            Box::new(p::LinuxDesktopWaylandToolset::new()),
            Box::new(p::WindowsToolset::new()),
            #[cfg(target_os = "macos")]
            Box::new(p::MacosToolset::new()),
            Box::new(p::AndroidToolset::new()),
            Box::new(p::IosToolset::new()),
        ]
    }

    fn compiled_tool(name: &str) -> Box<dyn crate::tools::Tool> {
        for set in every_compiled_toolset() {
            for tool in set.tools() {
                if tool.name() == name {
                    return crate::computer::platform_tool_bridge::wrap_platform_tool(tool);
                }
            }
        }
        panic!("no compiled platform tool is named {name}");
    }

    /// The declaration only matters if it stops the call.
    ///
    /// Every other test here reads `capabilities()`. This one puts a real
    /// desktop tool through the real registry with nobody available to answer,
    /// and asserts the body never runs. A tool that advertises
    /// `requires_approval` and a registry that ignores it would pass all the
    /// others and still take over the pointer unattended.
    #[tokio::test]
    async fn a_desktop_input_tool_does_not_run_unattended() {
        // A `system` user in a `cron:` conversation is the plan's unattended
        // shape: no window, nobody to ask, a job that must not silently type
        // into whatever holds focus.
        const UNATTENDED: &str = "macos_desktop_control";
        if !cfg!(target_os = "macos") {
            return; // only the host's own tool can be exercised end to end
        }

        let tool = compiled_tool(UNATTENDED);
        assert!(
            tool.capabilities().requires_approval,
            "{UNATTENDED} must advertise approval before this test can mean anything"
        );

        let mut registry = crate::tools::ToolRegistry::new();
        registry.register(tool);
        let ctx = crate::tools::ToolContext::new("system", "cron:capability-gate")
            .with_ask_queue(std::sync::Arc::new(crate::tools::ask_user::AskQueue::new()));

        // `inspect` is a read; it must be refused anyway, because the tool can
        // also click and type and the gate is per tool, not per argument.
        let call = crate::providers::FunctionCall {
            name: UNATTENDED.to_string(),
            arguments: serde_json::json!({ "action": "inspect" }).to_string(),
        };

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            registry.execute_call(&call, &ctx),
        )
        .await
        .expect("an unattended call must be refused promptly, not wait on a timeout");

        match outcome {
            Err(e) => {
                assert!(e.to_string().contains("no human is present"), "the deny must say why: {e}")
            }
            Ok(r) => assert!(
                !r.success,
                "a requires_approval tool must not succeed unattended: {:?}",
                r.output
            ),
        }
    }

    /// The gate: every tool a platform set can hand to the model, classified.
    ///
    /// This is the regression that would have caught the original hole. It walks
    /// the sets compiled for the current host and fails on any tool that can
    /// deliver input, run code, or write the clipboard while advertising
    /// `requires_approval: false`.
    ///
    /// A tool name is classified by what it does, not by how it is spelled. The
    /// lists below are the contract; adding a new input tool without adding it
    /// here is exactly the failure mode this test exists to make loud.
    ///
    /// Android is deliberately absent: it gates inside the tool, per action,
    /// because a per-tool `requires_approval` would either ask before every
    /// scroll or before none. See `computer::platform::android::gate`.
    #[test]
    fn no_platform_tool_delivers_input_without_approval() {
        // Names whose actions move the pointer, inject keys, change focus, run
        // arbitrary code, write the clipboard, or change system state.
        const MUST_ASK: &[&str] = &[
            "applescript",
            "windows_powershell",
            "macos_desktop_control",
            "windows_desktop_control",
            "linux_x11_desktop_control",
            "linux_wayland_desktop_control",
            "windows_clipboard",
            "linux_x11_clipboard",
            "linux_wayland_clipboard",
            "service_manager",
            "package_manager",
            "firewall_manager",
            "user_manager",
            "cron_manager",
            "ios_app_manager",
        ];

        let mut checked = 0;
        for set in every_compiled_toolset() {
            for tool in set.tools() {
                let name = tool.name().to_string();
                let caps = tool.capabilities();
                if !MUST_ASK.contains(&name.as_str()) {
                    continue;
                }
                checked += 1;
                assert!(
                    caps.requires_approval,
                    "{name} (in set {}) delivers input or changes the system but \
                     advertises requires_approval=false — it would run unattended",
                    set.id()
                );
                assert!(!caps.read_only, "{name} changes the world but claims read_only");
            }
        }
        // A set that stopped listing a name would make the loop vacuous and the
        // test green for the wrong reason. Fifteen names are expected above;
        // the floor is loose so a platform-specific set dropping out does not
        // force an unrelated edit, but a wholesale regression is caught.
        assert!(
            checked >= 8,
            "only {checked} input tools were found — the gate is not seeing the sets"
        );

        // And a listed name that no tool answers to is a stale entry: the tool
        // was renamed (or the set stopped exposing it) and the gate has been
        // quietly watching a name that does not exist.
        //
        // Except where the absence is the build rather than a rename: the
        // macOS toolset is the one set compiled only on its own host
        // (`platform::macos` is `cfg(target_os = "macos")` in the lib), so on
        // any other host its names answer to nothing by construction. They are
        // still checked for staleness — on a macOS checkout, where the set
        // exists.
        #[cfg(not(target_os = "macos"))]
        const ABSENT_BY_BUILD: &[&str] = &["applescript", "macos_desktop_control"];
        #[cfg(target_os = "macos")]
        const ABSENT_BY_BUILD: &[&str] = &[];

        let present: std::collections::HashSet<String> = every_compiled_toolset()
            .iter()
            .flat_map(|set| set.tools())
            .map(|t| t.name().to_string())
            .collect();
        let missing: Vec<&str> = MUST_ASK
            .iter()
            .copied()
            .filter(|n| !present.contains(*n))
            .filter(|n| !ABSENT_BY_BUILD.contains(n))
            .collect();
        assert!(
            missing.is_empty(),
            "these names are gated here but no platform tool answers to them: \
             {missing:?} — rename the entry, or the tool escaped the gate"
        );
    }

    /// The reverse direction: a tool that only observes must not demand approval.
    ///
    /// Without this, the fix for the first test would be "mark everything
    /// requires_approval", which passes the gate and makes the product unusable.
    #[test]
    fn observation_tools_stay_unapproved() {
        const READS_ONLY: &[&str] = &[
            "macos_accessibility",
            "windows_accessibility",
            "linux_x11_accessibility",
            "linux_wayland_accessibility",
            "macos_screenshot",
            "windows_screenshot",
            "linux_x11_screenshot",
            "linux_wayland_screenshot",
            "ios_screenshot",
            "ios_list_devices",
            "system_inspect",
            "log_analyzer",
            "network_diag",
        ];

        let mut checked = 0;
        for set in every_compiled_toolset() {
            for tool in set.tools() {
                let name = tool.name().to_string();
                if !READS_ONLY.contains(&name.as_str()) {
                    continue;
                }
                checked += 1;
                let caps = tool.capabilities();
                assert!(
                    !caps.requires_approval,
                    "{name} only observes but asks for approval — that trains \
                     people to approve without reading"
                );
                assert!(caps.read_only, "{name} only observes but is not read_only");
            }
        }
        assert!(checked >= 8, "only {checked} observation tools were found");
    }

    #[cfg(target_os = "macos")]
    mod macos_screenshot_registry_tests {
        use crate::computer::platform::macos::screenshot::ScreenshotTool;
        use crate::tools::{ToolContext, ToolRegistry};
        use std::sync::Arc;

        #[tokio::test]
        async fn test_screenshot_timing_via_registry() {
            let ctx = ToolContext::default();
            let mut registry = ToolRegistry::new();
            registry.register(Box::new(ScreenshotTool::new()));
            let result = registry
                .execute("macos_screenshot", serde_json::json!({}), &ctx)
                .await;
            assert!(result.is_some(), "tool should be found");
            assert!(result.unwrap().is_ok(), "screenshot should succeed");
        }

        #[tokio::test]
        async fn test_screenshot_timing_with_filter() {
            let ctx = ToolContext::default();
            use crate::security::content_filter::ContentFilter;
            let mut registry =
                ToolRegistry::new().with_content_filter(Arc::new(ContentFilter::default()));
            registry.register(Box::new(ScreenshotTool::new()));
            let result = registry
                .execute("macos_screenshot", serde_json::json!({}), &ctx)
                .await;
            assert!(result.is_some(), "tool should be found");
            assert!(result.unwrap().is_ok(), "screenshot should succeed");
        }
    }
}
