//! Platform tool set manifests: which tools each OS/device set exposes,
//! their availability constraints, groups and shared screen semantics.
//!
//! These definitions are platform-driver metadata; syscity's agent layer
//! decides which sets it advertises and how it gates them.

use crate::platform_screen as screen;
use serde::{Deserialize, Serialize};

/// OS control permission scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsControlScope {
    /// Read-only observation (processes, logs, configs).
    ReadOnly = 0,
    /// User-space operations (user processes, user configs).
    UserSpace = 1,
    /// System-level operations (services, packages, system configs).
    System = 2,
    /// Full control (kernel params, firewall, user management).
    Root = 3,
}

/// Platform constraints that determine whether a `PlatformToolSet` is
/// available.
#[derive(Debug, Clone, Default)]
pub struct PlatformConstraints {
    /// Target operating systems (e.g. `["linux"]`, `["macos"]`).
    pub target_os: Vec<String>,
    /// Whether a GUI/display server is required.
    pub requires_gui: bool,
    /// Optional services that must be available (e.g. `["systemd"]`).
    pub requires_services: Vec<String>,
}

impl PlatformConstraints {
    /// Check whether the current environment satisfies all constraints.
    pub fn check(&self) -> bool {
        let current_os = std::env::consts::OS;
        if !self.target_os.is_empty() && !self.target_os.iter().any(|os| os == current_os) {
            return false;
        }

        if self.requires_gui && !crate::platform_common::has_display_server() {
            return false;
        }

        for svc in &self.requires_services {
            if !is_service_available(svc) {
                return false;
            }
        }

        true
    }
}

/// An optional group of tools a set offers only when asked.
///
/// A set with twenty tools and a model that has not yet decided to use the
/// phone is twenty schemas of prompt for no decision. The groups split them:
/// everything in `core_tools` is offered always, and a tool named here is
/// offered only after someone opens its group (see
/// [`crate::tools::list_capabilities`]). What belongs together is a fact about
/// the toolset — "locating a control", "reading a list as data" — so it is
/// declared here rather than on each tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToolGroupSpec {
    /// Stable key the caller names when it opens the group, e.g.
    /// `"android.locate"`.
    pub id: &'static str,
    /// One line for the catalog: what opening the group gives you.
    pub about: &'static str,
    /// The tool names in this group.
    pub tools: &'static [&'static str],
}

fn is_service_available(name: &str) -> bool {
    match name {
        "systemd" => std::path::Path::new("/run/systemd/system").exists(),
        _ => false,
    }
}

/// A set of tools scoped to a specific platform / environment.
pub trait PlatformToolSet: Send + Sync {
    /// Unique identifier, e.g. `"linux-server"`.
    fn id(&self) -> &str;

    /// Human-readable name.
    fn name(&self) -> &str;

    /// Description shown to users / in logs.
    fn description(&self) -> &str;

    /// Platform constraints for runtime availability checks.
    fn constraints(&self) -> &PlatformConstraints;

    /// Maximum permission scope this set requires.
    fn scope(&self) -> OsControlScope {
        OsControlScope::ReadOnly
    }

    /// Tools provided by this set.
    fn tools(&self) -> Vec<Box<dyn crate::platform_tools::Tool>>;

    /// Tools offered without opening anything.
    ///
    /// Only meaningful together with [`tool_groups`](Self::tool_groups): this
    /// list names the tools that must stay visible when the rest are held
    /// back. A set that declares no groups has no tiering at all, whatever it
    /// returns here.
    fn core_tools(&self) -> &'static [&'static str] {
        &[]
    }

    /// The optional groups this set offers, each opened by name.
    fn tool_groups(&self) -> &'static [ToolGroupSpec] {
        &[]
    }

    /// Which of the shared action judgments this set actually makes.
    ///
    /// The vocabularies — the five effect words, the three read-back verdicts,
    /// the event rule — are defined once in [`screen`] so that a second set
    /// inherits them instead of re-deriving them. This is where a set states
    /// which of them it can honestly answer: a caller told `unknown` deserves
    /// to know whether that is "the screen could not be read" or "this device
    /// never reads a field back".
    ///
    /// The default is [`ScreenSemantics::NONE`], because a set that has not
    /// said it makes these judgments should not be assumed to.
    fn screen_semantics(&self) -> screen::ScreenSemantics {
        screen::ScreenSemantics::NONE
    }

    /// Whether this set is available on the current platform.
    fn is_available(&self) -> bool {
        self.constraints().check()
    }
}

