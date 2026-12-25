//! Configuration and result types for a session.

use super::*;

/// How long to wait for the screen to stop changing after an action.
#[derive(Debug, Clone, Copy)]
pub struct SettleConfig {
    /// Delay before the first post-action capture.
    pub initial_delay_ms: u64,
    /// Poll spacing when the first capture still differs from the baseline.
    pub poll_interval_ms: u64,
    /// Maximum number of post-action captures.
    pub max_rounds: usize,
    /// Pixel-change percentage below which the screen counts as settled.
    pub stable_threshold: f32,
    /// The shortest time an action gets to show *any* effect before "no
    /// change" is accepted as the answer.
    ///
    /// Two consecutive identical captures are ambiguous: the screen may have
    /// stopped changing, or it may not have started yet. Without this floor
    /// the loop reads the second case as the first — and a repaint that lands
    /// one poll late is reported to the model as "0.0% changed in pixels",
    /// which is exactly the claim that makes a working click look dead and
    /// send the ladder typing into a field it already filled.
    ///
    /// Measured on WebKitGTK in the bench image: a context menu opens 205 ms
    /// after the right-click on a good run and 1.4 s on a slow one, so a
    /// window built from polls alone (150 ms + 3 × 120 ms) ends before the
    /// paint it was waiting for. The floor is only paid when nothing has
    /// changed yet; an action that does visibly change the screen still
    /// settles as soon as two captures agree.
    pub min_window_ms: u64,
}

impl Default for SettleConfig {
    fn default() -> Self {
        Self {
            initial_delay_ms: 150,
            poll_interval_ms: 120,
            // Enough rounds to cover `min_window_ms` at this poll spacing,
            // since `poll_interval_ms` is what sets the loop's real cadence.
            max_rounds: 12,
            stable_threshold: 0.5,
            min_window_ms: 1_200,
        }
    }
}

/// One value the agent chose to keep across steps.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PinnedNote {
    pub key: String,
    pub value: String,
    /// Session step at which the note was written.
    pub step: usize,
}

/// Per-step latency telemetry.
///
/// Optional and defaulted to `None` so every construction site that does not
/// measure a phase stays honest about not having measured it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StepTiming {
    /// Time spent capturing the step's baseline (screenshot and, when a diff
    /// will use it, the UI tree).
    pub perceive_ms: Option<u64>,
    /// Time spent in the pre-dispatch safety checks (sensitive-UI scan, target
    /// probe, and any re-read of a stale tree).
    pub safety_ms: Option<u64>,
    /// Time spent dispatching the action itself.
    pub dispatch_ms: Option<u64>,
    /// Whether the post-action settle wait was driven by the perception hub
    /// (event-driven) rather than the sleep-and-poll path.
    pub event_driven_settle: bool,
    /// Time spent in the action preflight before dispatch.
    #[serde(default)]
    pub preflight_ms: Option<u64>,
    /// What the preflight decided (`proceed`, `refused`, or `error`).
    #[serde(default)]
    pub preflight_result: Option<crate::PreflightResult>,
    /// Which backend answered the preflight (`native`, `legacy`, `default`).
    #[serde(default)]
    pub preflight_backend: Option<crate::PreflightBackend>,
    /// Stable refusal code, when the preflight refused.
    #[serde(default)]
    pub preflight_code: Option<crate::PreflightCode>,
}

/// What happened to one action.
#[derive(Debug, Clone)]
pub struct StepOutcome {
    pub action: DesktopAction,
    pub result: ActionResult,
    pub verification: StepVerification,
    pub evidence: Option<crate::ActionEvidence>,
    /// Post-action screen state, when one was captured.
    pub state_after: Option<ScreenState>,
    /// Pre-action capture, when the action mutates the screen.
    ///
    /// The session takes this baseline for its own diff; it is handed back
    /// because a replayed timeline needs the frame the decision was made
    /// against, and once the step is over only the caller can keep it.
    pub screenshot_before: Option<crate::Screenshot>,
    /// Pre/post comparison, when both sides were captured.
    pub diff: Option<ScreenDiff>,
    /// Sensitive UI found in the tree before the action.
    pub sensitive_before: Vec<SensitiveUiFinding>,
    /// Sensitive UI found in the tree after the action.
    pub sensitive_after: Vec<SensitiveUiFinding>,
    /// Whether the action aimed at an element the detector flagged.
    pub sensitive_target: bool,
    /// Root cause analysis, present when the step failed.
    pub reflection: Option<FailureAnalysis>,
    /// Number of filesystem snapshots taken before the action.
    pub snapshots_taken: usize,
    /// Identifier of the most recent filesystem snapshot taken for this step,
    /// when one exists. Filesystem only — never evidence of UI undo.
    pub rollback_snapshot_id: Option<String>,
    /// Whether the auto-rollback fired on this step.
    pub rolled_back: bool,
    /// Time spent waiting for the screen to stop changing, when a screenshot
    /// was compared. `None` for non-mutating actions and for steps that never
    /// reached a settle.
    pub settle_ms: Option<u64>,
    /// The step's time budget on the way out: what it had, what it spent.
    ///
    /// `None` when the session has no budget. Present otherwise so a caller
    /// can tell "the desktop was slow" from "the ceiling was tight" without
    /// guessing from wall-clock.
    pub budget: Option<serde_json::Value>,
    /// Phase timings for this step (baseline capture, safety checks, dispatch,
    /// and whether settling was event-driven). Defaulted to all-`None`; filled
    /// in where the step measures each phase.
    pub timing: StepTiming,
}

