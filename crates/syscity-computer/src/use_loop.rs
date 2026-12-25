//! Computer Use loop — the canonical screenshot → decide → execute → verify
//! cycle.
//!
//! This module implements the standard Anthropic Computer Use interaction
//! pattern without tying itself to any specific LLM provider.  The caller
//! supplies a `decide` closure that receives the current [`LoopState`] and
//! returns what to do next.
//!
//! ```text
//! while not done:
//!     screenshot = adapter.screenshot()          // perceive
//!     decision   = decide(state)                 // plan
//!     result     = adapter.execute(action)       // act
//!     ok         = verifier.verify(criteria)     // validate
//! ```

use std::sync::Arc;
use std::time::Duration;

use crate::authority::DesktopAuthority;
use crate::perception::{PerceptionConfig, PerceptionHub};
use crate::session::{ComputerSession, SessionConfig, StepOutcome};
use crate::{ActionResult, ComputerAdapter, DesktopAction, Result, Screenshot, VerificationConfig};

/// Configuration for the Computer Use loop.
#[derive(Debug, Clone, Copy)]
pub struct LoopConfig {
    /// Maximum number of steps before giving up.
    pub max_steps: usize,
    /// Delay after executing an action before verification (ms).
    pub settle_delay_ms: u64,
    /// Whether to run verification after every action.
    pub verify_after_each: bool,
    /// Verification configuration (retries, delay, etc.).
    pub verification: VerificationConfig,
    /// Region to screenshot each iteration (`None` = full screen).
    pub screenshot_region: Option<crate::Rect>,
    /// Ask the model provider to stream its decision and act on the first
    /// complete decision, rather than waiting for the whole answer. Off by
    /// default: an A/B switch until streaming is proven on the providers in
    /// use. Transport-only — the replay fingerprint ignores this field.
    pub stream_decisions: bool,
    /// Run a push-based perception task for the loop and settle from its frame
    /// stream instead of polling. `None` (the default) keeps the polling path.
    pub perception: Option<PerceptionConfig>,
}

impl Default for LoopConfig {
    fn default() -> Self {
        Self {
            max_steps: 30,
            settle_delay_ms: 500,
            verify_after_each: true,
            verification: VerificationConfig::default(),
            screenshot_region: None,
            stream_decisions: false,
            perception: None,
        }
    }
}

/// What the decision maker wants the loop to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopDecision {
    /// Execute a desktop action.
    Action(DesktopAction),
    /// Execute several actions, in order, against the same look.
    ///
    /// This is the batched form of [`Self::Action`], and it exists because a
    /// person filling a form looks once and acts four times (`click → type →
    /// Tab → type`): every action in the batch follows from the picture the
    /// decision was made against. Running them without a capture between is
    /// what turns a twenty-field form from twenty round trips into a handful.
    ///
    /// The loop still records one step per action, settles and verifies each,
    /// and stops the batch at the first action that fails verification or is
    /// refused — the actions after it were planned on a screen that did not
    /// come to pass.
    Batch(Vec<DesktopAction>),
    /// Task is complete.
    Done { message: String },
    /// The agent is stuck and needs human help.
    NeedHelp { reason: String },
}

/// A single step that was executed.
#[derive(Debug, Clone)]
pub struct StepRecord {
    pub step: usize,
    pub action: DesktopAction,
    pub result: ActionResult,
    pub verification: StepVerification,
    pub screenshot_before: Option<Screenshot>,
    pub screenshot_after: Option<Screenshot>,
    /// Number of snapshots taken before this step (for undo / rollback).
    pub snapshots_taken: usize,
    /// Whether the step aimed at an element the sensitive-UI detector flagged.
    ///
    /// Carried on the record rather than only inside the session because a
    /// resumed run rebuilds its history from the checkpoint, and a person
    /// approving that resume is entitled to know which steps touched a
    /// password field or a payment form.
    pub sensitive: bool,
    /// The box a click-like action aimed at, when the visible change landed
    /// somewhere else.
    ///
    /// `Some` only for the case the three-state verdict calls `Unverifiable`
    /// for a reason worth repeating: the screen *did* change, just not where
    /// the action pointed. The diff that established this is dropped when the
    /// step ends, and the run's next decision prompt renders one line per past
    /// step — so without this box, "unchecked" is all a later prompt can say
    /// about a click that visibly missed. A model told only "unchecked" tends
    /// to retry the same click; told where it aimed, it can move.
    ///
    /// `None` for every other step: a change at the target, a tree-corroborated
    /// one, a step that could not be compared at all, or an action that aimed
    /// nowhere (a key press, a launch). Carrying a box in those cases would
    /// say "elsewhere" about a question nobody answered.
    pub aim_missed: Option<crate::Rect>,
}

/// Current state exposed to the decision maker.
#[derive(Debug, Clone)]
pub struct LoopState {
    /// Which step we are about to execute (0-indexed).
    pub step: usize,
    /// The original goal.
    pub goal: String,
    /// The most recent screenshot.
    pub screenshot: Screenshot,
    /// Why the capture is empty, when it is.
    ///
    /// A screen that could not be captured is not a screen with nothing on it.
    /// The loop used to answer both with an empty placeholder `Screenshot`, so
    /// a host whose display is blank — a remote machine with nobody logged in,
    /// a locked session — was reported to the model as an empty screen, which
    /// is a claim about the world rather than about the capture. The reason is
    /// carried here so the decision can say "I could not look", and the run
    /// stops as `NeedHelp` instead of clicking into the dark.
    pub capture_error: Option<String>,
    /// All previously executed steps.
    pub history: Vec<StepRecord>,
    /// Whether the previous step verified successfully.
    pub last_verified: Option<bool>,
    /// Error message from the previous step, if any.
    pub last_error: Option<String>,
    /// Number of consecutive failed steps.
    pub consecutive_failures: usize,
    /// The screen area this capture covers, in screen points.
    ///
    /// `None` means the whole display layout — what a normal step captures.
    /// `Some` means the model asked to look closer at one rectangle on the
    /// previous step, and this capture is that crop. It is not decoration:
    /// a crop's pixels start at the crop's corner, so anything mapping image
    /// pixels back to screen points has to know the origin, or every control
    /// it finds lands at an offset that grows with the distance from the
    /// top-left. [`CoordinateSpace::for_region`] is the mapping built from it.
    ///
    /// [`CoordinateSpace::for_region`]: crate::display::CoordinateSpace::for_region
    pub capture_region: Option<crate::Rect>,
    /// Mid-run user instructions ("steer") drained from the execution
    /// controller before this decision. Rendered into the decision prompt so
    /// a person can redirect the run without cancelling it.
    pub steers: Vec<String>,
}

/// What a verification established about an action.
///
/// Three states, because two cannot hold the truth: a check that could not run
/// is neither a pass nor a failure, and folding it into either invents a fact.
/// `verify_by_diff` used to fold it into a pass — it answered `true` when it had
/// no screenshots to compare, so "could not tell" and "it worked" were the same
/// answer downstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepVerification {
    /// The action's effect was observed.
    Verified,
    /// The action did not have the effect it should have had.
    Failed,
    /// Nothing was established: the check could not run, or no check exists for
    /// this action.
    Unverifiable,
}

impl StepVerification {
    /// A `VerificationEngine` answer, whose false means the criterion was
    /// checked and not met — never "unknown".
    pub fn from_checked(verified: bool) -> Self {
        if verified {
            StepVerification::Verified
        } else {
            StepVerification::Failed
        }
    }

    /// Whether this step was actually verified.
    ///
    /// Both `Failed` and `Unverifiable` answer false here, which is the right
    /// answer to "was it verified?" — but they are not the same thing, and the
    /// enum is what keeps them apart.
    pub fn verified(self) -> bool {
        matches!(self, StepVerification::Verified)
    }
}

/// Outcome of running the loop.
#[derive(Debug, Clone)]
pub struct LoopResult {
    pub success: bool,
    pub steps_taken: usize,
    pub history: Vec<StepRecord>,
    pub final_screenshot: Screenshot,
    pub message: String,
}

/// Where a batch stopped and what made it stop.
///
/// The loop records every planned action, including the `not_run` tail after
/// a refusal, failure or uncertain dispatch. This is the stable summary a
/// caller can read without parsing each record's result payload.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BatchStop {
    /// Zero-based index within the batch of the action that stopped it.
    pub index: usize,
    /// `refused`, `failed`, `delivery_uncertain`, `error` or `screenshot_requested`.
    pub reason: String,
    /// Number of trailing actions recorded as `not_run`.
    pub not_run: usize,
}

impl LoopResult {
    /// The first batch stop recorded in this run's history, if any.
    pub fn batch_stop(&self) -> Option<BatchStop> {
        self.history.iter().find_map(|record| {
            let data = record.result.data.as_ref()?;
            let stop = data.get("batch_stop")?;
            serde_json::from_value::<BatchStop>(stop.clone()).ok()
        })
    }
}

/// Attach the batch stop metadata to the record whose action stopped a batch.
fn note_batch_stop(result: &mut ActionResult, index: usize, reason: &str, not_run: usize) {
    let stop = BatchStop {
        index,
        reason: reason.to_string(),
        not_run,
    };
    let data = result.data.get_or_insert_with(|| serde_json::json!({}));
    if let Some(object) = data.as_object_mut() {
        object.insert("batch_stop".to_string(), serde_json::to_value(stop).unwrap_or_default());
    }
}

/// The state a resumed loop starts from.
///
/// A run cut off by a restart has already taken real actions; the loop must
/// not forget them, or the decision maker would be shown an empty history and
/// asked to do the same things again. `start_step` is absolute — the step
/// numbering continues where the previous process left it, and so does the
/// `max_steps` ceiling.
#[derive(Debug, Clone, Default)]
pub struct LoopResume {
    /// Steps the previous process completed, oldest first.
    pub history: Vec<StepRecord>,
    /// The step number to execute next.
    pub start_step: usize,
    /// Whether the step before the restart verified. Carried so the vision and
    /// image triggers keep the same view of the run.
    pub last_verified: Option<bool>,
    /// Consecutive failures at the checkpoint.
    pub consecutive_failures: usize,
    /// Observation binding the previous process acted against.
    ///
    /// Diagnostic only: the resumed loop never installs this as a live
    /// observation. Any new action must bind to a fresh capture first.
    pub observation: Option<crate::ObservationBinding>,
    /// Epoch of that previous observation, in its own process. Never reused.
    pub observation_epoch: u64,
    /// Held-input cleanup state at the checkpoint.
    pub input_cleanup: crate::CleanupState,
    /// Whether held input was still pending when the run stopped.
    pub held_input_pending: bool,
    /// Session/run/step metadata of the pending input or target lock.
    pub input_owner: Option<crate::platform_tools::target_lock::TargetOwner>,
    /// The run id being resumed, when known.
    pub run_id: Option<String>,
    /// The conversation/session id of the resumed run, when known.
    pub session_id: Option<String>,
}

/// The canonical Computer Use orchestrator.
/// Safety posture restored from a checkpoint when a run resumes.
///
/// A resume always takes a fresh observation; the persisted epoch is only
/// carried far enough that dispatch after resume can never reuse the old one.
#[derive(Debug, Clone, Default)]
pub struct ResumePosture {
    /// Mutation epoch to start above.
    pub mutation_epoch: u64,
    /// Held input still pending cleanup from the previous process.
    pub held_input: Option<crate::HeldInputState>,
}

pub struct ComputerUseLoop {
    adapter: Arc<dyn ComputerAdapter>,
    config: LoopConfig,
    /// Verification / rollback / settle / memory settings, handed to the
    /// session that runs each step.
    session_config: SessionConfig,
    rollback_manager: Option<Arc<tokio::sync::Mutex<crate::RollbackManager>>>,
    /// Optional execution controller for pause / resume / step / cancel.
    execution_controller: Option<Arc<crate::control::ExecutionController>>,
    /// The step engine. Shared with the `computer` tool's code path, so the
    /// loop and the tool cannot drift apart in what "verified" means.
    session: Arc<ComputerSession>,
    /// Shared admission and held-input ledger handed to the step engine.
    desktop_authority: DesktopAuthority,
    /// Where a resumed run starts, when it is one.
    resume: Option<LoopResume>,
    /// Safety posture carried from the checkpoint this run resumes.
    resume_posture: Option<ResumePosture>,
    /// A perception hub supplied by a caller (tests, a shared capture task).
    /// A loop with `LoopConfig::perception` starts its own when `run` begins.
    perception_hub: Option<Arc<PerceptionHub>>,
    /// Durable posture sink forwarded to the session (run checkpoints).
    posture_sink: Option<Arc<dyn crate::session::PostureSink>>,
    /// Where runtime observation and held-input state is checkpointed.
    checkpointer: Option<Arc<crate::run_store::RunCheckpointer>>,
}

/// Stops the background perception capture task when the loop ends, however
/// it ends (a return, an error, a cancellation).
struct CaptureGuard {
    stop: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
    session: Arc<ComputerSession>,
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        self.handle.abort();
        self.session.detach_perception();
    }
}

impl ComputerUseLoop {
    pub fn new(adapter: Arc<dyn ComputerAdapter>) -> Self {
        let session_config = SessionConfig::default();
        let desktop_authority = DesktopAuthority::new();
        let session = Arc::new(
            ComputerSession::new(adapter.clone())
                .with_desktop_authority(desktop_authority.clone())
                .with_config(session_config.clone()),
        );
        Self {
            adapter,
            config: LoopConfig::default(),
            session_config,
            rollback_manager: None,
            execution_controller: None,
            session,
            desktop_authority,
            resume: None,
            resume_posture: None,
            perception_hub: None,
            posture_sink: None,
            checkpointer: None,
        }
    }