#[cfg(target_os = "macos")]
mod macos_set {
    use super::*;
    use crate::platform_macos::permissions;
    use crate::platform_tools::macos::{
        accessibility::AccessibilityTool, applescript::AppleScriptTool,
        desktop_control::DesktopControlTool, notification::NotificationTool,
        screenshot::ScreenshotTool,
    };

    /// macOS platform tool set — provides GUI automation, accessibility
    /// querying, screenshots, and AppleScript execution for macOS environments.
    pub struct MacosToolset;

    impl MacosToolset {
        pub fn new() -> Self {
            Self
        }
    }

    impl Default for MacosToolset {
        fn default() -> Self {
            Self::new()
        }
    }

    impl PlatformToolSet for MacosToolset {
        fn id(&self) -> &str {
            "macos"
        }

        fn name(&self) -> &str {
            "macOS Control"
        }

        fn description(&self) -> &str {
            "macOS desktop automation: accessibility UI tree queries, screenshots, AppleScript \
         execution, and hybrid desktop control (inspect, click, type, keyboard shortcuts)."
        }

        fn constraints(&self) -> &PlatformConstraints {
            static CONSTRAINTS: std::sync::OnceLock<PlatformConstraints> =
                std::sync::OnceLock::new();
            CONSTRAINTS.get_or_init(|| PlatformConstraints {
                target_os: vec!["macos".to_string()],
                requires_gui: true,
                requires_services: Vec::new(),
            })
        }

        fn scope(&self) -> OsControlScope {
            OsControlScope::UserSpace
        }

        fn tools(&self) -> Vec<Box<dyn crate::platform_tools::Tool>> {
            vec![
                Box::new(AccessibilityTool::new()),
                Box::new(ScreenshotTool::new()),
                Box::new(AppleScriptTool::new()),
                Box::new(DesktopControlTool::new()),
                Box::new(NotificationTool::new()),
            ]
        }

        fn is_available(&self) -> bool {
            let base_ok = self.constraints().check();
            if !base_ok {
                return false;
            }

            // The accessibility grant does not decide availability — screenshot and
            // AppleScript work without it, and this method answers `true` either
            // way. All the probe buys is a warning and the one-time TCC dialog, and
            // it shells out to `osascript`, which takes seconds while TCC is
            // answering. This is on the system-prompt build path, so probing
            // synchronously blocked a runtime worker for that long *per fresh
            // conversation*. Run it once, off the caller's thread, and answer now.
            //
            // Not under `cfg(test)`: a test run must not shell out to the system
            // that way (it can raise a permission dialog on a developer's machine).
            #[cfg(not(test))]
            {
                static PROBE: std::sync::Once = std::sync::Once::new();
                PROBE.call_once(|| {
                    std::thread::spawn(|| {
                        if !permissions::has_accessibility_permission() {
                            tracing::warn!(
                            "macOS Accessibility permission not granted. Desktop control tools \
                             (accessibility, click, type) will not work."
                        );
                            tracing::warn!("{}", permissions::accessibility_permission_guide());
                            // The dialog stays visible after `osascript` returns.
                            permissions::trigger_accessibility_prompt();
                        }
                    });
                });
            }

            true
        }
    }
}
mod windows_set {
    use super::*;
    use crate::platform_tools::windows::{
        accessibility::WindowsAccessibilityTool, clipboard::ClipboardTool,
        desktop_control::DesktopControlTool, notification::NotificationTool,
        powershell::PowerShellTool, screenshot::ScreenshotTool,
    };

    /// Windows platform tool set — provides desktop automation, screenshots,
    /// clipboard access, and PowerShell execution for Windows environments.
    pub struct WindowsToolset;

    impl WindowsToolset {
        pub fn new() -> Self {
            Self
        }
    }

    impl Default for WindowsToolset {
        fn default() -> Self {
            Self::new()
        }
    }

    impl PlatformToolSet for WindowsToolset {
        fn id(&self) -> &str {
            "windows"
        }

        fn name(&self) -> &str {
            "Windows Control"
        }

