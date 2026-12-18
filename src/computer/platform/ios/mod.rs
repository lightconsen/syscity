//! iOS device control via libimobiledevice.
//!
//! Provides basic device listing, screenshot, and app management via
//! `idevice*` command-line tools.  Full UI automation requires
//! WebDriverAgent (WDA) which is more complex; this module provides
//! the foundational tools.

use super::common::has_command;
use crate::computer::platform::screen;
use crate::computer::platform::{OsControlScope, PlatformConstraints, PlatformToolSet};
use crate::tools::Tool;

/// iOS device platform tool set (requires `libimobiledevice` on PATH).
pub struct IosToolset;

impl Default for IosToolset {
    fn default() -> Self {
        Self::new()
    }
}

impl IosToolset {
    pub fn new() -> Self {
        Self
    }
}

impl PlatformToolSet for IosToolset {
    fn id(&self) -> &str {
        "ios"
    }

    fn name(&self) -> &str {
        "iOS Device Bridge"
    }

    fn description(&self) -> &str {
        "Control iOS devices via libimobiledevice: list, screenshot, install, launch apps"
    }

    fn constraints(&self) -> &PlatformConstraints {
        static CONSTRAINTS: std::sync::OnceLock<PlatformConstraints> = std::sync::OnceLock::new();
        CONSTRAINTS.get_or_init(|| PlatformConstraints {
            target_os: Vec::<String>::new(), // any OS
            requires_gui: false,
            requires_services: Vec::<String>::new(),
        })
    }

    fn scope(&self) -> OsControlScope {
        OsControlScope::UserSpace
    }

    fn tools(&self) -> Vec<Box<dyn Tool>> {
        vec![
            Box::new(IdeviceIdTool::new()),
            Box::new(IdeviceScreenshotTool::new()),
            Box::new(IdeviceInstallerTool::new()),
        ]
    }

    fn is_available(&self) -> bool {
        has_command("idevice_id")
    }

    /// None of the three shared judgments yet — and saying so is the point.
    ///
    /// This set can list devices, screenshot, and install or launch an app, but
    /// it has no UI automation: no tree to re-read after an action (so no
    /// effect verdict), no field to read back, and no event stream. A caller
    /// that asks for one of those gets "this device set cannot answer" rather
    /// than a bare `unknown` that looks like a read failure. When WebDriverAgent
    /// lands here, this becomes
    /// [`ScreenSemantics::ALL`](crate::computer::platform::ScreenSemantics::ALL)
    /// and the tools inherit the same words Android uses.
    fn screen_semantics(&self) -> screen::ScreenSemantics {
        screen::ScreenSemantics::NONE
    }
}

// ── idevice_id — list connected devices ────────────────────────────────────

pub use syscity_computer::platform_tools::ios::{
    IdeviceIdTool, IdeviceInstallerTool, IdeviceScreenshotTool,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ios_toolset_id() {
        let set = IosToolset::new();
        assert_eq!(set.id(), "ios");
    }
}