    /// Persist runtime observation and held-input state after each batch.
    pub fn with_checkpointer(
        mut self,
        checkpointer: Arc<crate::run_store::RunCheckpointer>,
    ) -> Self {
        self.checkpointer = Some(checkpointer);
        self
    }

    /// Snapshot the session's observation/cleanup state into the checkpoint.
    async fn sync_runtime_checkpoint(&self) {
        if let Some(checkpointer) = self.checkpointer.as_ref() {
            let state = self
                .session
                .runtime_checkpoint_state(Some(checkpointer.run_id()))
                .await;
            checkpointer.runtime_state(&state).await;
        }
    }

    /// Attach a durable posture sink so pending held input is checkpointed
    /// before every native dispatch.
    pub fn with_posture_sink(mut self, sink: Arc<dyn crate::session::PostureSink>) -> Self {
        self.posture_sink = Some(sink);
        self.rebuild_session();
        self
    }

    /// Share one desktop authority across sessions acting on the same desktop.
    pub fn with_desktop_authority(mut self, authority: DesktopAuthority) -> Self {
        self.desktop_authority = authority;
        self.rebuild_session();
        self
    }

    /// Rebuild the step engine after a setting changed.
    fn rebuild_session(&mut self) {
        let mut session = ComputerSession::new(self.adapter.clone())
            .with_desktop_authority(self.desktop_authority.clone())
            .with_config(self.session_config.clone());
        if let Some(mgr) = self.rollback_manager.clone() {
            session = session.with_rollback_manager(mgr);
        }
        if let Some(hub) = self.perception_hub.clone() {
            session.attach_perception(hub);
        }
        if let Some(sink) = self.posture_sink.clone() {
            session = session.with_posture_sink(sink);
        }
        self.session = Arc::new(session);
    }

    /// Stamp a step outcome with the adapter's observational checkpoint facts.
    ///
    /// Only adapters that implement the optional observation API contribute
    /// data here; all other platforms leave the optional fields `None`, which
    /// keeps old checkpoints and replay files compatible.
    async fn attach_checkpoint_metadata(&self, outcome: &mut StepOutcome) {
        let observation = self.adapter.observation_binding();
        let epoch = self.adapter.mutation_epoch();
        let backend = observation
            .as_ref()
            .and_then(|binding| binding.backend.clone())
            .filter(|backend| !backend.is_empty());
        let held_input = if self.adapter.input_ready() {
            None
        } else {
            Some("pending input cleanup (input_ready=false)".to_string())
        };
        let rollback_snapshot_id = match outcome.rollback_snapshot_id.clone() {
            Some(id) => Some(id),
            None => self.session.last_rollback_snapshot_id().await,
        };
        if let Some(evidence) = outcome.result.evidence.as_mut() {
            evidence.observation = observation.clone();
            evidence.mutation_epoch = Some(epoch);
            evidence.backend = backend.clone();
            evidence.held_input = held_input.clone();
            evidence.rollback_snapshot_id = rollback_snapshot_id.clone();
        }
        if let Some(evidence) = outcome.evidence.as_mut() {
            evidence.observation = observation;
            evidence.mutation_epoch = Some(epoch);
            evidence.backend = backend;
            evidence.held_input = held_input;
            evidence.rollback_snapshot_id = rollback_snapshot_id;
        }
    }

    /// Attach a perception hub this loop settles against.
    ///
    /// The hub's stream is the settle source; with none attached the loop
    /// keeps the sleep-and-poll settle path.
    pub fn with_perception_hub(mut self, hub: Arc<PerceptionHub>) -> Self {
        self.perception_hub = Some(hub);
        self.rebuild_session();
        self
    }

    /// Start the loop's own perception capture task when `LoopConfig::perception`
    /// is set. A caller-attached hub is left alone.
    fn maybe_start_perception(&self) -> Option<CaptureGuard> {
        if self.perception_hub.is_some() {
            // A caller-supplied hub is already attached and being fed; do not
            // replace it with a second one.
            return None;
        }
        let cfg = self.config.perception?;
        let hub = Arc::new(PerceptionHub::new(cfg));
        self.session.attach_perception(hub.clone());
        let adapter = self.adapter.clone();
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(crate::perception::capture_loop(adapter, hub, stop_rx));
        Some(CaptureGuard {
            stop: stop_tx,
            handle,
            session: self.session.clone(),
        })
    }