        fn description(&self) -> &str {
            "Windows desktop automation: screenshots (PowerShell/.NET), desktop control (click, type, \
         key, window management), clipboard access, and PowerShell script execution."
        }

        fn constraints(&self) -> &PlatformConstraints {
            static CONSTRAINTS: std::sync::OnceLock<PlatformConstraints> =
                std::sync::OnceLock::new();
            CONSTRAINTS.get_or_init(|| PlatformConstraints {
                target_os: vec!["windows".to_string()],
                requires_gui: true,
                requires_services: Vec::new(),
            })
        }

        fn scope(&self) -> OsControlScope {
            OsControlScope::UserSpace
        }

        fn tools(&self) -> Vec<Box<dyn crate::platform_tools::Tool>> {
            vec![
                Box::new(ScreenshotTool::new()),
                Box::new(DesktopControlTool::new()),
                Box::new(ClipboardTool::new()),
                Box::new(PowerShellTool::new()),
                Box::new(WindowsAccessibilityTool::new()),
                Box::new(NotificationTool::new()),
            ]
        }

        fn is_available(&self) -> bool {
            cfg!(target_os = "windows")
        }
    }
}
mod linux_set {
    use super::*;
    use crate::platform_tools::linux::{
        cron_manager::CronManagerTool, firewall_manager::FirewallManagerTool,
        log_analyzer::LogAnalyzerTool, network_diag::NetworkDiagTool,
        notification::NotificationTool, package_manager::PackageManagerTool,
        service_manager::ServiceManagerTool, system_inspect::SystemInspectTool,
        user_manager::UserManagerTool,
    };

    /// Linux platform tool set — provides system inspection and service
    /// management tools for Linux environments (server and desktop).
    pub struct LinuxToolset;

    impl LinuxToolset {
        pub fn new() -> Self {
            Self
        }
    }

    impl Default for LinuxToolset {
        fn default() -> Self {
            Self::new()
        }
    }

    impl PlatformToolSet for LinuxToolset {
        fn id(&self) -> &str {
            "linux"
        }

        fn name(&self) -> &str {
            "Linux Control"
        }

        fn description(&self) -> &str {
            "Linux system management: system inspection, systemd services, logs, network, packages, \
         and users."
        }

        fn constraints(&self) -> &PlatformConstraints {
            static CONSTRAINTS: std::sync::OnceLock<PlatformConstraints> =
                std::sync::OnceLock::new();
            CONSTRAINTS.get_or_init(|| PlatformConstraints {
                target_os: vec!["linux".to_string()],
                requires_gui: false,
                requires_services: vec!["systemd".to_string()],
            })
        }

        fn scope(&self) -> OsControlScope {
            OsControlScope::System
        }

        fn tools(&self) -> Vec<Box<dyn crate::platform_tools::Tool>> {
            vec![
                Box::new(SystemInspectTool::new()),
                Box::new(ServiceManagerTool::new()),
                Box::new(LogAnalyzerTool::new()),
                Box::new(NetworkDiagTool::new()),
                Box::new(PackageManagerTool::new()),
                Box::new(FirewallManagerTool::new()),
                Box::new(UserManagerTool::new()),
                Box::new(CronManagerTool::new()),
                Box::new(NotificationTool::new()),
            ]
        }
    }
}
mod x11_set {
    use super::*;
    use crate::platform_common::has_x11;
    use crate::platform_tools::x11::{
        accessibility::X11AccessibilityTool, clipboard::ClipboardTool,
        desktop_control::DesktopControlTool, screenshot::ScreenshotTool,
    };

    /// Linux X11 desktop platform tool set — provides GUI automation through
    /// X11-specific tools such as `xdotool`, `xclip`, `maim`, and `import`.
    pub struct LinuxDesktopX11Toolset;

    impl LinuxDesktopX11Toolset {
        pub fn new() -> Self {
            Self
        }
    }

    impl Default for LinuxDesktopX11Toolset {
        fn default() -> Self {
            Self::new()
        }
    }

    impl PlatformToolSet for LinuxDesktopX11Toolset {
        fn id(&self) -> &str {
            "x11"
        }

        fn name(&self) -> &str {
            "Linux X11 Desktop Control"
        }

        fn description(&self) -> &str {
            "Linux X11 desktop automation: screenshots (maim/import/gnome-screenshot), desktop control \
         (xdotool click/type/key/window management), and clipboard (xclip)."
        }