/// Whether a step may confirm a typed value by reading it back off the screen.
///
/// The accessibility tree answers this question when it publishes values, and
/// `typed_value_hint` is that answer. Some fields do not publish one — a
/// canvas widget, an Electron input whose value the app never exposes, a
/// terminal — and there the tree says nothing about whether the text landed.
/// A person in that position does not give up on the question: they lean in
/// and read the field.
///
/// That is the entire feature: crop the focused field out of the frame the
/// step already captured, OCR the crop, and compare it with what was typed. It
/// is perceptual compensation for a tree that cannot answer, not a second
/// opinion about the run, and it changes no model and no structure.
///
/// # The text never leaves this module
///
/// What OCR reads is matched against the typed text and then dropped. The
/// verdict — a `StepVerification` and an `ActionEffect` — is all that travels
/// on, and `EffectHint` has no field that could carry the text even by
/// mistake. This is deliberate, and it is the difference between reading a
/// field to check a typo and reading a password back to a model.
///
/// # Why a password is never read
///
/// Two independent reasons, because one is an argument and two is a guarantee:
///
/// 1. A field that masks what it holds cannot be read. Every masked character
///    renders the same, so the crop is a row of dots and OCR returns either
///    nothing or a row of `•` — there is no text in the picture to leak.
/// 2. A field the tree marked sensitive is not cropped at all. The crop is
///    skipped before any pixels are taken, so a widget that both masks poorly
///    and renders a live password is never looked at. The findings come from
///    [`scan_sensitive`] on the same tree the field was found in, so "the tree
///    said sensitive" is the same question the prompt's `[sensitive: ...]`
///    marker answers.
///
/// A miss is a `None` — "the screen could not be read" — never a `Failed`. A
/// wrong OCR reading is not evidence that the typing failed, and turning it
/// into one would send the ladder to retype into a field that is already
/// correct.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ReadBack {
    /// Read back only when the models are already installed.
    ///
    /// The models are a separate optional download; when they are absent the
    /// read-back is skipped, and the step falls back to the pixel diff as it
    /// did before this existed. This is the default because it is the one that
    /// cannot turn typing into a fetch.
    #[default]
    InstalledModels,
    /// Never read back. The tree is the only source that may answer.
    Off,
    /// Read back from models under this directory. Same as
    /// [`InstalledModels`](Self::InstalledModels) for a directory with the
    /// files in it, and for a configured `[computer.vision].model_dir` in all
    /// cases — a fetch still never happens.
    ModelDir(String),
}

/// The `[computer.vision]` settings read-back needs, kept as a trait so the
/// driver crate does not depend on the root configuration types.
pub trait VisionConfigLike {
    /// Configured vision mode (`off`, `auto`, ...).
    fn mode(&self) -> &str;
    /// Configured local model directory, possibly empty.
    fn model_dir(&self) -> &str;
    /// Configured OCR recognition preset spelling.
    fn ocr(&self) -> &str {
        ""
    }
}

impl ReadBack {
    /// What `[computer.vision]` says about reading a field back.
    ///
    /// `mode = "off"` is the one setting that turns this off: it says the tree
    /// is the only input this deployment wants, and reading pixels back is
    /// exactly the input it meant. Every other mode leaves the decision to
    /// whether the models are on the machine, which is a `stat` per step and
    /// never a download.
    pub fn from_vision_config<C: VisionConfigLike + ?Sized>(config: &C) -> Self {
        if config.mode().trim().eq_ignore_ascii_case("off") {
            return Self::Off;
        }
        match config.model_dir().trim() {
            "" => Self::InstalledModels,
            dir => Self::ModelDir(dir.to_string()),
        }
    }
}