    /// Wait out a pause, or report a cancellation, without consuming a step.
    async fn controller_gate(&self) -> std::result::Result<(), &'static str> {
        match self.execution_controller.as_ref() {
            Some(ctrl) => ctrl.wait_until_resumed().await,
            None => Ok(()),
        }
    }

    pub fn with_config(mut self, config: LoopConfig) -> Self {
        self.config = config;
        self.session_config.verification = config.verification;
        self.session_config.settle.initial_delay_ms = config.settle_delay_ms;
        self.session_config.verify = config.verify_after_each;
        self.rebuild_session();
        self
    }

    /// Attach an execution controller for pause / resume / step / cancel.
    pub fn with_execution_controller(
        mut self,
        controller: Arc<crate::control::ExecutionController>,
    ) -> Self {
        self.execution_controller = Some(controller);
        self
    }

    /// Attach a rollback manager for auto-rollback and step-by-step undo.
    pub fn with_rollback_manager(
        mut self,
        manager: Arc<tokio::sync::Mutex<crate::RollbackManager>>,
    ) -> Self {
        self.rollback_manager = Some(manager);
        self.rebuild_session();
        self
    }

    /// The apps this loop may act on (`[computer] allow_apps`).
    ///
    /// The list is shared, so a config edit reaches a loop that is already
    /// running; this only has to install the handle.
    pub fn with_allow_apps(mut self, allow_apps: crate::app_scope::AppAllowlist) -> Self {
        self.session_config.allow_apps = allow_apps;
        self.rebuild_session();
        self
    }

    /// Whether a step may read a typed value back off the screen.
    ///
    /// The run already carries a vision look, but that one answers "where is
    /// this control" for the perception step. Reading a field back is the
    /// verification step's use of the same models, and `mode = "off"` has to
    /// reach both — a deployment that turned vision off must not have a typing
    /// step quietly look at pixels.
    pub fn with_read_back(mut self, read_back: crate::session::ReadBack) -> Self {
        self.session_config.read_back = read_back;
        self.rebuild_session();
        self
    }

    /// The approval this loop's desktop work runs under.
    ///
    /// The adapter's inner calls require approval and run with a bare context
    /// that has no ask queue, so without this each step would be refused by the
    /// gate the caller already passed. See [`SessionConfig::approved_by`].
    pub fn with_approval_provenance(
        mut self,
        approved_by: impl Into<String>,
        conversation_id: impl Into<String>,
    ) -> Self {
        self.session_config.approved_by = approved_by.into();
        self.session_config.conversation_id = conversation_id.into();
        self.rebuild_session();
        self
    }

    /// Cap every step's wall-clock time (each call gets a fresh budget of
    /// this size). Without one, a hung adapter call can hold a run forever.
    pub fn with_step_budget(mut self, budget: std::time::Duration) -> Self {
        self.session_config.step_budget = Some(budget);
        self.rebuild_session();
        self
    }

    /// Explicitly allow acting on controls the sensitive-UI scan flags.
    /// Off by default; a caller sets this only after a person confirmed.
    pub fn with_sensitive_targets_allowed(mut self, allowed: bool) -> Self {
        self.session_config.allow_sensitive_targets = allowed;
        self.rebuild_session();
        self
    }

    /// Paths to snapshot before each action (directories or files).
    pub fn with_snapshot_paths(mut self, paths: Vec<String>) -> Self {
        self.session_config.snapshot_paths = paths;
        self.rebuild_session();
        self
    }

    /// Continue a run from where a previous process left it.
    ///
    /// The history is carried so the decision maker sees what was already
    /// done, and the step counter continues from the checkpoint — a resumed
    /// run does not get a fresh `max_steps`. Nothing already executed is
    /// replayed: the history is *memory*, not a script.
    pub fn with_resume(mut self, resume: LoopResume) -> Self {
        self.resume = Some(resume);
        self
    }

    /// Restore safety posture from a resumed checkpoint.
    pub fn with_resume_posture(mut self, posture: ResumePosture) -> Self {
        self.resume_posture = Some(posture);
        self
    }

    /// The session shared with the loop (for posture/evidence inspection).
    pub fn session(&self) -> &Arc<ComputerSession> {
        &self.session
    }

    /// Set the consecutive-failure threshold for auto-rollback.
    /// Default is 3.
    pub fn with_auto_rollback_threshold(mut self, threshold: usize) -> Self {
        self.session_config.auto_rollback_threshold = threshold;
        self.rebuild_session();
        self
    }

    /// Undo the last `n` steps by rolling back their snapshots.
    ///
    /// Returns the number of steps actually undone.
    pub async fn undo_steps(&self, n: usize) -> Result<usize> {
        self.session.undo_steps(n).await
    }

    /// Undo the most recent step.
    pub async fn undo_last_step(&self) -> Result<bool> {
        self.session.undo_last_step().await
    }

    /// Run the Computer Use loop.
    ///
    /// `decide` is called every iteration with the current [`LoopState`].
    /// It must return a [`LoopDecision`] telling the loop what to do next.
    pub async fn run<F, Fut>(&self, goal: &str, mut decide: F) -> Result<LoopResult>
    where
        F: FnMut(LoopState) -> Fut,
        Fut: std::future::Future<Output = Result<LoopDecision>>,
    {
        let _perception_guard = self.maybe_start_perception();
        let resume = self.resume.clone().unwrap_or_default();
        let mut history = resume.history;
        let mut last_verified: Option<bool> = resume.last_verified;
        let mut last_error: Option<String> = None;
        let mut consecutive_failures: usize = resume.consecutive_failures;

        // What the *next* capture should cover. The model asks for a closer
        // look by answering with a region screenshot; on the next iteration
        // this is what the loop actually captures. It is one-shot on purpose: a
        // crop the model asked for answers *that* step's question, and the step
        // after it should see the whole screen again unless it asks again.
        // Otherwise a single request for a close-up would narrow every later
        // decision to a rectangle it never chose.
        //
        // It is taken (not read) when the capture is ordered, so the request
        // describes exactly one capture. Leaving it in place would make the
        // field "the region this and every later capture uses", which is the
        // mode the paragraph above rules out.
        let mut next_region: Option<crate::Rect> = None;
        // Steers are instructions for the rest of the run, not for one look:
        // they stay in the decision prompt across steps and are not dropped
        // when a screen change discards the in-flight decision.
        let mut active_steers: Vec<String> = Vec::new();
        const MAX_ACTIVE_STEERS: usize = 16;
        // A screen that keeps animating would otherwise re-decide forever,
        // paying a model call each time without advancing `step`.
        let mut stale_discards: usize = 0;
        const MAX_STALE_DISCARDS: usize = 5;

        // A run is a task: failure counters and memory start clean — unless
        // this *is* a continued task, in which case the counters are the
        // previous process's.
        //
        // The session itself always starts clean: it holds per-step scratch
        // state (screenshots, snapshots, the failure streak), none of which
        // survives a process, and rebuilding it from a checkpoint would be
        // inventing facts about a screen that may have changed.
        self.session.reset().await;
        if let Some(posture) = self.resume_posture.as_ref() {
            self.session
                .adopt_resume_posture(posture.mutation_epoch, posture.held_input.clone())
                .await;
        }

        let mut step = resume.start_step;

        // A resumed run does not trust the old process's observation epoch or
        // claims that input is clean. Pending held input needs explicit
        // cleanup and a readiness check before any decision or dispatch.
        let pending_input = resume.held_input_pending
            || resume.input_cleanup.blocks_new_input()
            || resume.input_owner.is_some();
        if pending_input {
            tracing::warn!(
                "[computer] resuming run with held-input pending (state={}, owner={:?}); \
                 attempting explicit cleanup before any action",
                resume.input_cleanup.as_str(),
                resume.input_owner
            );
            let binding = self.session.current_observation().await;
            let cleaned = self.adapter.cleanup_input(binding.as_ref()).await;
            let ready = cleaned
                .as_ref()
                .is_ok_and(|state| !state.blocks_new_input())
                && self.adapter.input_ready()
                && !self.adapter.cleanup_state().blocks_new_input();
            if !ready {
                if let Err(error) = &cleaned {
                    tracing::warn!("[computer] resume input cleanup failed: {error}");
                }
                tracing::warn!(
                    "[computer] resume cleanup did not restore input readiness; \
                     refusing to plan or dispatch until an operator resolves held input"
                );
                self.sync_runtime_checkpoint().await;
                let final_screenshot = self.fallback_screenshot().await;
                return Ok(LoopResult {
                    success: false,
                    steps_taken: step,
                    history,
                    final_screenshot,
                    message: "Held input is still pending from the interrupted run; cleanup \
                              did not restore input readiness. Resolve held input (release \
                              buttons/keys) and resume again."
                        .to_string(),
                });
            }
            tracing::info!("[computer] resume input cleanup completed; input is ready");
            // Clear the old observation epoch: the resumed run must observe
            // fresh, and the checkpoint should say so.
            self.sync_runtime_checkpoint().await;
        }
        while step < self.config.max_steps {
            // Check execution controller for pause / resume / step / cancel.
            if let Some(ref ctrl) = self.execution_controller {
                if let Err(reason) = ctrl.check_and_wait().await {
                    let final_screenshot = self.fallback_screenshot().await;
                    return Ok(LoopResult {
                        success: false,
                        steps_taken: step,
                        history,
                        final_screenshot,
                        message: reason.to_string(),
                    });
                }
            }

            // Auto-escalation: too many consecutive failures.
            if consecutive_failures >= 5 {
                let final_screenshot = self.fallback_screenshot().await;
                return Ok(LoopResult {
                    success: false,
                    steps_taken: step,
                    history,
                    final_screenshot,
                    message: format!(
                        "Stuck after {} consecutive failures. Last error: {}",
                        consecutive_failures,
                        last_error.as_deref().unwrap_or("unknown")
                    ),
                });
            }

            // 1. Perceive — capture screenshot. A capture that failed is not
            //    an empty screen: carry the reason and let the decision maker
            //    answer "I cannot look" instead of planning on a blank frame.
            //
            //    `take` is what makes a close-up one-shot: the region answers
            //    this capture and is gone, so the next iteration captures the
            //    whole screen unless the model asks again.
            let capture_region = next_region.take().or(self.config.screenshot_region);
            // A hub attached and still producing frames already holds a newer
            // frame than a fresh capture would take; use it when it is fresh
            // and the step wants the whole screen. A close-up or a quiet hub
            // falls back to the adapter, exactly as before.
            let hub_frame = match (capture_region, self.session.perception_hub()) {
                (None, Some(hub)) => hub.latest_frame().filter(|frame| {
                    let window = Duration::from_millis(
                        hub.config().capture_interval_ms.max(1).saturating_mul(3),
                    );
                    frame.captured_at.elapsed() <= window
                }),
                _ => None,
            };
            let (screenshot, capture_error) = match hub_frame {
                Some(frame) => (frame.screenshot, None),
                None => match self.adapter.screenshot(capture_region).await {
                    Ok(shot) => (shot, None),
                    Err(e) => {
                        tracing::warn!("screen capture failed: {e}");
                        (Screenshot::new(String::new(), 0, 0), Some(e.to_string()))
                    }
                },
            };

            // 2. Plan — ask the decision maker what to do.
            if let Some(ctrl) = self.execution_controller.as_ref() {
                active_steers.extend(ctrl.drain_steers());
                if active_steers.len() > MAX_ACTIVE_STEERS {
                    let excess = active_steers.len() - MAX_ACTIVE_STEERS;
                    active_steers.drain(..excess);
                }
            }
            let state = LoopState {
                step,
                goal: goal.to_string(),
                screenshot: screenshot.clone(),
                capture_error: capture_error.clone(),
                history: history.clone(),
                last_verified,
                last_error: last_error.clone(),
                consecutive_failures,
                capture_region,
                steers: active_steers.clone(),
            };

            // The decision can be interrupted: cancel stops the loop without
            // dispatching anything, and a real screen change while the model
            // is deciding discards that answer and re-perceives rather than
            // acting on a picture that is no longer there.
            enum DecisionWait {
                Ready(Result<LoopDecision>),
                Cancelled,
                Stale,
            }
            let hub = self.session.perception_hub();
            let decision_seq = hub.as_ref().map(|h| h.current_seq());
            let cancel = async {
                match self.execution_controller.as_ref() {
                    Some(ctrl) => ctrl.wait_for_cancel().await,
                    None => std::future::pending::<()>().await,
                }
            };
            let changed = async {
                match (hub.as_ref(), decision_seq) {
                    (Some(hub), Some(seq)) => {
                        hub.changed_since(seq).await;
                    }
                    _ => std::future::pending::<()>().await,
                }
            };
            let waited = {
                let fut = decide(state);
                tokio::pin!(fut);
                tokio::select! {
                    res = &mut fut => DecisionWait::Ready(res),
                    _ = cancel => DecisionWait::Cancelled,
                    _ = changed => DecisionWait::Stale,
                }
            };
            let decision = match waited {
                DecisionWait::Ready(res) => {
                    stale_discards = 0;
                    res?
                }
                DecisionWait::Cancelled => {
                    let final_screenshot = self.fallback_screenshot().await;
                    return Ok(LoopResult {
                        success: false,
                        steps_taken: step,
                        history,
                        final_screenshot,
                        message: "Execution cancelled by user".to_string(),
                    });
                }
                DecisionWait::Stale => {
                    // No step consumed: re-observe and ask again, but do not
                    // spin forever on a continuously animating screen.
                    stale_discards += 1;
                    if stale_discards >= MAX_STALE_DISCARDS {
                        let final_screenshot = self.fallback_screenshot().await;
                        return Ok(LoopResult {
                            success: false,
                            steps_taken: step,
                            history,
                            final_screenshot,
                            message: format!(
                                "The screen kept changing while deciding ({stale_discards} \
                                 attempts); stopped without acting so the next decision sees \
                                 a settled screen"
                            ),
                        });
                    }
                    continue;
                }
            };

            match decision {
                LoopDecision::Done { message } => {
                    return Ok(LoopResult {
                        success: true,
                        steps_taken: step,
                        history,
                        final_screenshot: screenshot,
                        message,
                    });
                }
                LoopDecision::NeedHelp { reason } => {
                    return Ok(LoopResult {
                        success: false,
                        steps_taken: step,
                        history,
                        final_screenshot: screenshot,
                        message: reason,
                    });
                }
                LoopDecision::Action(action) => {
                    if let Err(reason) = self.controller_gate().await {
                        let final_screenshot = self.fallback_screenshot().await;
                        return Ok(LoopResult {
                            success: false,
                            steps_taken: step,
                            history,
                            final_screenshot,
                            message: reason.to_string(),
                        });
                    }
                    let ran = self
                        .run_actions(
                            &mut history,
                            vec![action],
                            step,
                            &mut consecutive_failures,
                            &mut last_verified,
                            &mut last_error,
                            &mut next_region,
                            &screenshot,
                        )
                        .await;
                    step += ran.max(1);
                    if last_verified == Some(false) && consecutive_failures >= 5 {
                        // The batch's failure reached the escalation ceiling;
                        // stop here rather than looping once more.
                        let final_screenshot = self.fallback_screenshot().await;
                        return Ok(LoopResult {
                            success: false,
                            steps_taken: step,
                            history,
                            final_screenshot,
                            message: format!(
                                "Stuck after {} consecutive failures. Last error: {}",
                                consecutive_failures,
                                last_error.as_deref().unwrap_or("unknown")
                            ),
                        });
                    }
                }
                LoopDecision::Batch(actions) => {
                    if let Err(reason) = self.controller_gate().await {
                        let final_screenshot = self.fallback_screenshot().await;
                        return Ok(LoopResult {
                            success: false,
                            steps_taken: step,
                            history,
                            final_screenshot,
                            message: reason.to_string(),
                        });
                    }
                    let ran = self
                        .run_actions(
                            &mut history,
                            actions,
                            step,
                            &mut consecutive_failures,
                            &mut last_verified,
                            &mut last_error,
                            &mut next_region,
                            &screenshot,
                        )
                        .await;
                    step += ran.max(1);
                    if last_verified == Some(false) && consecutive_failures >= 5 {
                        let final_screenshot = self.fallback_screenshot().await;
                        return Ok(LoopResult {
                            success: false,
                            steps_taken: step,
                            history,
                            final_screenshot,
                            message: format!(
                                "Stuck after {} consecutive failures. Last error: {}",
                                consecutive_failures,
                                last_error.as_deref().unwrap_or("unknown")
                            ),
                        });
                    }
                }
            }
        }

        // Max steps reached.
        let final_screenshot = self.fallback_screenshot().await;
        Ok(LoopResult {
            success: false,
            steps_taken: history.len(),
            history,
            final_screenshot,
            message: format!("Max steps ({}) reached", self.config.max_steps),
        })
    }

    /// Run one step's worth of actions, recording each as its own step.
    ///
    /// The first actions of a batch run unobserved — dispatched and accounted,
    /// with no settle-and-capture between them — because that is the cost the
    /// batch exists to remove. The last one is observed as any single action
    /// is, so the next decision sees where the batch really ended up.
    ///
    /// The batch stops at the first action that fails. The rest were planned
    /// on top of it; running them would be acting on a screen that did not
    /// come to pass. A `Screenshot` action is a request for the *next*
    /// capture, not something to dispatch, so it ends the batch the way it
    /// ends a single-action step: the loop takes the picture next iteration.
    ///
    /// Every action gets its own `StepRecord` and its own number. A batch is
    /// one look with several actions, not one step: the record still has to
    /// show what each action did, and undo counts actions.
    #[allow(clippy::too_many_arguments)]
    async fn run_actions(
        &self,
        history: &mut Vec<StepRecord>,
        actions: Vec<DesktopAction>,
        step: usize,
        consecutive_failures: &mut usize,
        last_verified: &mut Option<bool>,
        last_error: &mut Option<String>,
        next_region: &mut Option<crate::Rect>,
        screenshot: &Screenshot,
    ) -> usize {
        // `step` is the loop's counter and only moves once per iteration; a
        // batch's actions are numbered from it so the history stays sorted.
        let total = actions.len();
        // A batch is admitted as a whole before its first action dispatches:
        // one observation binding, one desktop-input lane, every action
        // preflighted. Screenshot is a request for the next capture, not an
        // input action, so admission covers the input prefix before it.
        let batch_end = if total > 1 {
            actions
                .iter()
                .position(|action| matches!(action, DesktopAction::Screenshot { .. }))
                .unwrap_or(total)
        } else {
            0
        };
        if batch_end > 0 {
            let admission = self.session.admit_batch(&actions[..batch_end]).await;
            if !admission.admitted {
                tracing::info!(
                    "[computer] batch admission refused at index {:?}: {:?}",
                    admission.refused_index,
                    admission.detail
                );
            }
        }

        let mut ran = 0usize;
        let mut stop: Option<(usize, &'static str)> = None;
        for (index, action) in actions.iter().cloned().enumerate() {
            let record_step = step + ran;
            let is_last = index + 1 == total;
            // Whether this action refused. A refusal is not a verification
            // failure, so `last_verified` cannot carry it; the batch still has
            // to stop on one. Declared out here because the decision to break
            // is made after the match.
            let mut refused = false;

            // A screenshot is a request for the *next* capture, not an action
            // to dispatch: capturing it inside the session and then also
            // capturing at the top of the next iteration takes two pictures,
            // and the session's copy is thrown away. The loop owns the
            // capture, so it records what the model asked to see and lets the
            // next iteration take it. It also ends the batch: the actions
            // after it were planned on a picture that no longer describes the
            // screen.
            if let DesktopAction::Screenshot { region } = &action {
                *next_region = *region;
                let coverage = match region {
                    Some(r) => format!("({}, {}) {}x{}", r.x, r.y, r.width, r.height),
                    None => "the whole screen".to_string(),
                };
                let mut screenshot_result = ActionResult::success(format!(
                    "the next capture will cover {coverage}; nothing was changed on the screen"
                ));
                if total > 1 && index + 1 < total {
                    note_batch_stop(
                        &mut screenshot_result,
                        index,
                        "screenshot_requested",
                        total - index - 1,
                    );
                }
                history.push(StepRecord {
                    step: record_step,
                    action: action.clone(),
                    result: screenshot_result,
                    verification: StepVerification::Unverifiable,
                    screenshot_before: Some(screenshot.clone()),
                    screenshot_after: None,
                    snapshots_taken: 0,
                    sensitive: false,
                    aim_missed: None,
                });
                ran += 1;
                // Asking to look is not a failure, and it is not a success
                // either. Neither counter should move, or a model that asked
                // for a close-up before acting would arrive at its first
                // action already flagged as having failed once.
                *last_verified = None;
                *last_error = None;
                if index + 1 < total {
                    stop = Some((index, "screenshot_requested"));
                }
                break;
            }

            ran += 1;
            let mut stop_reason: Option<&'static str> = None;
            // Act → settle → verify, in the session. Snapshots before the
            // step, three-state verification after it, failure accounting,
            // auto-rollback and reflection all happen there — the loop only
            // decides what to do next. Only the last action of the batch is
            // observed.
            let observed = is_last || total == 1;
            match self
                .session
                .execute_in_batch(action.clone(), observed)
                .await
            {
                Ok(mut outcome) => {
                    // Attach observation/epoch/backend/held-input metadata to
                    // the evidence before it is recorded. The checkpoint reads
                    // these optional fields to invalidate stale bindings and
                    // block resume on pending input cleanup.
                    self.attach_checkpoint_metadata(&mut outcome).await;
                    // The session already computed root-cause reflection for a
                    // failed step; keep it on the recorded result so the run
                    // trace, checkpoint and handoff do not drop it (the tool
                    // path surfaces it separately in `build_tool_result`).
                    if let Some(analysis) = outcome.reflection.as_ref() {
                        outcome.result.message.push_str(&format!(
                            "\n[failure] cause={:?} confidence={:.2}: {}",
                            analysis.root_cause, analysis.confidence, analysis.details
                        ));
                    }
                    let verification = outcome.verification;
                    let sensitive = outcome.sensitive_target;
                    // An adapter can dispatch and return an `ActionResult` with
                    // `success: false`. For an unobserved batch action that
                    // lands as Unverifiable, which the checks below do not
                    // treat as a failure — but it is still a failed action and
                    // the rest of the batch was planned on a screen it did not
                    // produce.
                    let action_failed = !outcome.result.success;
                    let evidence = outcome
                        .evidence
                        .as_ref()
                        .or(outcome.result.evidence.as_ref());
                    // A refusal is `Unverifiable` on purpose — nothing was
                    // delivered, so nothing failed, and a run of refusals must
                    // not trip the rollback threshold. But it *ends the batch*
                    // all the same: everything after it was planned on the
                    // screen the refused action was supposed to produce.
                    refused = evidence.is_some_and(|e| e.effect == crate::ActionEffect::Refused);
                    // An uncertain dispatch or held-input cleanup that still
                    // blocks input also ends the batch: continuing would stack
                    // native input on a state nobody can honestly describe.
                    let uncertain = evidence.is_some_and(|e| {
                        e.delivery == crate::DeliveryDisposition::DeliveryUncertain
                            || e.cleanup.is_some_and(|cleanup| cleanup.blocks_new_input())
                            || (e.mutation_may_have_occurred == Some(true)
                                && !matches!(
                                    e.delivery,
                                    crate::DeliveryDisposition::DeliveredVerified
                                        | crate::DeliveryDisposition::NotDelivered
                                ))
                    });
                    // Read before the outcome is taken apart: the diff is the
                    // only thing that knows where the change happened, and
                    // this record outlives it.
                    let aim_missed = outcome.diff.as_ref().and_then(|d| d.aim_missed());
                    *consecutive_failures = self.session.consecutive_failures().await;
                    *last_error = self.session.last_error().await;
                    *last_verified = match verification {
                        StepVerification::Verified => Some(true),
                        StepVerification::Failed => Some(false),
                        StepVerification::Unverifiable => None,
                    };
                    if action_failed {
                        *last_verified = Some(false);
                        *last_error = Some(outcome.result.message.clone());
                    }
                    if uncertain {
                        *last_verified = Some(false);
                        *last_error = Some(outcome.result.message.clone());
                    }
                    if outcome.rolled_back {
                        tracing::warn!("step rolled back automatically");
                    }
                    if refused {
                        stop_reason = Some("refused");
                    } else if uncertain {
                        stop_reason = Some("delivery_uncertain");
                    } else if action_failed || verification == StepVerification::Failed {
                        stop_reason = Some("failed");
                    }

                    let mut result = outcome.result;
                    if let Some(reason) = stop_reason.filter(|_| total > 1) {
                        note_batch_stop(&mut result, index, reason, total - index - 1);
                    }
                    history.push(StepRecord {
                        step: record_step,
                        action,
                        result,
                        verification,
                        // The frame the decision was made against. Kept on
                        // the record because the replay timeline pairs it
                        // with the post-action one; a run that dropped it
                        // could show what a step changed but never what it
                        // was looking at.
                        screenshot_before: outcome.screenshot_before,
                        screenshot_after: outcome.state_after.map(|state| state.screenshot),
                        snapshots_taken: outcome.snapshots_taken,
                        sensitive,
                        aim_missed,
                    });
                }
                Err(e) => {
                    *consecutive_failures = self.session.record_error(&e.to_string()).await;
                    *last_verified = Some(false);
                    *last_error = Some(e.to_string());
                    stop_reason = Some("error");
                    let mut result = ActionResult::error(e.to_string());
                    if total > 1 {
                        note_batch_stop(&mut result, index, "error", total - index - 1);
                    }
                    history.push(StepRecord {
                        step: record_step,
                        action,
                        result,
                        // The action itself errored: that is a failure, not an
                        // absent check.
                        verification: StepVerification::Failed,
                        screenshot_before: None,
                        screenshot_after: None,
                        snapshots_taken: 0,
                        sensitive: false,
                        // Nothing was delivered, so nothing aimed.
                        aim_missed: None,
                    });
                }
            }

            // A failed, refused or uncertain action ends the batch: everything
            // after it was planned on a state it was supposed to produce.
            if stop_reason.is_none() && (*last_verified == Some(false) || refused) {
                stop_reason = Some(if refused { "refused" } else { "failed" });
                if let Some(record) = history.last_mut().filter(|_| total > 1) {
                    note_batch_stop(
                        &mut record.result,
                        index,
                        stop_reason.unwrap_or("failed"),
                        total - index - 1,
                    );
                }
            }
            if let Some(reason) = stop_reason {
                stop = Some((index, reason));
                break;
            }
        }

        // Every action after the stopping one is recorded as `not_run`: it
        // was planned on a screen that did not come to pass, so no native
        // dispatch is attempted for it. An admitted batch that finished all
        // actions has no stop entry. Single-action steps never admit.
        if let Some((stopped_at, reason)) = stop {
            for (offset, action) in actions.iter().enumerate().skip(stopped_at + 1) {
                let record_step = step + ran;
                ran += 1;
                let mut result = ActionResult::error(format!(
                    "not_run: batch stopped at action {stopped_at} ({reason})"
                ));
                result.data = Some(serde_json::json!({
                    "not_run": true,
                    "action_index": offset,
                    "batch_stopped_at": stopped_at,
                    "stopped_reason": reason,
                }));
                history.push(StepRecord {
                    step: record_step,
                    action: action.clone(),
                    result,
                    verification: StepVerification::Unverifiable,
                    screenshot_before: None,
                    screenshot_after: None,
                    snapshots_taken: 0,
                    sensitive: false,
                    aim_missed: None,
                });
            }
        }
        self.session.clear_batch_admission().await;
        self.sync_runtime_checkpoint().await;
        ran
    }

    /// Take a screenshot, falling back to an empty placeholder when the
    /// display is not available (e.g. headless / CI).
    async fn fallback_screenshot(&self) -> Screenshot {
        self.adapter
            .screenshot(self.config.screenshot_region)
            .await
            .unwrap_or_else(|_| Screenshot::new(String::new(), 0, 0))
    }
}