        fn constraints(&self) -> &PlatformConstraints {
            static CONSTRAINTS: std::sync::OnceLock<PlatformConstraints> =
                std::sync::OnceLock::new();
            CONSTRAINTS.get_or_init(|| PlatformConstraints {
                target_os: vec!["linux".to_string()],
                requires_gui: true,
                requires_services: Vec::new(),
            })
        }

        fn scope(&self) -> OsControlScope {
            OsControlScope::UserSpace
        }

        fn tools(&self) -> Vec<Box<dyn crate::platform_tools::Tool>> {
            vec![
                Box::new(ScreenshotTool::new()),
                Box::new(DesktopControlTool::new()),
                Box::new(ClipboardTool::new()),
                Box::new(X11AccessibilityTool::new()),
            ]
        }

        fn is_available(&self) -> bool {
            has_x11()
        }
    }
}
mod wayland_set {
    use super::*;
    use crate::platform_common::has_wayland;
    use crate::platform_tools::wayland::{
        accessibility::WaylandAccessibilityTool, clipboard::ClipboardTool,
        desktop_control::DesktopControlTool, screenshot::ScreenshotTool,
    };

    /// Linux Wayland desktop platform tool set — provides GUI automation through
    /// Wayland-specific mechanisms such as `grim`, `ydotool`, and `wtype`.
    pub struct LinuxDesktopWaylandToolset;

    impl LinuxDesktopWaylandToolset {
        pub fn new() -> Self {
            Self
        }
    }

    impl Default for LinuxDesktopWaylandToolset {
        fn default() -> Self {
            Self::new()
        }
    }

    impl PlatformToolSet for LinuxDesktopWaylandToolset {
        fn id(&self) -> &str {
            "wayland"
        }

        fn name(&self) -> &str {
            "Linux Wayland Desktop Control"
        }

        fn description(&self) -> &str {
            "Linux Wayland desktop automation: screenshots (grim/spectacle/gnome-screenshot) and input \
         simulation (ydotool/wtype for click, type, key), and clipboard (wl-copy/wl-paste). Note: \
         Wayland restricts window introspection compared to X11."
        }

        fn constraints(&self) -> &PlatformConstraints {
            static CONSTRAINTS: std::sync::OnceLock<PlatformConstraints> =
                std::sync::OnceLock::new();
            CONSTRAINTS.get_or_init(|| PlatformConstraints {
                target_os: vec!["linux".to_string()],
                requires_gui: true,
                requires_services: Vec::new(),
            })
        }

        fn scope(&self) -> OsControlScope {
            OsControlScope::UserSpace
        }

        fn tools(&self) -> Vec<Box<dyn crate::platform_tools::Tool>> {
            vec![
                Box::new(ScreenshotTool::new()),
                Box::new(DesktopControlTool::new()),
                Box::new(ClipboardTool::new()),
                Box::new(WaylandAccessibilityTool::new()),
            ]
        }

        fn is_available(&self) -> bool {
            has_wayland()
        }
    }
}
mod android_set {
    use super::*;
    use crate::platform_tools::android::*;

    // ── Android Capability Set ─────────────────────────────────────────────────

    /// Android device platform tool set (requires `adb` on PATH).
    pub struct AndroidToolset;

    impl Default for AndroidToolset {
        fn default() -> Self {
            Self::new()
        }
    }

    impl AndroidToolset {
        pub fn new() -> Self {
            Self
        }
    }

    impl PlatformToolSet for AndroidToolset {
        fn id(&self) -> &str {
            "android"
        }

        fn name(&self) -> &str {
            "Android Device Bridge"
        }

        fn description(&self) -> &str {
            "Control Android devices via ADB: screenshot, tap, type, install, launch apps"
        }

        fn constraints(&self) -> &PlatformConstraints {
            // Availability is determined by `has_adb()` at runtime.
            static CONSTRAINTS: std::sync::OnceLock<PlatformConstraints> =
                std::sync::OnceLock::new();
            CONSTRAINTS.get_or_init(|| PlatformConstraints {
                target_os: Vec::<String>::new(), // any OS
                requires_gui: false,
                requires_services: Vec::<String>::new(),
            })
        }

        fn scope(&self) -> OsControlScope {
            OsControlScope::UserSpace
        }