/// How long a field may be read back for, in one step.
///
/// The two ONNX sessions cost seconds to load on the first use of a process
/// and tens of milliseconds per frame after that. This is not a budget the
/// step pays from — it is a ceiling, so a corrupt model cannot hold a step
/// open. A step whose own budget is shorter stops at that instead; the answer
/// is then `None`, which is what "not checked" means everywhere else here.
#[cfg(feature = "vision")]
pub const READ_BACK_TIMEOUT: Duration = Duration::from_secs(20);

/// Configuration for a [`ComputerSession`].
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub verification: VerificationConfig,
    pub settle: SettleConfig,
    /// Consecutive failed steps that trigger one automatic rollback.
    pub auto_rollback_threshold: usize,
    /// Filesystem paths to snapshot before each mutating action.
    pub snapshot_paths: Vec<String>,
    /// Whether to check each action at all. When false every step reports
    /// `Unverifiable`, which is what "not checked" means.
    pub verify: bool,
    /// Whether a step may read a typed value back off the screen. See
    /// [`ReadBack`].
    pub read_back: ReadBack,
    /// Where input may land. `Background` refuses an input-layer action that
    /// cannot reach the app without taking the foreground, instead of
    /// delivering it anyway.
    pub delivery: DeliveryMode,
    /// How long one step may take, from its first capture to its last.
    ///
    /// `None` keeps the historical behaviour — no ceiling beyond whatever the
    /// caller wraps around the whole tool call. When set, every capture, read,
    /// wait and settle inside the step is capped by what is left, so the step
    /// ends with a budget refusal instead of being cut off from outside.
    pub step_budget: Option<Duration>,
    /// The apps this session may act on (`[computer] allow_apps`).
    ///
    /// Shared, not copied, so a `config.set` that tightens the list reaches a
    /// session that was built before it. An empty list is no boundary, which is
    /// the default.
    pub allow_apps: crate::app_scope::AppAllowlist,
    /// Whether a step may act on a control the sensitive-UI scan flagged
    /// (password/payment/destructive form). Off by default: such an action
    /// is refused before dispatch unless the caller explicitly confirms it.
    pub allow_sensitive_targets: bool,
    /// The tool whose approval covers this session's desktop work.
    ///
    /// A session is built by a caller that has already passed the gate — the
    /// `computer` tool, or `computer.run`'s request. The adapter's inner calls
    /// (AppleScript, the native desktop-control tool) require approval too, and
    /// they run with a bare context that has no ask queue: without this, each
    /// one would be refused by the gate the session was already granted.
    ///
    /// Empty means "no approval carries down", which is the honest default for
    /// a session built outside an approved call.
    pub approved_by: String,
    /// The conversation this session acts for, which an inherited grant is
    /// checked against. Empty outside a conversation.
    pub conversation_id: String,
    /// OCR backend for reading a typed value back off the screen.
    ///
    /// `None` disables read-back even when `read_back` names installed models;
    /// the embedding application supplies its engine here.
    pub read_back_ocr: Option<Arc<dyn crate::ocr::ReadBackOcr>>,
    /// Maximum age of a pending held-input record before the session attempts
    /// a cleanup pass. `None` disables age-based reaping; `Some(120_000)`
    /// bounds any uncertain hold to two minutes.
    pub held_input_max_age_ms: Option<u64>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            verification: VerificationConfig::default(),
            settle: SettleConfig::default(),
            auto_rollback_threshold: 3,
            snapshot_paths: Vec::new(),
            verify: true,
            read_back: ReadBack::InstalledModels,
            delivery: DeliveryMode::Foreground,
            step_budget: None,
            allow_apps: crate::app_scope::AppAllowlist::default(),
            allow_sensitive_targets: false,
            approved_by: String::new(),
            conversation_id: String::new(),
            read_back_ocr: None,
            held_input_max_age_ms: Some(120_000),
        }
    }
}

/// Render pinned notes for tool output. Bounded so a long task cannot grow
/// the prompt without limit.
pub fn render_notes(notes: &[PinnedNote]) -> String {
    const MAX_NOTES: usize = 30;
    const MAX_VALUE_CHARS: usize = 400;

    if notes.is_empty() {
        return String::new();
    }
    let mut out = String::from("Pinned notes (kept across steps):\n");
    for note in notes.iter().take(MAX_NOTES) {
        let value = if note.value.chars().count() > MAX_VALUE_CHARS {
            let truncated: String = note.value.chars().take(MAX_VALUE_CHARS).collect();
            format!("{truncated}…")
        } else {
            note.value.clone()
        };
        out.push_str(&format!("- {} = {}\n", note.key, value));
    }
    if notes.len() > MAX_NOTES {
        out.push_str(&format!("… and {} more\n", notes.len() - MAX_NOTES));
    }
    out
}
