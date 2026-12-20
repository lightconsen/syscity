//! Computer session — the perceive → act → verify step, shared by the
//! production `computer` tool and the [`ComputerUseLoop`] orchestrator.
//!
//! [`ComputerUseLoop`]: crate::use_loop::ComputerUseLoop
//!
//! The loop used to be the only place where three-state verification,
//! consecutive-failure accounting, auto-rollback and reflection lived, and
//! nothing in production ever constructed one — the `computer` tool did its
//! own ad-hoc before/after diff and printed the result as free text. This
//! session is that logic, factored out so both callers run the same code:
//!
//! - **three-state verification** — `Verified` / `Failed` / `Unverifiable`;
//!   a check that could not run moves neither counter
//! - **effect + escalation** — what was established, and which rung to try
//!   next (`px` → `foreground` → `page`)
//! - **auto-rollback** — once, at the configured consecutive-failure
//!   threshold
//! - **reflection** — a rule-based root cause for the failure, so the caller
//!   can act on it instead of retrying blindly
//! - **settling** — poll the screen until it stops changing, reusing the
//!   capture verification needs, instead of sleeping a fixed 250 ms
//! - **pinned notes** — session-scoped key/value memory, because a value read
//!   at step 30 is gone by step 300

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use crate::authority::DesktopAuthority;

use crate::budget::StepBudget;
use crate::display::CoordinateSpace;
use crate::element_index::SnapshotCache;
use crate::page::{PageAction, PageActor, PageTarget};
use crate::reflection::{FailureAnalysis, ReflectionEngine};
use crate::rollback::RollbackManager;
use crate::screen_state::{
    action_changes_geometry, is_screen_mutating_action, pixel_diff, ScreenDiff, ScreenState,
};
use crate::sensitive_ui::{scan_sensitive, SensitiveUiFinding};
use crate::use_loop::StepVerification;
use crate::verification::{VerificationConfig, VerificationCriteria, VerificationEngine};
use crate::{
    ActionEffect, ActionResult, ActionTarget, CleanupState, ClickTarget, ComputerAdapter,
    ComputerError, DeliveryMode, DesktopAction, Escalation, HeldInputState, ObservationBinding,
    PreflightRefusal, Rect, Rung, Screenshot, UiElement,
};

mod account;
mod core;
mod helpers;
mod ladder;
mod preflight;
pub(crate) use preflight::{action_has_side_effects, error_may_have_dispatched};
mod read_back;
mod scope;
mod step;
mod types;
mod verify;

#[cfg(test)]
mod tests;

pub use account::score_evidence;
pub use preflight::{batch_lane, BatchAdmission};
// `judge_read_back`, `READ_BACK_TIMEOUT` and the OCR read-back itself only
// exist with the `vision` feature; a bare re-export of a gated item is an
// unresolved import in a `--no-default-features` build (the Windows cross
// check), so the gate has to be restated here.
pub use crate::ocr::{OcrText, ReadBackOcr};
#[cfg(feature = "vision")]
pub(crate) use helpers::judge_read_back;
pub(crate) use helpers::{typed_value_hint, EffectHint};
pub use types::render_notes;
#[cfg(feature = "vision")]
pub use types::READ_BACK_TIMEOUT;
pub use types::{
    PinnedNote, ReadBack, SessionConfig, SettleConfig, StepOutcome, StepTiming, VisionConfigLike,
};

// The shared free helpers are used from several submodules; one
// re-export keeps each of them a plain `use super::*` away.
pub(super) use helpers::*;

/// Durable sink for a session's safety posture (mutation epoch, observation,
/// backend and pending held input).
///
/// A run persists this immediately before native dispatch and after cleanup
/// is confirmed, so a process that dies or is cancelled mid-gesture leaves a
/// pending held-input record on disk. The next process must refuse input
/// until cleanup is confirmed instead of resuming into a potentially held
/// key or button.
#[async_trait::async_trait]
pub trait PostureSink: Send + Sync {
    /// Persist the latest safety posture.
    async fn persist_posture(&self, posture: SessionPosture);
}

/// A snapshot of the session safety posture handed to [`PostureSink`].
#[derive(Debug, Clone, Default)]
pub struct SessionPosture {
    /// Current monotonic mutation epoch.
    pub mutation_epoch: u64,
    /// Latest observation binding, when the adapter published one.
    pub observation: Option<ObservationBinding>,
    /// Native backend of the outstanding/last held-input record.
    pub backend: Option<String>,
    /// Held input that still blocks new input, if any.
    pub held_input: Option<HeldInputState>,
}