        fn tools(&self) -> Vec<Box<dyn crate::platform_tools::Tool>> {
            vec![
                Box::new(AdbObserveTool::new()),
                Box::new(AdbScreenshotTool::new()),
                Box::new(AdbInputTool::new()),
                Box::new(AdbAppManagerTool::new()),
                Box::new(AdbUiTreeTool::new()),
                Box::new(AdbVerifyTool::new()),
                // Higher-level tools: one call where the model would otherwise
                // spend several turns reading, scrolling and tapping.
                Box::new(self::tools::AdbCollectTool::new()),
                Box::new(self::tools::AdbFindTool::new()),
                // The two cheap reads: find one control without reading the whole
                // tree, and wait for the screen instead of observing it again.
                Box::new(self::tools::AdbQueryTool::new()),
                Box::new(self::tools::AdbWaitTool::new()),
                // One call for several known steps. Each step still goes through
                // `android_input`/`android_app_manager`, so nothing a single call
                // checks is skipped — what it saves is the model's turns.
                Box::new(self::tools::AdbRunTool::new()),
                // The same screen, read as data rather than as tap targets.
                Box::new(self::tools::AdbExtractTool::new()),
                // What the phone says has happened, without reading the screen:
                // windows, content changes and notifications, as facts.
                Box::new(self::tools::AdbEventTool::new()),
                // One call to turn a wheel (a time, a date, a region): the control
                // a model otherwise drives one tap at a time.
                Box::new(self::tools::AdbSetWheelTool::new()),
                Box::new(self::tools::AdbDialogTool::new()),
                Box::new(self::tools::AdbSystemActionTool::new()),
                Box::new(self::tools::AdbOcrTool::new()),
                // Why this screen looks the way it does: a blank, a spinner, a
                // protected window, or a person the agent must hand it to.
                Box::new(self::tools::AdbDiagnoseTool::new()),
                // The phone's own browser: a page that draws itself in JavaScript
                // has no nodes for the accessibility tree, so it is read and
                // pressed through the DOM instead.
                Box::new(self::web::AdbWebTool::new()),
                // Finding a control the tree cannot name: the tree first, then OCR
                // of the screenshot, then the configured vision provider for an
                // icon with no text — and a second screenshot to prove the box
                // still points where the match was read.
                Box::new(self::visual::AdbFindVisuallyTool::new()),
                // The second screen: the user keeps the phone while a task runs,
                // and a step they have to do themselves goes back to them.
                Box::new(self::tools::AdbDisplayTool::new()),
                Box::new(self::tools::AdbHandToUserTool::new()),
                // Loopback self-pairing (§4.5): pair the phone with its own
                // wireless-debugging adbd and report pairing state.
                Box::new(AdbPairTool::new()),
                Box::new(AdbStatusTool::new()),
            ]
        }

        fn is_available(&self) -> bool {
            has_adb()
        }

        /// The six tools a turn needs before it has decided anything.
        ///
        /// Reading the screen, pressing at a point, typing, opening an app, asking
        /// the screen what changed, and handing the phone back to its person. Every
        /// other tool in the set is a specialisation of one of these — a different
        /// way to read, a longer way to press — and is opened when the turn says
        /// what it is trying to do.
        fn core_tools(&self) -> &'static [&'static str] {
            &[
                "android_observe",
                "android_input",
                "android_app_manager",
                "android_verify",
                "android_wait",
                "android_hand_to_user",
            ]
        }

