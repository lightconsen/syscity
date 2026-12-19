//! Platform tool sets for Syscity — agent-facing exposure and policy.
//!
//! Actual platform tool implementations, constraints and toolset manifests
//! live in `syscity-computer::platform_sets` / `platform_tools`. This module
//! keeps syscity's exposure policy (`CapabilityProfile`, conflict strategy,
//! capability registry) and re-exports the neutral definitions.
// INVARIANTS-NONE: platform tool exposure metadata and policy; no local persistent state.

use std::collections::HashSet;

pub use syscity_computer::platform_sets::{
    all_known_toolsets, host_environment_summary, host_environment_summary_for, OsControlScope,
    PlatformConstraints, PlatformToolSet, ToolGroupSpec,
};

pub mod capabilities;
pub mod common;
pub mod registry;
pub mod screen;
pub use registry::PlatformCapabilityRegistry;
pub use screen::{
    changed_threshold, classify as classify_effect, content_event_matters, place_changed, Effect,
    Judgment, ReadbackVerdict, ScreenSemantics, Signal, TreeDelta, EFFECT_CHANGED,
    EFFECT_PLACE_CHANGED, EFFECT_SMALL_CHANGE, EFFECT_UNCHANGED, EFFECT_UNKNOWN, READBACK_MATCH,
    READBACK_MISMATCH, READBACK_UNKNOWN,
};

pub mod android;
pub mod ios;
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod wayland;
pub mod windows;
pub mod x11;

pub use android::AndroidToolset;
pub use ios::IosToolset;
pub use linux::LinuxToolset;
#[cfg(target_os = "macos")]
pub use macos::MacosToolset;
pub use syscity_computer::atspi;
pub use wayland::LinuxDesktopWaylandToolset;
pub use windows::WindowsToolset;
pub use x11::LinuxDesktopX11Toolset;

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
