//! Android device control via ADB capability set.

use super::{OsControlScope, PlatformConstraints, PlatformToolSet};
use crate::tools::Tool;

pub use syscity_computer::platform_tools::android::*;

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

    fn tool_groups(&self) -> &'static [crate::computer::platform::ToolGroupSpec] {
        TIER_GROUPS
    }

    /// Android makes all three of the shared judgments.
    ///
    /// Every action is followed by a settle that classifies the effect, a write
    /// is read back from the field, and the accessibility service reports
    /// events a wait can be ended by. The words and the rules are the common
    /// ones in [`crate::computer::platform::screen`]; what this declaration
    /// adds is the statement that they are answers here, not fallbacks.
    fn screen_semantics(&self) -> crate::computer::platform::screen::ScreenSemantics {
        crate::computer::platform::screen::ScreenSemantics::ALL
    }
}

/// The optional groups, by what a turn is trying to do.
///
/// Grouped by task rather than by module: a model that has decided to find a
/// control needs `android_find`, `android_query` and `android_ui_tree`
/// regardless of which file they live in.
static TIER_GROUPS: &[crate::computer::platform::ToolGroupSpec] = &[
    crate::computer::platform::ToolGroupSpec {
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
    crate::computer::platform::ToolGroupSpec {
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
    crate::computer::platform::ToolGroupSpec {
        id: "android.sequence",
        about: "Run a known sequence of steps in one call, for a task long enough that \
                reading between every step would cost more than doing it.",
        tools: &["android_run"],
    },
    crate::computer::platform::ToolGroupSpec {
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
    crate::computer::platform::ToolGroupSpec {
        id: "android.web",
        about: "The phone's browser, driven through the page instead of the tree.",
        tools: &["android_web"],
    },
    crate::computer::platform::ToolGroupSpec {
        id: "android.diagnose",
        about: "Why a screen looks the way it does — a blank, a spinner, a protected \
                window — and the second display for a task the person keeps.",
        tools: &["android_diagnose", "android_display"],
    },
    crate::computer::platform::ToolGroupSpec {
        id: "android.connect",
        about: "Pairing the phone with its own loopback adbd, and reporting the state \
                of that connection.",
        tools: &["device_adb_pair", "device_adb_status"],
    },
];

#[cfg(test)]
mod toolset_tests {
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
}