        fn tool_groups(&self) -> &'static [super::ToolGroupSpec] {
            TIER_GROUPS
        }

        /// Android makes all three of the shared judgments.
        ///
        /// Every action is followed by a settle that classifies the effect, a write
        /// is read back from the field, and the accessibility service reports
        /// events a wait can be ended by. The words and the rules are the common
        /// ones in [`crate::computer::platform::screen`]; what this declaration
        /// adds is the statement that they are answers here, not fallbacks.
        fn screen_semantics(&self) -> crate::platform_screen::ScreenSemantics {
            crate::platform_screen::ScreenSemantics::ALL
        }
    }

    /// The optional groups, by what a turn is trying to do.
    ///
    /// Grouped by task rather than by module: a model that has decided to find a
    /// control needs `android_find`, `android_query` and `android_ui_tree`
    /// regardless of which file they live in.
    static TIER_GROUPS: &[super::ToolGroupSpec] = &[
        super::ToolGroupSpec {
            id: "android.read",
            about: "Read the screen in a form other than the default: the raw tree, \
                an extract of a list, screenshots, or a diff.",
            tools: &[
                "android_ui_tree",
                "android_screenshot",
                "android_extract",
                "android_collect",
            ],
        },
        super::ToolGroupSpec {
            id: "android.locate",
            about: "Find one control by name, by OCR, or by the model — for a screen whose \
                tree does not name what the task calls it.",
            tools: &[
                "android_find",
                "android_query",
                "android_ocr",
                "android_find_visually",
            ],
        },
        super::ToolGroupSpec {
            id: "android.sequence",
            about: "Run a known sequence of steps in one call, for a task long enough that \
                reading between every step would cost more than doing it.",
            tools: &["android_run"],
        },
        super::ToolGroupSpec {
            id: "android.system",
            about: "The phone's own controls: dialogs, system actions, a wheel, and the \
                accessibility events that say when something changed.",
            tools: &[
                "android_dialog",
                "android_system_action",
                "android_set_wheel",
                "android_event",
            ],
        },
        super::ToolGroupSpec {
            id: "android.web",
            about: "The phone's browser, driven through the page instead of the tree.",
            tools: &["android_web"],
        },
        super::ToolGroupSpec {
            id: "android.diagnose",
            about: "Why a screen looks the way it does — a blank, a spinner, a protected \
                window — and the second display for a task the person keeps.",
            tools: &["android_diagnose", "android_display"],
        },
        super::ToolGroupSpec {
            id: "android.connect",
            about: "Pairing the phone with its own loopback adbd, and reporting the state \
                of that connection.",
            tools: &["device_adb_pair", "device_adb_status"],
        },
    ];
}
mod ios_set {
    use super::*;
    use crate::platform_common::has_command;
    use crate::platform_screen as screen;
    use crate::platform_tools::ios::{IdeviceIdTool, IdeviceInstallerTool, IdeviceScreenshotTool};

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
            static CONSTRAINTS: std::sync::OnceLock<PlatformConstraints> =
                std::sync::OnceLock::new();
            CONSTRAINTS.get_or_init(|| PlatformConstraints {
                target_os: Vec::<String>::new(), // any OS
                requires_gui: false,
                requires_services: Vec::<String>::new(),
            })
        }

        fn scope(&self) -> OsControlScope {
            OsControlScope::UserSpace
        }

        fn tools(&self) -> Vec<Box<dyn crate::platform_tools::Tool>> {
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
            crate::platform_screen::ScreenSemantics::NONE
        }
    }
}

pub use android_set::AndroidToolset;
pub use ios_set::IosToolset;
pub use linux_set::LinuxToolset;
#[cfg(target_os = "macos")]
pub use macos_set::MacosToolset;
pub use wayland_set::LinuxDesktopWaylandToolset;
pub use windows_set::WindowsToolset;
pub use x11_set::LinuxDesktopX11Toolset;
/// Return all platform tool sets compiled into this binary.
///
/// This is the single source of truth for what *could* be available;
/// runtime detection (`PlatformConstraints::check`) decides what *is*
/// available on the current host.
pub fn all_known_toolsets() -> Vec<Box<dyn PlatformToolSet>> {
    let mut sets: Vec<Box<dyn PlatformToolSet>> = Vec::new();

    #[cfg(target_os = "linux")]
    {
        sets.push(Box::new(LinuxToolset::new()));
        sets.push(Box::new(LinuxDesktopX11Toolset::new()));
        sets.push(Box::new(LinuxDesktopWaylandToolset::new()));
    }

    #[cfg(target_os = "macos")]
    {
        sets.push(Box::new(MacosToolset::new()));
    }

    #[cfg(target_os = "windows")]
    {
        sets.push(Box::new(WindowsToolset::new()));
    }

    // Mobile bridges are platform-agnostic (depend on external CLI tools)
    sets.push(Box::new(AndroidToolset::new()));
    sets.push(Box::new(IosToolset::new()));

    sets
}

/// Build a human-readable summary of the current host environment
/// and which capability sets are available.
pub fn host_environment_summary() -> String {
    host_environment_summary_for(None)
}