#[cfg(test)]
mod tests {
    // The verification rules that used to live here now live in
    // `computer::session`, which the loop delegates to. Their tests moved
    // with them.

    use super::*;

    #[test]
    fn test_loop_config_default() {
        let cfg = LoopConfig::default();
        assert_eq!(cfg.max_steps, 30);
        assert!(cfg.verify_after_each);
    }

    #[test]
    fn test_loop_decision_serde() {
        let d = LoopDecision::Done {
            message: "finished".to_string(),
        };
        // LoopDecision does not derive Serialize, but we can at least clone it.
        let _cloned = d.clone();
        assert_eq!(
            d,
            LoopDecision::Done {
                message: "finished".to_string()
            }
        );
    }

    #[test]
    fn test_loop_state_creation() {
        let state = LoopState {
            step: 0,
            goal: "test".to_string(),
            screenshot: Screenshot::new(String::new(), 100, 100),
            capture_error: None,
            history: vec![],
            last_verified: None,
            last_error: None,
            consecutive_failures: 0,
            capture_region: None,
            steers: Vec::new(),
        };
        assert_eq!(state.step, 0);
        assert!(state.history.is_empty());
        assert_eq!(state.consecutive_failures, 0);
    }

    /// An adapter that records what area each capture was asked for.
    ///
    /// The region the loop captures with is the whole point of a close-up, and
    /// it is invisible from the decision side: the model asks, and whether the
    /// request reached the adapter is a fact only the adapter can report.
    struct RegionRecorder {
        asked: std::sync::Mutex<Vec<Option<crate::Rect>>>,
    }

    #[async_trait::async_trait]
    impl crate::ComputerAdapter for RegionRecorder {
        async fn screenshot(&self, region: Option<crate::Rect>) -> crate::Result<Screenshot> {
            self.asked.lock().unwrap().push(region);
            Ok(Screenshot::new(String::new(), 100, 100))
        }

        async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<crate::UiElement>> {
            Ok(Vec::new())
        }

        async fn execute(
            &self,
            _action: crate::DesktopAction,
        ) -> crate::Result<crate::ActionResult> {
            Ok(crate::ActionResult::success("ok"))
        }

        async fn wait_for(
            &self,
            _condition: crate::WaitCondition,
            _timeout: std::time::Duration,
        ) -> crate::Result<bool> {
            Ok(true)
        }
    }

    /// The model asks for a close-up, and the next capture is that close-up —
    /// once. A request is not a mode: the step after it sees the whole screen
    /// again, because the model chose the crop to answer one question and never
    /// said it wanted every later decision made through that rectangle.
    #[tokio::test]
    async fn a_region_request_narrows_exactly_the_next_capture() {
        use crate::DesktopAction;

        let adapter = Arc::new(RegionRecorder {
            asked: std::sync::Mutex::new(Vec::new()),
        });
        let loop_ = ComputerUseLoop::new(adapter.clone());
        let region = crate::Rect::new(100, 50, 300, 200);
        let mut step = 0usize;
        let mut seen_regions = Vec::new();

        loop_
            .run("look closer at the dialog", |state| {
                seen_regions.push(state.capture_region);
                step += 1;
                async move {
                    match step {
                        1 => Ok(LoopDecision::Action(DesktopAction::Screenshot {
                            region: Some(region),
                        })),
                        // A second step that acts on what it saw, so the loop
                        // takes a *third* capture. That third one is the only
                        // observation that can show the crop was one-shot: with
                        // two captures the loop has not yet been asked to take
                        // a picture after the close-up was used.
                        2 => Ok(LoopDecision::Action(DesktopAction::Click {
                            target: crate::ClickTarget::Coordinate(crate::Point::new(10, 10)),
                            button: crate::MouseButton::Left,
                        })),
                        _ => Ok(LoopDecision::Done {
                            message: "read the close-up".to_string(),
                        }),
                    }
                }
            })
            .await
            .unwrap();

        let asked = adapter.asked.lock().unwrap().clone();
        // Every capture the adapter was asked for, in order. The session's own
        // settle polls appear here too (they take no region), so the claim is
        // about the *positions*, not the total: none first, the crop exactly
        // second, and never again.
        assert_eq!(asked[0], None, "the first capture is the whole screen");
        assert_eq!(asked[1], Some(region), "the second is the close-up");
        assert!(
            asked[2..].iter().all(|r| r.is_none()),
            "the crop is a request, not a mode: it must not survive into any \
             later capture, got {asked:?}"
        );
        assert_eq!(
            asked.iter().filter(|r| r.is_some()).count(),
            1,
            "one request means one close-up: {asked:?}"
        );
        // What the decision maker was *told* it was looking at, which is what
        // the prompt renders. The second decision is made against the close-up,
        // because that is the capture the loop took after the request; the
        // third is made against the whole screen again.
        assert_eq!(seen_regions, vec![None, Some(region), None]);
    }

    /// A whole-screen screenshot request widens the next capture back, which is
    /// how a model escapes a close-up it no longer wants.
    #[tokio::test]
    async fn a_whole_screen_request_widens_the_next_capture() {
        use crate::DesktopAction;

        let adapter = Arc::new(RegionRecorder {
            asked: std::sync::Mutex::new(Vec::new()),
        });
        let loop_ = ComputerUseLoop::new(adapter.clone());
        let region = crate::Rect::new(0, 0, 50, 50);
        let mut step = 0usize;

        loop_
            .run("zoom out again", |_state| {
                step += 1;
                async move {
                    match step {
                        1 => Ok(LoopDecision::Action(DesktopAction::Screenshot {
                            region: Some(region),
                        })),
                        2 => Ok(LoopDecision::Action(DesktopAction::Screenshot { region: None })),
                        _ => Ok(LoopDecision::Done {
                            message: "back to the whole screen".to_string(),
                        }),
                    }
                }
            })
            .await
            .unwrap();

        let asked = adapter.asked.lock().unwrap().clone();
        assert_eq!(asked, vec![None, Some(region), None]);
    }

    #[tokio::test]
    async fn test_execution_controller_cancels_loop() {
        // Verify that attaching an already-cancelled controller aborts the loop
        // immediately with a cancellation message.
        let adapter = Arc::new(crate::headless::HeadlessComputerAdapter::new());
        let ctrl = crate::control::ExecutionController::new();
        ctrl.cancel().await;

        let loop_ = ComputerUseLoop::new(adapter).with_execution_controller(ctrl);

        let result = loop_
            .run("test goal", |_state| async {
                Ok(LoopDecision::Done {
                    message: "should not reach".to_string(),
                })
            })
            .await;

        assert!(result.is_ok());
        let result = result.unwrap();
        assert!(!result.success);
        assert_eq!(result.steps_taken, 0);
        assert!(result.message.contains("cancelled"));
    }

    #[tokio::test]
    async fn test_undo_steps_with_rollback_manager() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("workspace.txt");
        tokio::fs::write(&file, "original").await.unwrap();

        let mgr = Arc::new(tokio::sync::Mutex::new(crate::RollbackManager::with_backup_dir(
            tmp.path().join("backups"),
        )));

        let loop_ = ComputerUseLoop::new(Arc::new(crate::headless::HeadlessComputerAdapter::new()))
            .with_rollback_manager(mgr.clone())
            .with_snapshot_paths(vec![file.to_string_lossy().to_string()]);

        // Create real snapshots in the manager (simulating what run() would do).
        {
            let mut m = mgr.lock().await;
            m.snapshot_file(&file).await.unwrap();
        }
        tokio::fs::write(&file, "after-step-0").await.unwrap();

        {
            let mut m = mgr.lock().await;
            m.snapshot_file(&file).await.unwrap();
        }
        tokio::fs::write(&file, "after-step-1").await.unwrap();