/// A step refused because the platform's hit test found something else at
/// the point the action would land on.
struct OcclusionRefusal {
    result: ActionResult,
    evidence: crate::ActionEvidence,
}

/// Mutable per-session state.
#[derive(Debug, Default)]
struct SessionState {
    step: usize,
    consecutive_failures: usize,
    last_verification: Option<StepVerification>,
    last_error: Option<String>,
    rollback_triggered: bool,
    notes: Vec<PinnedNote>,
    sensitive: Vec<SensitiveUiFinding>,
    snapshot_counts: Vec<usize>,
    /// Identifier of the latest filesystem snapshot taken before a step.
    /// Cleared at each step when no snapshot was taken. Filesystem only.
    last_rollback_snapshot_id: Option<String>,
    /// Pixel → point mapping of the most recent screenshot the session took.
    coordinate_space: Option<CoordinateSpace>,
    /// Where a `hover` probe left the pointer, when it is still there.
    pointer_on_probe: Option<ProbeRest>,
    /// Monotonic mutation epoch: incremented before/after any potentially
    /// mutating dispatch, whether or not dispatch reports success.
    mutation_epoch: u64,
    /// Latest observation binding recorded by the adapter.
    observation: Option<ObservationBinding>,
    /// Latest observation binding retained for diagnostics and checkpoints,
    /// even after a mutation epoch advance invalidates the active binding.
    retained_observation: Option<ObservationBinding>,
    /// The last observation binding the adapter published, used to recognise
    /// a fresh observation and remember the epoch it was recorded at.
    last_binding: Option<crate::ObservationBinding>,
    /// Count of distinct observation bindings recorded for this session.
    /// Advances whenever the published binding changes; used by observation
    /// checkpoints, batch diagnostics and the public epoch accessor.
    observation_epoch: u64,
    /// Mutation epoch at which the current observation binding was first
    /// seen. A dispatch that mutates the desktop advances `mutation_epoch`
    /// past this value, making an action planned against the old binding
    /// stale even when the backend's observation sequence is unchanged.
    binding_mutation_epoch: u64,
    /// Input this session may still hold down.
    held_input: HeldInputState,
    /// Last preflight refusal, for diagnostics and checkpointing.
    last_preflight_refusal: Option<PreflightRefusal>,
    /// The admitted batch plan currently driving the loop's actions.
    batch_plan: Option<preflight::BatchPlan>,
    /// The most recent batch admission result, for diagnostics.
    batch_admission: Option<preflight::BatchAdmission>,
}

/// The control a `hover` probe left the pointer resting on.
#[derive(Debug, Clone, Copy)]
struct ProbeRest {
    /// The control's bounds, when the platform published them.
    ///
    /// `None` still parks the pointer — the corner of the screen is outside a
    /// control whose geometry nobody could read, too — it just cannot *prove*
    /// the point is off the control before moving there.
    bounds: Option<Rect>,
}

/// How long the pointer's move off a probe gets before the step's own actions
/// begin.
///
/// Long enough for a tooltip's dismiss animation — a fade is typically 100–200
/// ms, and a capture taken mid-fade records the dismissing tooltip as a change
/// of its own, outside the action's aim, turning that action's verdict from
/// `Failed` into `Unverifiable`. Short enough that it is not the dominant cost
/// of a step whose budget is usually measured in seconds.
const PARK_SETTLE_MS: u64 = 200;

/// The verification / rollback / memory layer for desktop actions.
pub struct ComputerSession {
    adapter: Arc<dyn ComputerAdapter>,
    verifier: VerificationEngine,
    reflection: ReflectionEngine,
    rollback_manager: Option<Arc<Mutex<RollbackManager>>>,
    config: SessionConfig,
    state: Mutex<SessionState>,
    snapshots: SnapshotCache,
    /// The page side of the ladder, when this session may land in a web page.
    page: Option<PageBinding>,
    /// Push-based perception hub, when one is attached. `None` keeps the
    /// original polling settle path; attached, `settle_and_capture` waits on
    /// the frame stream instead.
    perception: std::sync::RwLock<Option<Arc<crate::perception::PerceptionHub>>>,
    /// Stable owner identity for desktop admission and held-input cleanup.
    owner: String,
    /// Shared admission/ownership boundary for mutating desktop work.
    authority: DesktopAuthority,
    /// Optional durable checkpoint sink for the safety posture.
    posture_sink: Option<Arc<dyn PostureSink>>,
}

/// A page actor and the conversation whose tab it may act on.
struct PageBinding {
    actor: Arc<dyn PageActor>,
    owner: String,
}