/// The same summary, told which machine the desktop tools actually act on.
///
/// When `desktop_os` names a machine other than this one, the line says so and
/// the host's own capability sets are left out: they are not what the agent can
/// use. Without that, a gateway on macOS reaching a Linux container over SSH
/// tells the model "Host: macos", and the model asks for `Terminal` — an
/// application the Linux box does not have. The summary is the model's only
/// statement about which programs exist, so it must describe the computer the
/// tools reach, not the one the gateway runs on.
pub fn host_environment_summary_for(desktop_os: Option<&str>) -> String {
    use std::fmt::Write;

    let mut buf = String::new();
    let local_os = std::env::consts::OS;
    let _ = writeln!(&mut buf, "Host: {local_os} ({})", std::env::consts::ARCH);

    let remote = desktop_os.filter(|os| *os != local_os);
    let Some(remote_os) = remote else {
        // Desktop and host are the same machine: list what is available as
        // before.
        let sets = all_known_toolsets();
        if sets.is_empty() {
            let _ = writeln!(&mut buf, "No OS-specific platform tool sets compiled.");
            return buf;
        }

        let mut available = Vec::new();

        for set in sets {
            if set.is_available() {
                available.push(capability_row(set.id(), set.name(), set.tool_groups()));
            }
        }

        if !available.is_empty() {
            let _ = writeln!(&mut buf, "Available capabilities:");
            for row in &available {
                let _ = write!(&mut buf, "{row}");
            }
        }

        return buf;
    };

    // A remote desktop: name it, and say plainly that the host's own
    // application names do not apply.
    let _ = writeln!(
        &mut buf,
        "Desktop: {remote_os} on a remote host, reached over SSH from this {local_os} \
         machine."
    );
    let _ = writeln!(
        &mut buf,
        "All desktop actions (`computer`, `computer_run`, `screen_state`) operate on that \
         {remote_os} machine. Its programs, paths and window manager are {remote_os} ones: do \
         not name {local_os} applications or use {local_os} paths."
    );
    buf
}