        // Simulate two steps, each taking one snapshot.
        loop_.session.push_snapshot_count(1).await; // step 0
        loop_.session.push_snapshot_count(1).await; // step 1

        let undone = loop_.undo_steps(1).await.unwrap();
        assert_eq!(undone, 1);

        // Only the last snapshot should have been restored
        let content = tokio::fs::read_to_string(&file).await.unwrap();
        assert_eq!(content, "after-step-0");

        // Undo the remaining step
        let undone = loop_.undo_steps(1).await.unwrap();
        assert_eq!(undone, 1);

        let content = tokio::fs::read_to_string(&file).await.unwrap();
        assert_eq!(content, "original");
    }

    #[tokio::test]
    async fn test_undo_last_step_no_manager_returns_false() {
        let loop_ = ComputerUseLoop::new(Arc::new(crate::headless::HeadlessComputerAdapter::new()));

        let undone = loop_.undo_last_step().await.unwrap();
        assert!(!undone);
    }

    /// An adapter that cannot capture must not look like an adapter that
    /// captured an empty screen. The decision maker is handed the reason, and
    /// can stop the run instead of planning against a blank frame.
    #[tokio::test]
    async fn a_failed_capture_reaches_the_decision_maker() {
        use crate::ComputerError;

        /// Every capture fails; nothing else is reachable.
        struct BlindAdapter;

        #[async_trait::async_trait]
        impl crate::ComputerAdapter for BlindAdapter {
            async fn screenshot(&self, _region: Option<crate::Rect>) -> crate::Result<Screenshot> {
                Err(ComputerError::BlankScreen("no desktop session is drawing on it".to_string()))
            }

            async fn read_ui_tree(
                &self,
                _app: Option<&str>,
            ) -> crate::Result<Vec<crate::UiElement>> {
                Ok(Vec::new())
            }

            async fn execute(
                &self,
                _action: crate::DesktopAction,
            ) -> crate::Result<crate::ActionResult> {
                Err(ComputerError::NoDisplay)
            }

            async fn wait_for(
                &self,
                _condition: crate::WaitCondition,
                _timeout: std::time::Duration,
            ) -> crate::Result<bool> {
                Ok(true)
            }
        }

        let loop_ = ComputerUseLoop::new(Arc::new(BlindAdapter));
        let mut seen = None;

        let result = loop_
            .run("open the calculator", |state| {
                seen = state.capture_error.clone();
                async {
                    // The model says "I cannot look", which is what a real one
                    // should be told to do.
                    Ok(LoopDecision::NeedHelp {
                        reason: "the screen could not be captured".to_string(),
                    })
                }
            })
            .await
            .expect("the loop returns a result rather than panicking");

        assert!(!result.success);
        let reason = seen.expect("the decision maker was told why the capture is empty");
        assert!(
            reason.contains("no desktop session is drawing"),
            "the reason must survive to the decision: {reason}"
        );
    }

    #[test]
    fn test_computer_use_loop_builder_methods() {
        let adapter = Arc::new(crate::headless::HeadlessComputerAdapter::new());
        let mgr = Arc::new(tokio::sync::Mutex::new(crate::RollbackManager::with_backup_dir(
            std::env::temp_dir().join("test"),
        )));

        let loop_ = ComputerUseLoop::new(adapter)
            .with_rollback_manager(mgr)
            .with_snapshot_paths(vec!["/tmp/workspace".to_string()])
            .with_auto_rollback_threshold(5);

        assert_eq!(loop_.session_config.snapshot_paths.len(), 1);
        assert_eq!(loop_.session_config.auto_rollback_threshold, 5);
        assert!(loop_.rollback_manager.is_some());
    }

    /// A miss reaches the record the next decision is built from.
    ///
    /// The session establishes "the change was not where the click pointed"
    /// and returns it on the diff. The diff dies with the step; the record is
    /// what the loop hands back. Losing the fact in between is invisible in
    /// every unit test of either half — the session still reports
    /// `Unverifiable` and the record still says `Unverifiable` — and only
    /// shows up as a model that retries the same click forever.
    #[cfg(feature = "vision")]
    #[tokio::test]
    async fn a_miss_lands_on_the_step_record() {
        use std::sync::atomic::{AtomicBool, Ordering};

        /// Blanks until something is clicked, then paints a corner — a change
        /// that is real and is not the click.
        ///
        /// Keyed on the click rather than on a capture count: the loop takes
        /// one capture for perception and another as the step's baseline, so
        /// "paint from the second capture" would paint the baseline too and
        /// the diff would find nothing.
        struct CornerPainter {
            clicked: AtomicBool,
        }

        #[async_trait::async_trait]
        impl crate::ComputerAdapter for CornerPainter {
            async fn screenshot(&self, _region: Option<crate::Rect>) -> crate::Result<Screenshot> {
                use base64::Engine as _;
                let mut img = image::RgbImage::new(200, 200);
                if self.clicked.load(Ordering::SeqCst) {
                    for y in 150..182 {
                        for x in 150..182 {
                            img.put_pixel(x, y, image::Rgb([255, 255, 255]));
                        }
                    }
                }
                let mut buf = std::io::Cursor::new(Vec::new());
                image::DynamicImage::ImageRgb8(img)
                    .write_to(&mut buf, image::ImageFormat::Png)
                    .expect("a PNG");
                Ok(Screenshot::new(
                    base64::engine::general_purpose::STANDARD.encode(buf.into_inner()),
                    200,
                    200,
                ))
            }

            async fn read_ui_tree(
                &self,
                _app: Option<&str>,
            ) -> crate::Result<Vec<crate::UiElement>> {
                Ok(Vec::new())
            }

            async fn execute(&self, _action: DesktopAction) -> crate::Result<ActionResult> {
                self.clicked.store(true, Ordering::SeqCst);
                Ok(ActionResult::success("clicked"))
            }

            async fn wait_for(
                &self,
                _condition: crate::WaitCondition,
                _timeout: std::time::Duration,
            ) -> crate::Result<bool> {
                Ok(true)
            }

            async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
                Ok(crate::DisplayGeometry::new(vec![
                    crate::DisplayInfo::new(0, 0, 200, 200).primary()
                ]))
            }
        }

        let loop_ = ComputerUseLoop::new(Arc::new(CornerPainter {
            clicked: AtomicBool::new(false),
        }))
        .with_config(LoopConfig {
            settle_delay_ms: 0,
            max_steps: 2,
            ..LoopConfig::default()
        });

        let result = loop_
            .run("click the thing", move |state| async move {
                if !state.history.is_empty() {
                    return Ok(LoopDecision::Done { message: "stop".to_string() });
                }
                Ok(LoopDecision::Action(DesktopAction::Click {
                    target: crate::types::ClickTarget::Coordinate(crate::types::Point::new(10, 10)),
                    button: crate::types::MouseButton::Left,
                }))
            })
            .await
            .expect("a run");

        assert_eq!(result.history.len(), 1, "one step ran");
        let record = &result.history[0];
        assert_eq!(record.verification, StepVerification::Unverifiable);
        let target = record.aim_missed.expect("the miss survives to the record");
        assert!(
            target.overlaps(&crate::Rect::new(10, 10, 1, 1)),
            "the box is where the click aimed: {target:?}"
        );
        assert!(
            !target.overlaps(&crate::Rect::new(150, 150, 32, 32)),
            "and not where the change was: {target:?}"
        );
    }

    /// A batch is one look and several actions.
    ///
    /// The cost this removes is the settle-and-capture after each action: on a
    /// form, `click → type → Tab → type` would otherwise be four looks. The
    /// assertion is on the adapter's capture count, because "the run
    /// finished and the history is right" passes with the batching removed
    /// entirely — the same actions would simply have cost four times as much.
    #[cfg(feature = "vision")]
    #[tokio::test]
    async fn a_batch_looks_once_even_when_it_acts_several_times() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// Captures count themselves; actions remember their order.
        struct CountingDesktop {
            captures: AtomicUsize,
            actions: std::sync::Mutex<Vec<String>>,
            /// Every capture and dispatch, in the order they happened.
            sequence: std::sync::Mutex<Vec<String>>,
        }

        #[async_trait::async_trait]
        impl crate::ComputerAdapter for CountingDesktop {
            async fn screenshot(&self, _region: Option<crate::Rect>) -> crate::Result<Screenshot> {
                use base64::Engine as _;
                self.captures.fetch_add(1, Ordering::SeqCst);
                self.sequence.lock().unwrap().push("capture".to_string());
                let img = image::RgbImage::new(64, 64);
                let mut buf = std::io::Cursor::new(Vec::new());
                image::DynamicImage::ImageRgb8(img)
                    .write_to(&mut buf, image::ImageFormat::Png)
                    .expect("a PNG");
                Ok(Screenshot::new(
                    base64::engine::general_purpose::STANDARD.encode(buf.into_inner()),
                    64,
                    64,
                ))
            }

            async fn read_ui_tree(
                &self,
                _app: Option<&str>,
            ) -> crate::Result<Vec<crate::UiElement>> {
                Ok(Vec::new())
            }

            async fn execute(&self, action: DesktopAction) -> crate::Result<ActionResult> {
                let name = crate::describe::describe_action(&action);
                self.actions.lock().unwrap().push(name.clone());
                self.sequence.lock().unwrap().push(name);
                Ok(ActionResult::success("done"))
            }

            async fn wait_for(
                &self,
                _condition: crate::WaitCondition,
                _timeout: std::time::Duration,
            ) -> crate::Result<bool> {
                Ok(true)
            }

            async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
                Ok(crate::DisplayGeometry::new(vec![
                    crate::DisplayInfo::new(0, 0, 64, 64).primary()
                ]))
            }
        }

        let adapter = Arc::new(CountingDesktop {
            captures: AtomicUsize::new(0),
            actions: std::sync::Mutex::new(Vec::new()),
            sequence: std::sync::Mutex::new(Vec::new()),
        });
        let loop_ = ComputerUseLoop::new(adapter.clone()).with_config(LoopConfig {
            max_steps: 5,
            ..LoopConfig::default()
        });

        let asked = Arc::new(AtomicUsize::new(0));
        let asked_in_loop = asked.clone();
        let result = loop_
            .run("fill the form", move |state| {
                asked_in_loop.fetch_add(1, Ordering::SeqCst);
                let first = state.history.is_empty();
                async move {
                    if !first {
                        return Ok(LoopDecision::Done { message: "filled".to_string() });
                    }
                    Ok(LoopDecision::Batch(vec![
                        DesktopAction::Click {
                            target: crate::types::ClickTarget::Coordinate(
                                crate::types::Point::new(5, 5),
                            ),
                            button: crate::types::MouseButton::Left,
                        },
                        DesktopAction::Type {
                            text: "Ada".to_string(),
                            target: None,
                            replace: false,
                            interval_ms: None,
                        },
                        DesktopAction::KeyPress { keys: vec!["tab".to_string()] },
                        DesktopAction::Type {
                            text: "Lovelace".to_string(),
                            target: None,
                            replace: false,
                            interval_ms: None,
                        },
                    ]))
                }
            })
            .await
            .expect("a run");

        assert_eq!(asked.load(Ordering::SeqCst), 2, "one look for the batch, one to finish");
        assert_eq!(result.history.len(), 4, "every action is its own step record");
        assert_eq!(
            adapter.actions.lock().unwrap().len(),
            4,
            "and every action was dispatched, in order"
        );

        // Where the captures happen is the point. The last action's
        // observation legitimately settles (that costs several polls), so a
        // raw count would pass or fail for reasons that have nothing to do
        // with batching. What must not happen is a capture *between* the
        // batch's actions: the first three dispatches have to be adjacent in
        // the sequence.
        let sequence = adapter.sequence.lock().unwrap().clone();
        let dispatches: Vec<usize> = sequence
            .iter()
            .enumerate()
            .filter(|(_, event)| event.as_str() != "capture")
            .map(|(index, _)| index)
            .collect();
        assert_eq!(dispatches.len(), 4, "four actions were dispatched: {sequence:?}");
        for window in dispatches[..3].windows(2) {
            let between = &sequence[window[0] + 1..window[1]];
            assert!(
                between.is_empty(),
                "a batched action captured before the next one ran: {sequence:?}"
            );
        }
    }

    /// Only the batch's last action is observed, so only it can be verified
    /// against a diff. The earlier ones stay `Unverifiable` rather than
    /// claiming a reading nobody took.
    #[cfg(feature = "vision")]
    #[tokio::test]
    async fn a_batch_observes_only_its_last_action() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct PaintsOnClick {
            clicked: AtomicBool,
        }

        #[async_trait::async_trait]
        impl crate::ComputerAdapter for PaintsOnClick {
            async fn screenshot(&self, _region: Option<crate::Rect>) -> crate::Result<Screenshot> {
                use base64::Engine as _;
                let painted = self.clicked.load(Ordering::SeqCst);
                let mut img = image::RgbImage::new(64, 64);
                if painted {
                    // A full 32×32 block: the diff averages blocks and only
                    // counts one at three-channel distance > 30, so a
                    // half-painted block is a change the diff cannot see.
                    for y in 0..32 {
                        for x in 0..32 {
                            img.put_pixel(x, y, image::Rgb([255, 0, 0]));
                        }
                    }
                }
                let mut buf = std::io::Cursor::new(Vec::new());
                image::DynamicImage::ImageRgb8(img)
                    .write_to(&mut buf, image::ImageFormat::Png)
                    .expect("a PNG");
                Ok(Screenshot::new(
                    base64::engine::general_purpose::STANDARD.encode(buf.into_inner()),
                    64,
                    64,
                ))
            }

            async fn read_ui_tree(
                &self,
                _app: Option<&str>,
            ) -> crate::Result<Vec<crate::UiElement>> {
                Ok(Vec::new())
            }

            async fn execute(&self, action: DesktopAction) -> crate::Result<ActionResult> {
                // Only the click paints: the type is dispatched first, and a
                // paint there would already be in the last action's baseline.
                if matches!(action, DesktopAction::Click { .. }) {
                    self.clicked.store(true, Ordering::SeqCst);
                }
                Ok(ActionResult::success("done"))
            }

            async fn wait_for(
                &self,
                _condition: crate::WaitCondition,
                _timeout: std::time::Duration,
            ) -> crate::Result<bool> {
                Ok(true)
            }

            async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
                Ok(crate::DisplayGeometry::new(vec![
                    crate::DisplayInfo::new(0, 0, 64, 64).primary()
                ]))
            }
        }

        let loop_ = ComputerUseLoop::new(Arc::new(PaintsOnClick {
            clicked: AtomicBool::new(false),
        }))
        .with_config(LoopConfig {
            max_steps: 4,
            ..LoopConfig::default()
        });

        let result = loop_
            .run("click and confirm", move |state| async move {
                if !state.history.is_empty() {
                    return Ok(LoopDecision::Done { message: "done".to_string() });
                }
                Ok(LoopDecision::Batch(vec![
                    DesktopAction::Type {
                        text: "ok".to_string(),
                        target: None,
                        replace: false,
                        interval_ms: None,
                    },
                    DesktopAction::Click {
                        target: crate::types::ClickTarget::Coordinate(crate::types::Point::new(
                            4, 4,
                        )),
                        button: crate::types::MouseButton::Left,
                    },
                ]))
            })
            .await
            .expect("a run");

        assert_eq!(result.history.len(), 2);
        assert_eq!(
            result.history[0].verification,
            StepVerification::Unverifiable,
            "the batched click was not looked at"
        );
        assert_eq!(
            result.history[1].verification,
            StepVerification::Verified,
            "the last action is observed, and the screen did change under it"
        );
    }

    /// The allowlist reaches the session the loop actually dispatches
    /// through — installing the handle on the builder is not enough if the
    /// rebuilt step engine kept the old one.
    #[test]
    fn a_loop_hands_its_allowlist_to_the_session_it_dispatches_through() {
        let adapter = Arc::new(crate::headless::HeadlessComputerAdapter::new());
        let allow = crate::app_scope::AppAllowlist::new(vec!["Safari".to_string()]);
        let loop_ = ComputerUseLoop::new(adapter)
            .with_allow_apps(allow.clone())
            // A later rebuild (a setting changed) must carry it forward.
            .with_auto_rollback_threshold(2);

        assert!(loop_
            .session
            .config()
            .allow_apps
            .refusal(Some("1Password"))
            .is_some());
        assert_eq!(loop_.session.config().allow_apps.refusal(Some("Safari")), None);
        // Same handle, so a config edit reaches a running loop.
        allow.replace(vec!["Finder".to_string()]);
        assert_eq!(loop_.session.config().allow_apps.refusal(Some("Finder")), None);
    }

    /// A refused action ends the batch, exactly as a failed one does.
    ///
    /// A refusal is recorded as `Unverifiable` on purpose — nothing was
    /// delivered, so nothing failed, and three refusals in a row must not roll
    /// back work that may be fine. But the *batch* has to stop on one anyway:
    /// everything after it was planned on the screen the refused action was
    /// supposed to produce, and running it would act on a screen that did not
    /// come to pass. The two facts are separate, and keying the break on
    /// `last_verified == Some(false)` conflates them — a refused click leaves
    /// `None`, so the rest of the batch used to run.
    #[cfg(feature = "vision")]
    #[tokio::test]
    async fn a_refused_action_ends_the_batch() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// Refuses every click the way the ladder refuses a stale element;
        /// counts what it dispatched.
        struct RefusingClicks {
            dispatched: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl crate::ComputerAdapter for RefusingClicks {
            async fn screenshot(&self, _region: Option<crate::Rect>) -> crate::Result<Screenshot> {
                use base64::Engine as _;
                let img = image::RgbImage::new(64, 64);
                let mut buf = std::io::Cursor::new(Vec::new());
                image::DynamicImage::ImageRgb8(img)
                    .write_to(&mut buf, image::ImageFormat::Png)
                    .expect("a PNG");
                Ok(Screenshot::new(
                    base64::engine::general_purpose::STANDARD.encode(buf.into_inner()),
                    64,
                    64,
                ))
            }

            async fn read_ui_tree(
                &self,
                _app: Option<&str>,
            ) -> crate::Result<Vec<crate::UiElement>> {
                Ok(Vec::new())
            }

            async fn execute(&self, action: DesktopAction) -> crate::Result<ActionResult> {
                self.dispatched.fetch_add(1, Ordering::SeqCst);
                // The ladder's terminal case: nothing delivered, and the
                // caller must change the request rather than retry.
                if matches!(action, DesktopAction::Click { .. }) {
                    return Err(crate::ComputerError::StaleElement(
                        "e1 no longer exists".to_string(),
                    ));
                }
                Ok(ActionResult::success("done"))
            }

            async fn wait_for(
                &self,
                _condition: crate::WaitCondition,
                _timeout: std::time::Duration,
            ) -> crate::Result<bool> {
                Ok(true)
            }

            async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
                Ok(crate::DisplayGeometry::new(vec![
                    crate::DisplayInfo::new(0, 0, 64, 64).primary()
                ]))
            }
        }

        let adapter = Arc::new(RefusingClicks {
            dispatched: AtomicUsize::new(0),
        });
        let loop_ = ComputerUseLoop::new(adapter.clone()).with_config(LoopConfig {
            max_steps: 3,
            ..LoopConfig::default()
        });

        let result = loop_
            .run("click, then type", move |state| async move {
                if !state.history.is_empty() {
                    return Ok(LoopDecision::Done { message: "done".to_string() });
                }
                Ok(LoopDecision::Batch(vec![
                    DesktopAction::Click {
                        target: crate::types::ClickTarget::Coordinate(crate::types::Point::new(
                            4, 4,
                        )),
                        button: crate::types::MouseButton::Left,
                    },
                    DesktopAction::Type {
                        text: "abc".to_string(),
                        target: None,
                        replace: false,
                        interval_ms: None,
                    },
                ]))
            })
            .await
            .expect("a run");

        assert_eq!(
            result.history.len(),
            2,
            "the refused click and the not_run type are both recorded"
        );
        assert_eq!(
            adapter.dispatched.load(Ordering::SeqCst),
            1,
            "the type after the refused click was not dispatched"
        );
        let record = &result.history[0];
        assert!(record.result.message.contains("refused"), "{:?}", record.result.message);
        assert_eq!(
            record.verification,
            StepVerification::Unverifiable,
            "a refusal is not a verification failure"
        );
        assert!(result.history[1].result.message.contains("not_run"));
        assert_eq!(
            result.history[1]
                .result
                .data
                .as_ref()
                .and_then(|d| d["not_run"].as_bool()),
            Some(true)
        );
        assert_eq!(
            result.batch_stop(),
            Some(BatchStop {
                index: 0,
                reason: "refused".to_string(),
                not_run: 1,
            })
        );
    }

    /// A minimal adapter that counts dispatches and captures, for tests about
    /// what the loop does around the step rather than the step itself.
    struct ProbeAdapter {
        dispatched: std::sync::atomic::AtomicUsize,
        captures: std::sync::atomic::AtomicUsize,
    }

    impl ProbeAdapter {
        fn new() -> Self {
            Self {
                dispatched: std::sync::atomic::AtomicUsize::new(0),
                captures: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::ComputerAdapter for ProbeAdapter {
        async fn screenshot(&self, _region: Option<crate::Rect>) -> crate::Result<Screenshot> {
            self.captures
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Screenshot::test_frame("probe"))
        }

        async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<crate::UiElement>> {
            Ok(Vec::new())
        }

        async fn execute(&self, _action: DesktopAction) -> crate::Result<ActionResult> {
            self.dispatched
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ActionResult::success("ok"))
        }

        async fn wait_for(
            &self,
            _condition: crate::WaitCondition,
            _timeout: std::time::Duration,
        ) -> crate::Result<bool> {
            Ok(true)
        }
    }

    /// A mid-run steer is drained before the next decision and handed to it.
    #[tokio::test]
    async fn a_steer_reaches_the_next_decision() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let adapter = Arc::new(ProbeAdapter::new());
        let ctrl = crate::control::ExecutionController::new();
        let loop_ = ComputerUseLoop::new(adapter.clone()).with_execution_controller(ctrl.clone());
        let seen = Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen_in = seen.clone();
        let calls_in = calls.clone();
        let ctrl_in = ctrl.clone();

        let result = loop_
            .run("do the thing", move |state| {
                seen_in.lock().unwrap().push(state.steers.clone());
                let n = calls_in.fetch_add(1, Ordering::SeqCst);
                let ctrl = ctrl_in.clone();
                async move {
                    match n {
                        0 => {
                            ctrl.steer("use the export button");
                            Ok(LoopDecision::Action(DesktopAction::Screenshot { region: None }))
                        }
                        _ => Ok(LoopDecision::Done { message: "done".to_string() }),
                    }
                }
            })
            .await
            .expect("a run");

        assert!(result.success);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "the loop decided twice: {seen:?}");
        assert!(seen[0].is_empty());
        assert_eq!(seen[1], vec!["use the export button".to_string()]);
        assert_eq!(
            adapter.dispatched.load(Ordering::SeqCst),
            0,
            "a screenshot request is not dispatched"
        );
    }

    /// A cancel that arrives while the decision is still being formed stops
    /// the loop without dispatching the in-flight answer.
    #[tokio::test]
    async fn cancel_during_a_pending_decision_dispatches_nothing() {
        use std::sync::atomic::Ordering;

        let adapter = Arc::new(ProbeAdapter::new());
        let ctrl = crate::control::ExecutionController::new();
        let loop_ = ComputerUseLoop::new(adapter.clone()).with_execution_controller(ctrl.clone());
        let ctrl_in = ctrl.clone();

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            loop_.run("click something", move |_state| {
                let ctrl = ctrl_in.clone();
                async move {
                    ctrl.cancel().await;
                    std::future::pending::<Result<LoopDecision>>().await
                }
            }),
        )
        .await
        .expect("cancel resolves the pending decision")
        .expect("a result");

        assert!(!result.success);
        assert!(result.message.contains("cancelled"), "{}", result.message);
        assert_eq!(adapter.dispatched.load(Ordering::SeqCst), 0);
    }

    /// A cancel that lands between the decision and dispatch still refuses
    /// the dispatch: the gate checks again before every action.
    #[tokio::test]
    async fn a_cancel_before_dispatch_stops_the_action() {
        use std::sync::atomic::Ordering;

        let adapter = Arc::new(ProbeAdapter::new());
        let ctrl = crate::control::ExecutionController::new();
        let loop_ = ComputerUseLoop::new(adapter.clone()).with_execution_controller(ctrl.clone());
        let ctrl_in = ctrl.clone();

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            loop_.run("click something", move |_state| {
                let ctrl = ctrl_in.clone();
                async move {
                    ctrl.cancel().await;
                    Ok(LoopDecision::Action(DesktopAction::Click {
                        target: crate::ClickTarget::Coordinate(crate::Point::new(5, 5)),
                        button: crate::MouseButton::Left,
                    }))
                }
            }),
        )
        .await
        .expect("cancel is honoured")
        .expect("a result");

        assert!(!result.success);
        assert!(result.message.contains("cancelled"), "{}", result.message);
        assert_eq!(adapter.dispatched.load(Ordering::SeqCst), 0);
    }

    /// A real screen change while the model is deciding discards that answer
    /// and asks again against the new frame; the old answer is never acted on.
    #[tokio::test]
    async fn a_changing_screen_discards_a_stale_decision() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let adapter = Arc::new(ProbeAdapter::new());
        let hub = Arc::new(PerceptionHub::new(PerceptionConfig::default()));
        let loop_ = ComputerUseLoop::new(adapter.clone()).with_perception_hub(hub.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in = calls.clone();
        let hub_in = hub.clone();

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            loop_.run("click something", move |_state| {
                let n = calls_in.fetch_add(1, Ordering::SeqCst);
                let hub = hub_in.clone();
                async move {
                    if n == 0 {
                        hub.publish_screenshot(Screenshot::test_frame("before"));
                        hub.publish_screenshot(Screenshot::test_frame("after"));
                        // Stay pending: the only way out is the screen-change
                        // branch of the decision wait.
                        std::future::pending::<Result<LoopDecision>>().await
                    } else {
                        Ok(LoopDecision::Done {
                            message: "re-decided".to_string(),
                        })
                    }
                }
            }),
        )
        .await
        .expect("the stale decision was discarded, not awaited forever")
        .expect("a result");

        assert!(result.success, "{}", result.message);
        assert_eq!(result.message, "re-decided");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "one discarded, one used");
        assert_eq!(adapter.dispatched.load(Ordering::SeqCst), 0);
    }

    /// A fresh frame from the hub is the decision's picture: the loop does
    /// not take a second capture when the stream already has one.
    #[tokio::test]
    async fn a_fresh_hub_frame_replaces_the_perceive_capture() {
        use std::sync::atomic::Ordering;

        let adapter = Arc::new(ProbeAdapter::new());
        let hub = Arc::new(PerceptionHub::new(PerceptionConfig::default()));
        let expected = Screenshot::test_frame("hub-frame");
        hub.publish_screenshot(expected.clone());
        let loop_ = ComputerUseLoop::new(adapter.clone()).with_perception_hub(hub);
        let seen = Arc::new(std::sync::Mutex::new(None));
        let seen_in = seen.clone();

        let result = loop_
            .run("look", move |state| {
                if seen_in.lock().unwrap().is_none() {
                    *seen_in.lock().unwrap() = Some(state.screenshot.base64.clone());
                }
                async { Ok(LoopDecision::Done { message: "done".to_string() }) }
            })
            .await
            .expect("a run");

        assert!(result.success);
        assert_eq!(
            adapter.captures.load(Ordering::SeqCst),
            0,
            "the fresh hub frame was used instead of a new capture"
        );
        assert_eq!(
            seen.lock().unwrap().as_deref(),
            Some(expected.base64.as_str()),
            "the decision saw the hub's frame"
        );
    }

    /// An intermediate batch action that returns an `ActionResult` with
    /// `success: false` must end the batch: later actions were planned on a
    /// state it was supposed to produce.
    #[tokio::test]
    async fn a_batch_stops_after_an_intermediate_error_result() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FailsFirstAction {
            executed: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl crate::ComputerAdapter for FailsFirstAction {
            async fn screenshot(&self, _region: Option<crate::Rect>) -> crate::Result<Screenshot> {
                Ok(Screenshot::test_frame("fails-first"))
            }

            async fn read_ui_tree(
                &self,
                _app: Option<&str>,
            ) -> crate::Result<Vec<crate::UiElement>> {
                Ok(Vec::new())
            }

            async fn execute(&self, _action: DesktopAction) -> crate::Result<ActionResult> {
                self.executed.fetch_add(1, Ordering::SeqCst);
                Ok(ActionResult::error("the adapter rejected this action"))
            }

            async fn wait_for(
                &self,
                _condition: crate::WaitCondition,
                _timeout: std::time::Duration,
            ) -> crate::Result<bool> {
                Ok(true)
            }

            async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
                Ok(crate::DisplayGeometry::new(vec![
                    crate::DisplayInfo::new(0, 0, 64, 64).primary()
                ]))
            }
        }

        let adapter = Arc::new(FailsFirstAction { executed: AtomicUsize::new(0) });
        let loop_ = ComputerUseLoop::new(adapter.clone()).with_config(LoopConfig {
            max_steps: 3,
            ..LoopConfig::default()
        });

        let result = loop_
            .run("type into the form", move |state| async move {
                if !state.history.is_empty() {
                    return Ok(LoopDecision::Done { message: "stopped".to_string() });
                }
                Ok(LoopDecision::Batch(vec![
                    DesktopAction::Type {
                        text: "first".to_string(),
                        target: None,
                        replace: false,
                        interval_ms: None,
                    },
                    DesktopAction::Type {
                        text: "second".to_string(),
                        target: None,
                        replace: false,
                        interval_ms: None,
                    },
                ]))
            })
            .await
            .expect("a run");

        assert_eq!(
            result.history.len(),
            2,
            "the stopping action and the not_run tail are both recorded"
        );
        assert_eq!(adapter.executed.load(Ordering::SeqCst), 1);
        assert!(!result.history[0].result.success);
        assert!(result.history[1].result.message.contains("not_run"));
        assert_eq!(
            result.history[1]
                .result
                .data
                .as_ref()
                .and_then(|d| d["not_run"].as_bool()),
            Some(true)
        );
        assert_eq!(result.batch_stop().map(|stop| stop.index), Some(0));
    }

    /// A failed step's reflection must survive past StepOutcome into the
    /// StepRecord that run traces/checkpoints/handoff read.
    #[tokio::test]
    async fn a_failed_step_keeps_its_reflection_on_the_record() {
        let adapter = Arc::new(ProbeAdapter::new());
        let loop_ = ComputerUseLoop::new(adapter).with_config(LoopConfig {
            max_steps: 2,
            settle_delay_ms: 0,
            ..LoopConfig::default()
        });
        let result = loop_
            .run("click the thing", move |state| async move {
                if !state.history.is_empty() {
                    return Ok(LoopDecision::Done { message: "done".to_string() });
                }
                Ok(LoopDecision::Action(DesktopAction::Click {
                    target: crate::ClickTarget::Coordinate(crate::Point::new(5, 5)),
                    button: crate::MouseButton::Left,
                }))
            })
            .await
            .expect("a run");
        let record = &result.history[0];
        assert_eq!(record.verification, StepVerification::Failed);
        assert!(
            record.result.message.contains("[failure]"),
            "reflection must be kept on the recorded result: {}",
            record.result.message
        );
    }

    struct LoopProbeState {
        binding: Option<crate::types::ObservationBinding>,
        verdicts: std::collections::VecDeque<crate::types::PreflightVerdict>,
        requests: Vec<crate::types::PreflightRequest>,
        executed: Vec<DesktopAction>,
        results: std::collections::VecDeque<ActionResult>,
        input_ready: bool,
        cleanup: crate::types::CleanupState,
        cleanup_succeeds: bool,
        cleanup_calls: usize,
    }

    struct LoopProbeAdapter {
        state: std::sync::Mutex<LoopProbeState>,
    }

    impl LoopProbeAdapter {
        fn new() -> Self {
            Self {
                state: std::sync::Mutex::new(LoopProbeState {
                    binding: None,
                    verdicts: std::collections::VecDeque::new(),
                    requests: Vec::new(),
                    executed: Vec::new(),
                    results: std::collections::VecDeque::new(),
                    input_ready: true,
                    cleanup: crate::types::CleanupState::NotNeeded,
                    cleanup_succeeds: false,
                    cleanup_calls: 0,
                }),
            }
        }

        fn with_binding(mut self, binding: crate::types::ObservationBinding) -> Self {
            self.state.get_mut().expect("loop probe state").binding = Some(binding);
            self
        }

        fn push_verdict(&self, verdict: crate::types::PreflightVerdict) {
            self.state
                .lock()
                .expect("loop probe state")
                .verdicts
                .push_back(verdict);
        }

        fn push_result(&self, result: ActionResult) {
            self.state
                .lock()
                .expect("loop probe state")
                .results
                .push_back(result);
        }

        fn set_pending_input(
            &self,
            input_ready: bool,
            cleanup: crate::types::CleanupState,
            cleanup_succeeds: bool,
        ) {
            let mut state = self.state.lock().expect("loop probe state");
            state.input_ready = input_ready;
            state.cleanup = cleanup;
            state.cleanup_succeeds = cleanup_succeeds;
        }

        fn requests(&self) -> Vec<crate::types::PreflightRequest> {
            self.state
                .lock()
                .expect("loop probe state")
                .requests
                .clone()
        }

        fn executed(&self) -> Vec<DesktopAction> {
            self.state
                .lock()
                .expect("loop probe state")
                .executed
                .clone()
        }

        fn cleanup_calls(&self) -> usize {
            self.state.lock().expect("loop probe state").cleanup_calls
        }
    }

    #[async_trait::async_trait]
    impl crate::ComputerAdapter for LoopProbeAdapter {
        async fn screenshot(&self, _region: Option<crate::Rect>) -> crate::Result<Screenshot> {
            Ok(Screenshot::test_frame("loop-probe"))
        }

        async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<crate::UiElement>> {
            Ok(Vec::new())
        }

        async fn execute(&self, action: DesktopAction) -> crate::Result<ActionResult> {
            let mut state = self.state.lock().expect("loop probe state");
            state.executed.push(action);
            Ok(state
                .results
                .pop_front()
                .unwrap_or_else(|| ActionResult::success("loop probe executed")))
        }

        async fn wait_for(
            &self,
            _condition: crate::WaitCondition,
            _timeout: std::time::Duration,
        ) -> crate::Result<bool> {
            Ok(true)
        }

        fn observation_binding(&self) -> Option<crate::types::ObservationBinding> {
            self.state.lock().expect("loop probe state").binding.clone()
        }

        async fn preflight(
            &self,
            request: &crate::types::PreflightRequest,
        ) -> crate::Result<crate::types::PreflightVerdict> {
            let mut state = self.state.lock().expect("loop probe state");
            state.requests.push(request.clone());
            Ok(state
                .verdicts
                .pop_front()
                .unwrap_or(crate::types::PreflightVerdict::Proceed))
        }

        async fn cleanup_input(
            &self,
            _binding: Option<&crate::types::ObservationBinding>,
        ) -> crate::Result<crate::types::CleanupState> {
            let mut state = self.state.lock().expect("loop probe state");
            state.cleanup_calls += 1;
            if state.cleanup_succeeds {
                state.cleanup = crate::types::CleanupState::Completed;
                state.input_ready = true;
                Ok(state.cleanup)
            } else {
                state.cleanup = crate::types::CleanupState::Failed;
                state.input_ready = false;
                Err(crate::ComputerError::ToolFailed("held input cleanup failed".to_string()))
            }
        }

        fn input_ready(&self) -> bool {
            self.state.lock().expect("loop probe state").input_ready
        }

        fn cleanup_state(&self) -> crate::types::CleanupState {
            self.state.lock().expect("loop probe state").cleanup
        }

        async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
            Ok(crate::DisplayGeometry::new(vec![
                crate::DisplayInfo::new(0, 0, 1280, 720).primary()
            ]))
        }
    }

    fn batch_click(x: i32, y: i32) -> DesktopAction {
        DesktopAction::Click {
            target: crate::ClickTarget::Coordinate(crate::Point::new(x, y)),
            button: crate::MouseButton::Left,
        }
    }

    fn blind_type(text: &str) -> DesktopAction {
        DesktopAction::Type {
            text: text.to_string(),
            target: None,
            replace: false,
            interval_ms: None,
        }
    }

    fn deterministic_loop(adapter: Arc<dyn ComputerAdapter>) -> ComputerUseLoop {
        let mut loop_ = ComputerUseLoop::new(adapter).with_config(LoopConfig {
            verify_after_each: false,
            settle_delay_ms: 0,
            ..LoopConfig::default()
        });
        loop_.session_config.settle = crate::session::SettleConfig {
            initial_delay_ms: 0,
            poll_interval_ms: 0,
            max_rounds: 1,
            stable_threshold: 0.5,
            min_window_ms: 0,
        };
        loop_.session_config.conversation_id = "conv-loop".to_string();
        loop_.rebuild_session();
        loop_
    }

    #[tokio::test]
    async fn batch_refusal_at_first_action_marks_tail_not_run_without_dispatch() {
        let adapter = Arc::new(LoopProbeAdapter::new().with_binding(
            crate::types::ObservationBinding::new("windows-uia").with_observation_seq(1),
        ));
        adapter.push_verdict(crate::types::PreflightVerdict::Refused(
            crate::types::PreflightRefusal::new(
                crate::types::PreflightRefusalCode::FocusChanged,
                "another window took focus",
            ),
        ));
        let loop_ = deterministic_loop(adapter.clone());
        let actions = vec![
            batch_click(10, 10),
            blind_type("first"),
            batch_click(20, 20),
        ];
        let mut calls = 0usize;
        let result = loop_
            .run("batch of three", |_state| {
                calls += 1;
                let decision = if calls == 1 {
                    LoopDecision::Batch(actions.clone())
                } else {
                    LoopDecision::Done {
                        message: "batch stopped".to_string(),
                    }
                };
                async move { Ok(decision) }
            })
            .await
            .expect("loop result");

        assert_eq!(adapter.requests().len(), 1, "admission refused at once");
        assert!(adapter.executed().is_empty(), "no action was dispatched");
        assert_eq!(result.history.len(), 3);
        let first = &result.history[0];
        assert!(!first.result.success);
        assert!(first.result.message.starts_with("refused: focus_changed:"));
        let data = first.result.data.as_ref().expect("refusal data");
        assert_eq!(data["refusal_code"], "focus_changed");
        assert_eq!(data["refusal_requires_reobserve"], true);
        assert_eq!(data["preflight"]["verdict"], "refuse");
        assert_eq!(data["preflight"]["batch_index"], 0);
        assert_eq!(data["preflight"]["batch_lane"], "desktop-input");
        assert_eq!(data["preflight"]["batch_observation_epoch"], 1);
        assert_eq!(data["preflight"]["observation_epoch"], 1);
        let evidence = first.result.evidence.as_ref().expect("refusal evidence");
        assert_eq!(evidence.effect, crate::ActionEffect::Refused);
        assert_eq!(evidence.delivery, crate::types::DeliveryDisposition::NotDelivered);
        assert_eq!(evidence.retry, crate::types::RetryDisposition::Safe);
        assert_eq!(evidence.dispatched, Some(false));
        assert_eq!(
            evidence.preflight_refusal.as_ref().map(|r| r.code.as_str()),
            Some(crate::types::PreflightRefusalCode::FocusChanged.as_str())
        );
        for (offset, record) in result.history[1..].iter().enumerate() {
            assert!(!record.result.success);
            assert!(record.result.message.starts_with("not_run:"));
            assert_eq!(record.verification, StepVerification::Unverifiable);
            let data = record.result.data.as_ref().expect("not_run data");
            assert_eq!(data["not_run"], true);
            assert_eq!(data["action_index"], offset + 1);
            assert_eq!(data["batch_stopped_at"], 0);
            assert_eq!(data["stopped_reason"], "refused");
        }
        assert_eq!(
            result.batch_stop(),
            Some(BatchStop {
                index: 0,
                reason: "refused".to_string(),
                not_run: 2,
            })
        );
        assert!(loop_.session.batch_admission().await.is_none());
    }

    #[tokio::test]
    async fn batch_refusal_at_second_action_keeps_first_dispatch_and_marks_tail() {
        let adapter = Arc::new(LoopProbeAdapter::new().with_binding(
            crate::types::ObservationBinding::new("windows-uia").with_observation_seq(2),
        ));
        adapter.push_verdict(crate::types::PreflightVerdict::Proceed);
        adapter.push_verdict(crate::types::PreflightVerdict::Refused(
            crate::types::PreflightRefusal::new(
                crate::types::PreflightRefusalCode::FocusChanged,
                "other window focused",
            ),
        ));
        let loop_ = deterministic_loop(adapter.clone());
        let first_action = batch_click(10, 10);
        let actions = vec![
            first_action.clone(),
            batch_click(20, 20),
            blind_type("never"),
        ];
        let mut calls = 0usize;
        let result = loop_
            .run("second action refused", |_state| {
                calls += 1;
                let decision = if calls == 1 {
                    LoopDecision::Batch(actions.clone())
                } else {
                    LoopDecision::Done {
                        message: "batch stopped".to_string(),
                    }
                };
                async move { Ok(decision) }
            })
            .await
            .expect("loop result");

        assert_eq!(adapter.requests().len(), 2, "admission preflighted the prefix before refusing");
        assert_eq!(adapter.executed(), vec![first_action]);
        assert_eq!(result.history.len(), 3);

        let first = &result.history[0];
        assert!(first.result.success);
        let first_data = first.result.data.as_ref().expect("first preflight data");
        assert_eq!(first_data["preflight"]["verdict"], "proceed");
        assert_eq!(first_data["preflight"]["batch_index"], 0);
        assert_eq!(first_data["preflight"]["batch_lane"], "desktop-input");
        assert_eq!(first_data["preflight"]["batch_observation_epoch"], 1);

        let second = &result.history[1];
        assert!(!second.result.success);
        assert!(second.result.message.starts_with("refused: focus_changed:"));
        let second_data = second.result.data.as_ref().expect("refusal data");
        assert_eq!(second_data["refusal_code"], "focus_changed");
        assert_eq!(second_data["preflight"]["verdict"], "refuse");
        assert_eq!(second_data["preflight"]["batch_index"], 1);
        assert_eq!(second_data["batch_stop"]["index"], 1);
        assert_eq!(second_data["batch_stop"]["reason"], "refused");
        assert_eq!(second_data["batch_stop"]["not_run"], 1);
        let evidence = second.result.evidence.as_ref().expect("refusal evidence");
        assert_eq!(evidence.effect, crate::ActionEffect::Refused);
        assert_eq!(evidence.delivery, crate::types::DeliveryDisposition::NotDelivered);
        assert_eq!(evidence.retry, crate::types::RetryDisposition::Safe);
        assert_eq!(evidence.dispatched, Some(false));

        let tail = &result.history[2];
        assert!(!tail.result.success);
        assert!(tail.result.message.contains("not_run"));
        let tail_data = tail.result.data.as_ref().expect("not_run data");
        assert_eq!(tail_data["action_index"], 2);
        assert_eq!(tail_data["batch_stopped_at"], 1);
        assert_eq!(tail_data["stopped_reason"], "refused");
        assert_eq!(
            result.batch_stop(),
            Some(BatchStop {
                index: 1,
                reason: "refused".to_string(),
                not_run: 1,
            })
        );
    }

    #[tokio::test]
    async fn uncertain_dispatch_stops_batch_without_replay_and_unsafe_retry() {
        let adapter = Arc::new(LoopProbeAdapter::new());
        let mut uncertain = ActionResult::error("dispatch outcome unknown");
        uncertain.evidence = Some(
            crate::types::ActionEvidence::new(
                crate::types::Rung::Pixel,
                crate::types::ActionEffect::Unverifiable,
            )
            .with_delivery(crate::types::DeliveryDisposition::DeliveryUncertain)
            .with_dispatched(true)
            .with_mutation_may_have_occurred(true)
            .with_accepted_prefix(crate::types::AcceptedInputPrefix::new(4, 2)),
        );
        adapter.push_result(uncertain);
        let loop_ = deterministic_loop(adapter.clone());
        let first_action = batch_click(30, 30);
        let actions = vec![first_action.clone(), blind_type("not replayed")];
        let mut calls = 0usize;
        let result = loop_
            .run("uncertain dispatch", |_state| {
                calls += 1;
                let decision = if calls == 1 {
                    LoopDecision::Batch(actions.clone())
                } else {
                    LoopDecision::Done {
                        message: "uncertain recorded".to_string(),
                    }
                };
                async move { Ok(decision) }
            })
            .await
            .expect("loop result");

        assert_eq!(adapter.requests().len(), 2, "whole prefix preflighted at admission");
        assert_eq!(adapter.executed(), vec![first_action], "no replay after uncertain dispatch");
        assert_eq!(result.history.len(), 2);
        let first = &result.history[0];
        assert!(!first.result.success);
        assert_eq!(first.result.message, "dispatch outcome unknown");
        let evidence = first.result.evidence.as_ref().expect("evidence");
        assert_eq!(evidence.effect, crate::types::ActionEffect::Unverifiable);
        assert_eq!(evidence.delivery, crate::types::DeliveryDisposition::DeliveryUncertain);
        assert_eq!(evidence.retry, crate::types::RetryDisposition::Unsafe);
        assert_eq!(evidence.dispatched, Some(true));
        assert_eq!(evidence.mutation_may_have_occurred, Some(true));
        assert_eq!(evidence.accepted_prefix, Some(crate::types::AcceptedInputPrefix::new(4, 2)));
        assert_eq!(evidence.escalation, Some(crate::types::Escalation::Foreground));
        let first_data = first.result.data.as_ref().expect("batch stop data");
        assert_eq!(first_data["batch_stop"]["index"], 0);
        assert_eq!(first_data["batch_stop"]["reason"], "delivery_uncertain");
        assert_eq!(first_data["batch_stop"]["not_run"], 1);
        assert_eq!(first_data["preflight"]["batch_index"], 0);

        let tail = &result.history[1];
        assert!(!tail.result.success);
        assert!(tail.result.message.starts_with("not_run:"));
        let tail_data = tail.result.data.as_ref().expect("not_run data");
        assert_eq!(tail_data["action_index"], 1);
        assert_eq!(tail_data["batch_stopped_at"], 0);
        assert_eq!(tail_data["stopped_reason"], "delivery_uncertain");
        assert_eq!(
            result.batch_stop(),
            Some(BatchStop {
                index: 0,
                reason: "delivery_uncertain".to_string(),
                not_run: 1,
            })
        );
    }

    #[tokio::test]
    async fn resume_with_pending_input_refuses_before_deciding_and_persists_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(crate::run_store::RunStore::with_dir(dir.path().to_path_buf()));
        let checkpoint = crate::run_store::Checkpoint::new(
            "run-resume",
            "resume pending input",
            &LoopConfig::default(),
        );
        let checkpointer =
            Arc::new(crate::run_store::RunCheckpointer::new(store.clone(), checkpoint));
        let adapter = Arc::new(LoopProbeAdapter::new());
        adapter.set_pending_input(false, crate::types::CleanupState::Pending, false);
        let loop_ = deterministic_loop(adapter.clone()).with_checkpointer(checkpointer);
        let resume = LoopResume {
            start_step: 4,
            observation: Some(
                crate::types::ObservationBinding::new("windows-uia").with_observation_seq(9),
            ),
            observation_epoch: 9,
            input_cleanup: crate::types::CleanupState::Pending,
            held_input_pending: true,
            input_owner: Some(
                crate::platform_tools::target_lock::TargetOwner::local(Some(
                    "conv-loop".to_string(),
                ))
                .with_run("run-resume")
                .with_step(3),
            ),
            run_id: Some("run-resume".to_string()),
            session_id: Some("conv-loop".to_string()),
            ..Default::default()
        };
        let loop_ = loop_.with_resume(resume);
        let decided = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let decided_by_decider = decided.clone();
        let result = loop_
            .run("resume pending input", move |_state| {
                decided_by_decider.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    Ok(LoopDecision::Done {
                        message: "must not be called".to_string(),
                    })
                }
            })
            .await
            .expect("resume refusal result");

        assert_eq!(decided.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(adapter.cleanup_calls(), 1);
        assert!(adapter.executed().is_empty());
        assert!(adapter.requests().is_empty());
        assert!(!result.success);
        assert!(result.message.contains("Held input is still pending"));
        assert_eq!(result.steps_taken, 4);
        assert!(result.history.is_empty());

        let saved = store.load("run-resume").await.expect("saved checkpoint");
        assert!(saved.observation.is_none(), "old observation is never restored");
        assert_eq!(saved.observation_epoch, 0);
        assert_eq!(saved.input_cleanup, crate::types::CleanupState::Failed);
        assert!(saved.held_input_pending);
        let owner = saved.input_owner.as_ref().expect("pending owner");
        assert_eq!(owner.session_id.as_deref(), Some("conv-loop"));
        assert_eq!(owner.run_id.as_deref(), Some("run-resume"));
        assert_eq!(owner.step_index, Some(0));
        assert_eq!(loop_.session.observation_epoch().await, 0);
        assert!(loop_.session.current_observation().await.is_none());
    }

    #[tokio::test]
    async fn resume_pending_cleanup_success_requires_fresh_observation_and_skips_replay() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(crate::run_store::RunStore::with_dir(dir.path().to_path_buf()));
        let checkpoint = crate::run_store::Checkpoint::new(
            "run-fresh",
            "resume fresh observation",
            &LoopConfig::default(),
        );
        let checkpointer =
            Arc::new(crate::run_store::RunCheckpointer::new(store.clone(), checkpoint));
        let fresh_binding =
            crate::types::ObservationBinding::new("windows-uia").with_observation_seq(3);
        let adapter = Arc::new(LoopProbeAdapter::new().with_binding(fresh_binding.clone()));
        adapter.set_pending_input(false, crate::types::CleanupState::Pending, true);
        let loop_ = deterministic_loop(adapter.clone()).with_checkpointer(checkpointer);
        let prior = StepRecord {
            step: 1,
            action: batch_click(1, 1),
            result: ActionResult::success("previous run step"),
            verification: StepVerification::Verified,
            screenshot_before: None,
            screenshot_after: None,
            snapshots_taken: 0,
            sensitive: false,
            aim_missed: None,
        };
        let resume = LoopResume {
            history: vec![prior],
            start_step: 2,
            observation: Some(
                crate::types::ObservationBinding::new("windows-uia").with_observation_seq(99),
            ),
            observation_epoch: 9,
            input_cleanup: crate::types::CleanupState::Pending,
            held_input_pending: true,
            input_owner: Some(
                crate::platform_tools::target_lock::TargetOwner::local(Some(
                    "conv-loop".to_string(),
                ))
                .with_run("run-fresh")
                .with_step(1),
            ),
            run_id: Some("run-fresh".to_string()),
            session_id: Some("conv-loop".to_string()),
            ..Default::default()
        };
        let loop_ = loop_.with_resume(resume);
        let fresh_action = batch_click(5, 5);
        let mut decisions = 0usize;
        let mut seen: Vec<(usize, usize)> = Vec::new();
        let result = loop_
            .run("resume fresh observation", |state| {
                decisions += 1;
                seen.push((state.step, state.history.len()));
                let decision = if decisions == 1 {
                    LoopDecision::Action(fresh_action.clone())
                } else {
                    LoopDecision::Done {
                        message: "fresh action done".to_string(),
                    }
                };
                async move { Ok(decision) }
            })
            .await
            .expect("loop result");

        assert_eq!(decisions, 2);
        assert_eq!(seen, vec![(2, 1), (3, 2)], "decision saw prior history but not a replay");
        assert_eq!(adapter.cleanup_calls(), 1);
        assert_eq!(
            adapter.executed(),
            vec![fresh_action.clone()],
            "the resumed prior step is never replayed"
        );
        let requests = adapter.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].binding.as_ref(),
            Some(&fresh_binding),
            "the fresh action recorded the fresh observation"
        );
        assert!(result.success);
        assert_eq!(result.steps_taken, 3);
        assert_eq!(result.history.len(), 2);
        assert_eq!(result.history[0].step, 1);
        assert_eq!(result.history[0].result.message, "previous run step");
        assert_eq!(result.history[1].step, 2);
        assert_eq!(result.history[1].action, fresh_action);
        assert!(result.history[1].result.success);
        assert_eq!(
            result.history[1]
                .result
                .data
                .as_ref()
                .and_then(|d| d["preflight"]["observation_epoch"].as_u64()),
            Some(1)
        );

        let saved = store.load("run-fresh").await.expect("saved checkpoint");
        assert_eq!(saved.observation.as_ref(), Some(&fresh_binding));
        assert_eq!(saved.observation_epoch, 1);
        assert_eq!(saved.input_cleanup, crate::types::CleanupState::Completed);
        assert!(!saved.held_input_pending);
        assert!(saved.input_owner.is_none());
        assert_eq!(loop_.session.observation_epoch().await, 1);
        assert_eq!(loop_.session.current_observation().await.as_ref(), Some(&fresh_binding));
    }
}