/// One set's row in the host summary, with the groups it holds back.
///
/// Most of a large set is not advertised, and a model that cannot see a tool
/// cannot ask for it. Naming the groups is what turns the tiering into a
/// choice instead of a blind spot: the tool itself is withheld, but the fact
/// that it exists is not.
fn capability_row(id: &str, name: &str, groups: &[ToolGroupSpec]) -> String {
    use std::fmt::Write;

    let mut row = format!("  - {name} ({id})\n");
    for group in groups {
        let _ = writeln!(
            &mut row,
            "      · {} — {} (not advertised yet; open with \
             `list_capabilities {{\"open\": \"{}\"}}`)",
            group.id, group.about, group.id
        );
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::*;

    #[test]
    fn a_set_row_names_the_groups_it_holds_back() {
        // A tool nobody advertises is only usable if something says it exists.
        // The summary must name the groups — and the open-call that reveals
        // them — or the tiering is a blind spot rather than a choice.
        let android = all_known_toolsets()
            .into_iter()
            .find(|set| set.id() == "android")
            .expect("the android set is always known");
        assert!(!android.tool_groups().is_empty(), "android declares no groups");

        let row = capability_row("android", "Android Device Bridge", android.tool_groups());
        for group in android.tool_groups() {
            assert!(row.contains(group.id), "{} missing from:\n{row}", group.id);
            assert!(row.contains(group.about), "{} about missing", group.id);
        }
        assert!(row.contains("list_capabilities"), "{row}");
    }

    #[test]
    fn a_set_with_no_groups_adds_no_lines() {
        let row = capability_row("ios", "iOS Device Bridge", &[]);
        assert_eq!(row.lines().count(), 1, "{row}");
        assert!(!row.contains("list_capabilities"), "{row}");
    }

    #[test]
    fn a_remote_desktop_of_another_os_is_named_instead_of_the_host() {
        // A macOS gateway driving a Linux container told the model "Host:
        // macos", and the model asked to launch `Terminal` — a program the
        // Linux box does not have. The summary must describe the computer the
        // tools reach.
        let local = std::env::consts::OS;
        let other = if local == "linux" { "macos" } else { "linux" };

        let summary = host_environment_summary_for(Some(other));
        assert!(summary.contains(other), "{summary}");
        assert!(
            summary.contains("remote"),
            "the summary must say the desktop is remote:\n{summary}"
        );
        assert!(
            !summary.contains("Available capabilities:"),
            "the host's own sets are not what the agent can use:\n{summary}"
        );
    }

    #[test]
    fn a_desktop_on_this_host_lists_capabilities_as_before() {
        let local = std::env::consts::OS;
        // Naming this host is the same as naming nothing: same machine, so the
        // ordinary capability list is right.
        for desktop_os in [None, Some(local)] {
            let summary = host_environment_summary_for(desktop_os);
            assert!(summary.starts_with("Host: "), "{summary}");
            assert!(!summary.contains("remote"), "{summary}");
        }
    }

    use crate::platform_tools::Tool as _;

    use super::*;

    #[test]
    fn test_android_toolset_id() {
        let set = AndroidToolset::new();
        assert_eq!(set.id(), "android");
    }

    #[test]
    fn test_android_toolset_includes_pairing_tools() {
        let names: Vec<String> = AndroidToolset::new()
            .tools()
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        assert!(names.contains(&"device_adb_pair".to_string()));
        assert!(names.contains(&"device_adb_status".to_string()));
    }

    #[test]
    fn every_android_tool_is_core_or_grouped() {
        // The registry leaves a tool in neither list visible, so an unclassified
        // tool is not lost — but it is also never opened by a group, which
        // means no tier and no line in the catalog. Adding a tool has to say
        // which of the two it is, and this is where that is enforced.
        let set = AndroidToolset::new();
        let core: std::collections::HashSet<&str> = set.core_tools().iter().copied().collect();
        let grouped: std::collections::HashSet<&str> = set
            .tool_groups()
            .iter()
            .flat_map(|group| group.tools.iter().copied())
            .collect();

        for tool in set.tools() {
            let name = tool.name();
            assert!(
                core.contains(name) || grouped.contains(name),
                "{name} is offered by AndroidToolset but named in neither core_tools nor a group"
            );
        }
    }

    #[test]
    fn the_core_is_the_small_set_a_turn_needs() {
        // Six, because that is the claim the tiering makes: reading, pressing,
        // opening, verifying, waiting and handing back. A seventh belongs in a
        // group, and this test is where that gets decided.
        let set = AndroidToolset::new();
        assert_eq!(set.core_tools().len(), 6, "{:?}", set.core_tools());
    }

    #[test]
    fn no_group_names_a_core_tool() {
        // A group that names a core tool says nothing the core list has not
        // already said, and makes the group's tool count a lie.
        let set = AndroidToolset::new();
        let core: std::collections::HashSet<&str> = set.core_tools().iter().copied().collect();
        for group in set.tool_groups() {
            for name in group.tools {
                assert!(!core.contains(name), "group {} names core tool {name}", group.id);
            }
        }
    }

    #[test]
    fn no_tool_belongs_to_two_groups() {
        // Two groups could both claim a tool; opening one would make it visible
        // while the other still counted it as hidden. One home per tool.
        let set = AndroidToolset::new();
        let mut seen = std::collections::HashMap::new();
        for group in set.tool_groups() {
            for name in group.tools {
                if let Some(previous) = seen.insert(*name, group.id) {
                    panic!("{name} is in both {previous} and {}", group.id);
                }
            }
        }
    }

    #[test]
    fn test_android_toolset_exposes_the_combined_observe_tool() {
        let names: Vec<String> = AndroidToolset::new()
            .tools()
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        assert!(names.contains(&"android_observe".to_string()), "{names:?}");
    }

    #[test]
    fn test_android_toolset_exposes_the_web_tool() {
        // The phone's browser is one more member of the set, so it is offered
        // by the same profile switch as the rest of the screen tools.
        let names: Vec<String> = AndroidToolset::new()
            .tools()
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        assert!(names.contains(&"android_web".to_string()), "{names:?}");
    }

    #[test]
    fn test_android_toolset_exposes_the_visual_search_tool() {
        // Where the tree and OCR both come up empty, the search that can still
        // name an icon is offered by the same profile switch as the rest.
        let names: Vec<String> = AndroidToolset::new()
            .tools()
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        assert!(names.contains(&"android_find_visually".to_string()), "{names:?}");
    }

    #[test]
    fn test_ios_toolset_id() {
        let set = IosToolset::new();
        assert_eq!(set.id(), "ios");
    }
}
