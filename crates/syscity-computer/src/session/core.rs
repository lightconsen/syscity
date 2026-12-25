//! Construction, counters, and session-scoped memory: notes, sensitive
//! findings, coordinate space, snapshot counts, undo.

use super::*;

impl ComputerSession {
    /// Build a session with its own desktop authority by default.
    ///
    /// Sessions that act on the same shared desktop should be attached to the
    /// same [`DesktopAuthority`] (the gateway and run executor wire
    /// [`DesktopAuthority::global`]); independent sessions and tests stay
    /// isolated so one session's held-input ledger cannot block another.
    pub fn new(adapter: Arc<dyn ComputerAdapter>) -> Self {
        static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
        let owner = format!(
            "session-{}-{}",
            std::process::id(),
            NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
        );
        let verifier = VerificationEngine::new(adapter.clone());
        Self {
            adapter,
            verifier,
            reflection: ReflectionEngine::new(),
            rollback_manager: None,
            config: SessionConfig::default(),
            state: Mutex::new(SessionState::default()),
            snapshots: SnapshotCache::new(4),
            page: None,
            perception: std::sync::RwLock::new(None),
            owner,
            authority: DesktopAuthority::new(),
            posture_sink: None,
        }
    }

    /// Attach a durable posture sink (a run checkpoint, in production).
    pub fn with_posture_sink(mut self, sink: Arc<dyn PostureSink>) -> Self {
        self.posture_sink = Some(sink);
        self
    }

    /// Stable owner identity of this session.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Use an explicit authority boundary (tests / embedded drivers).
    pub fn with_desktop_authority(mut self, authority: DesktopAuthority) -> Self {
        self.authority = authority;
        self
    }

    /// The authority boundary this session uses.
    pub fn desktop_authority(&self) -> &DesktopAuthority {
        &self.authority
    }

    /// Attach a push-based perception hub for event-driven settling.
    ///
    /// A session without one settles the original way (sleep + screenshot
    /// poll); attaching one switches `settle_and_capture` to wait on the
    /// hub's frame stream instead.
    pub fn attach_perception(&self, hub: Arc<crate::perception::PerceptionHub>) {
        if let Ok(mut guard) = self.perception.write() {
            *guard = Some(hub);
        }
    }

    /// The attached perception hub, if any.
    pub fn perception_hub(&self) -> Option<Arc<crate::perception::PerceptionHub>> {
        self.perception.read().ok().and_then(|guard| guard.clone())
    }

    /// Detach the perception hub (the capture task has stopped). A session
    /// kept for reuse must not keep settling against a dead hub.
    pub fn detach_perception(&self) {
        if let Ok(mut guard) = self.perception.write() {
            *guard = None;
        }
    }

    /// Give the ladder a page rung, acting on the browser page that belongs
    /// to `owner` — a conversation id, the same scope the browser tool uses
    /// for tabs. Without one the ladder ends at the keyboard.
    pub fn with_page(mut self, actor: Arc<dyn PageActor>, owner: impl Into<String>) -> Self {
        self.page = Some(PageBinding { actor, owner: owner.into() });
        self
    }

    /// Whether this session can fall back to the page.
    pub fn has_page(&self) -> bool {
        self.page.is_some()
    }

    pub fn with_config(mut self, config: SessionConfig) -> Self {
        self.verifier =
            VerificationEngine::new(self.adapter.clone()).with_config(config.verification);
        self.config = config;
        self
    }

    pub fn with_rollback_manager(mut self, manager: Arc<Mutex<RollbackManager>>) -> Self {
        self.rollback_manager = Some(manager);
        self
    }

    /// The budget for one step, started now.
    ///
    /// Built per step rather than per session: "one minute" means one minute
    /// of *this* action, not a clock that started when the conversation did.
    pub(super) fn step_budget(&self) -> StepBudget {
        match self.config.step_budget {
            Some(total) => StepBudget::new(total),
            None => StepBudget::unlimited(),
        }
    }

    pub fn config(&self) -> &SessionConfig {
        &self.config
    }

    pub fn adapter(&self) -> &Arc<dyn ComputerAdapter> {
        &self.adapter
    }

    /// Snapshot cache of this session. Adapters own their own; this one is
    /// used when the caller resolves targets through the session.
    pub fn snapshots(&self) -> &SnapshotCache {
        &self.snapshots
    }

    /// Identifier of the last filesystem snapshot taken before a step, if any.
    pub async fn last_rollback_snapshot_id(&self) -> Option<String> {
        self.state.lock().await.last_rollback_snapshot_id.clone()
    }

    pub(super) async fn set_last_rollback_snapshot_id(&self, id: Option<String>) {
        self.state.lock().await.last_rollback_snapshot_id = id;
    }

    /// Current step counter.
    pub async fn step(&self) -> usize {
        self.state.lock().await.step
    }

    /// Number of consecutive failed steps.
    pub async fn consecutive_failures(&self) -> usize {
        self.state.lock().await.consecutive_failures
    }

    /// Verification verdict for the previous step.
    pub async fn last_verification(&self) -> Option<StepVerification> {
        self.state.lock().await.last_verification
    }

    /// Error text from the previous failed step.
    pub async fn last_error(&self) -> Option<String> {
        self.state.lock().await.last_error.clone()
    }

    /// Reset counters and memory. Called when a new task starts.
    ///
    /// Preserves the mutation epoch and any pending held-input cleanup: a new
    /// task must never relabel an old mutation as fresh or unblock input that
    /// has not been confirmed released.
    pub async fn reset(&self) {
        let mut state = self.state.lock().await;
        let epoch = state.mutation_epoch;
        let held = std::mem::take(&mut state.held_input);
        *state = SessionState {
            mutation_epoch: epoch,
            held_input: held,
            ..SessionState::default()
        };
    }

    // ── Observation, mutation epoch and held input ────────────────────────

    /// Restore safety posture from a checkpoint when resuming.
    ///
    /// The epoch never moves backwards, any prior observation is discarded so
    /// the resuming process must observe afresh, and pending held input stays
    /// blocking until confirmed cleaned up.
    pub async fn adopt_resume_posture(
        &self,
        mutation_epoch: u64,
        held_input: Option<HeldInputState>,
    ) {
        let held_to_record = {
            let mut state = self.state.lock().await;
            state.mutation_epoch = state.mutation_epoch.max(mutation_epoch);
            state.observation = None;
            state.retained_observation = None;
            state.last_preflight_refusal = None;
            match held_input {
                Some(mut held) if held.blocks_input() => {
                    // Legacy checkpoints predate the timestamp; start its
                    // max-age clock at resume rather than never reaping it.
                    if held.recorded_at_ms.is_none() {
                        held.recorded_at_ms = Some(crate::ObservationBinding::now_ms());
                    }
                    state.held_input = held.clone();
                    Some(held)
                }
                _ => {
                    state.held_input = HeldInputState::default();
                    None
                }
            }
        };
        if let Some(held) = held_to_record {
            self.authority.record_held(
                &self.owner,
                held.backend.as_deref(),
                held.observation.clone(),
                held.keys.first().cloned(),
                held.buttons.first().cloned(),
            );
        }
    }

    /// Current mutation epoch.
    pub async fn mutation_epoch(&self) -> u64 {
        self.state.lock().await.mutation_epoch
    }

    /// Latest observation binding, when the adapter publishes one.
    pub async fn observation_binding(&self) -> Option<ObservationBinding> {
        self.state.lock().await.observation.clone()
    }

    /// Record the adapter's latest observation binding.
    ///
    /// A changed binding advances the observation epoch so a dispatch planned
    /// against the old observation can be refused. Passing `None` clears the
    /// remembered observation without advancing past the mutation epoch.
    pub async fn record_observation(&self, binding: Option<ObservationBinding>) {
        let mut state = self.state.lock().await;
        match binding {
            Some(binding) => {
                let changed = state
                    .last_binding
                    .as_ref()
                    .is_none_or(|current| current != &binding);
                if changed {
                    state.observation_epoch = state.observation_epoch.saturating_add(1);
                    state.binding_mutation_epoch = state.mutation_epoch;
                    state.last_binding = Some(binding.clone());
                }
                state.observation = Some(binding.clone());
                state.retained_observation = Some(binding);
            }
            None => {
                state.observation = None;
                state.retained_observation = None;
            }
        }
    }

    /// Refresh the recorded observation from the adapter.
    ///
    /// A backend that stops publishing a binding clears the old one rather
    /// than letting a stale observation remain current. Also tracks the
    /// observation epoch at which a new binding was first seen so a dispatch
    /// that mutates the screen invalidates observations taken before it.
    pub async fn sync_observation(&self) -> Option<ObservationBinding> {
        let binding = self.adapter.observation_binding();
        let mut state = self.state.lock().await;
        state.observation = binding.clone();
        state.retained_observation = binding.clone();
        match &binding {
            Some(published) => {
                if state.last_binding.as_ref() != Some(published) {
                    state.last_binding = Some(published.clone());
                    state.observation_epoch = state.observation_epoch.saturating_add(1);
                    state.binding_mutation_epoch = state.mutation_epoch;
                }
            }
            None => {
                state.last_binding = None;
                state.binding_mutation_epoch = state.mutation_epoch;
            }
        }
        binding
    }

    /// Increment the mutation epoch before a potentially mutating dispatch.
    pub async fn advance_mutation_epoch(&self) -> u64 {
        let mut state = self.state.lock().await;
        state.mutation_epoch = state.mutation_epoch.saturating_add(1);
        state.observation = None;
        state.mutation_epoch
    }

    /// Whether new input may be delivered.
    pub async fn input_ready(&self) -> bool {
        let own_ready = {
            let state = self.state.lock().await;
            state.held_input.permits_input()
        };
        own_ready && self.adapter.input_ready() && self.authority.input_ready()
    }

    /// Pending held-input state for this session, if any.
    pub async fn pending_cleanup(&self) -> Option<HeldInputState> {
        let state = self.state.lock().await;
        state
            .held_input
            .blocks_input()
            .then(|| state.held_input.clone())
    }

    /// Record input as held before a potentially interrupted gesture.
    pub async fn record_held_input(
        &self,
        backend: Option<String>,
        binding: Option<ObservationBinding>,
        key: Option<String>,
        button: Option<String>,
    ) {
        let backend_str = backend.clone();
        let authority_key = key.clone();
        let authority_button = button.clone();
        let mut state = self.state.lock().await;
        state
            .held_input
            .record_held(Some(self.owner.clone()), backend, key, button);
        state.held_input.observation = binding.clone();
        drop(state);
        self.authority.record_held(
            &self.owner,
            backend_str.as_deref(),
            binding,
            authority_key,
            authority_button,
        );
        self.persist_posture().await;
    }

    /// Write the current safety posture to the attached sink, if any.
    ///
    /// Callers drop the session state lock before awaiting: the sink may
    /// write a checkpoint file.
    async fn persist_posture(&self) {
        let Some(sink) = self.posture_sink.clone() else {
            return;
        };
        let posture = {
            let state = self.state.lock().await;
            SessionPosture {
                mutation_epoch: state.mutation_epoch,
                observation: state.observation.clone(),
                backend: state.held_input.backend.clone(),
                held_input: state
                    .held_input
                    .blocks_input()
                    .then(|| state.held_input.clone()),
            }
        };
        sink.persist_posture(posture).await;
    }

    /// Attempt cleanup of a held-input record that has exceeded
    /// [`SessionConfig::held_input_max_age_ms`].
    ///
    /// Called before a new step so an abandoned hold cannot block the session
    /// forever without a cleanup attempt. Failure keeps input blocked and the
    /// ledger pending; only a confirmed cleanup unblocks it.
    pub async fn reap_expired_held_input(&self) -> CleanupState {
        let Some(max_age_ms) = self.config.held_input_max_age_ms else {
            return CleanupState::NotNeeded;
        };
        let held = {
            let state = self.state.lock().await;
            if !state.held_input.blocks_input() {
                return CleanupState::NotNeeded;
            }
            state.held_input.clone()
        };
        let Some(age_ms) = held.age_ms(crate::ObservationBinding::now_ms()) else {
            return CleanupState::NotNeeded;
        };
        if age_ms < max_age_ms {
            return CleanupState::NotNeeded;
        }
        tracing::warn!(
            age_ms,
            max_age_ms,
            "held-input record exceeded max age; attempting paired cleanup"
        );
        self.cleanup_held_input().await
    }

    /// Attempt cleanup of held input. Only confirmed cleanup unblocks input;
    /// failure or an adapter error leaves the ledger blocked.
    pub async fn cleanup_held_input(&self) -> CleanupState {
        let (held, backend, binding) = {
            let state = self.state.lock().await;
            (
                state.held_input.clone(),
                state.held_input.backend.clone(),
                state.held_input.observation.clone(),
            )
        };
        if !held.blocks_input()
            && !self
                .authority
                .held_for(&self.owner)
                .is_some_and(|h| h.blocks_input())
        {
            return CleanupState::NotNeeded;
        }
        let outcome = match self.adapter.cleanup_input(binding.as_ref()).await {
            Ok(CleanupState::Completed) | Ok(CleanupState::NotNeeded) => CleanupState::Completed,
            Ok(other) => other,
            Err(e) => {
                tracing::warn!("held-input cleanup failed for {}: {}", self.owner, e);
                CleanupState::Unknown
            }
        };
        self.apply_cleanup_outcome(backend, outcome).await;
        outcome
    }

    /// Synchronise the session and authority held-input ledgers with a
    /// cleanup outcome, then persist the resulting safety posture.
    pub(super) async fn apply_cleanup_outcome(
        &self,
        backend: Option<String>,
        outcome: CleanupState,
    ) {
        let has_authority_entry = self.authority.held_for(&self.owner).is_some();
        {
            let mut state = self.state.lock().await;
            match outcome {
                CleanupState::Completed | CleanupState::NotNeeded => {
                    state.held_input = HeldInputState {
                        cleanup: CleanupState::Completed,
                        ..HeldInputState::default()
                    };
                }
                other => state.held_input.mark_blocked(other),
            }
        }
        if has_authority_entry {
            let accepted = self
                .authority
                .finish_cleanup(&self.owner, backend.as_deref(), outcome);
            if !accepted && outcome == CleanupState::Completed {
                tracing::warn!("authority rejected cleanup confirmation from {}", self.owner);
            }
        }
        self.persist_posture().await;
    }

    /// Confirm that a completed dispatch released the input it was holding.
    ///
    /// Called only after a native dispatch returned normally. A cancelled or
    /// timed-out dispatch never reaches here, so its held-input record stays
    /// pending until cleanup is confirmed.
    pub async fn complete_held_input(&self) {
        let backend = {
            let mut state = self.state.lock().await;
            if !state.held_input.blocks_input() {
                return;
            }
            let backend = state.held_input.backend.clone();
            state.held_input.mark_completed();
            backend
        };
        if !self
            .authority
            .finish_cleanup(&self.owner, backend.as_deref(), CleanupState::Completed)
        {
            tracing::warn!("authority rejected held-input completion from {}", self.owner);
        }
        self.persist_posture().await;
    }

    /// Record a preflight refusal for diagnostics and checkpointing.
    pub async fn record_preflight_refusal(&self, refusal: Option<PreflightRefusal>) {
        self.state.lock().await.last_preflight_refusal = refusal;
    }

    /// Last preflight refusal, if one was recorded.
    pub async fn last_preflight_refusal(&self) -> Option<PreflightRefusal> {
        self.state.lock().await.last_preflight_refusal.clone()
    }

    // ── Pinned notes ──────────────────────────────────────────────────────

    /// Remember a value under `key`, replacing any earlier value.
    pub async fn note(&self, key: &str, value: &str) -> usize {
        let mut state = self.state.lock().await;
        let step = state.step;
        if let Some(existing) = state.notes.iter_mut().find(|n| n.key == key) {
            existing.value = value.to_string();
            existing.step = step;
        } else {
            state.notes.push(PinnedNote {
                key: key.to_string(),
                value: value.to_string(),
                step,
            });
        }
        state.notes.len()
    }

    /// All pinned notes, oldest first.
    pub async fn notes(&self) -> Vec<PinnedNote> {
        self.state.lock().await.notes.clone()
    }

    /// Drop all pinned notes.
    pub async fn clear_notes(&self) {
        self.state.lock().await.notes.clear();
    }

    // ── Sensitive UI ──────────────────────────────────────────────────────

    /// Record findings from the most recent perception pass.
    pub async fn record_sensitive(&self, findings: Vec<SensitiveUiFinding>) {
        self.state.lock().await.sensitive = findings;
    }

    /// Findings from the most recent perception pass.
    pub async fn sensitive_findings(&self) -> Vec<SensitiveUiFinding> {
        self.state.lock().await.sensitive.clone()
    }

    /// Whether the element being acted on is one the detector flagged.
    pub async fn is_sensitive_target(&self, target: Option<&ActionTarget>) -> bool {
        let Some(element) = target.and_then(|t| t.element.as_ref()) else {
            return false;
        };
        let state = self.state.lock().await;
        state.sensitive.iter().any(|f| {
            (!f.element_id.is_empty() && f.element_id == element.id)
                || element
                    .label
                    .as_ref()
                    .map(|label| f.description.contains(label.as_str()))
                    .unwrap_or(false)
        })
    }

    // ── Coordinate space ──────────────────────────────────────────────────

    /// Pixel → screen-point mapping of the most recent screenshot.
    pub async fn coordinate_space(&self) -> Option<CoordinateSpace> {
        self.state.lock().await.coordinate_space
    }

    /// Remember the mapping that belongs to a screenshot the caller is about
    /// to show the model.
    pub async fn record_coordinate_space(&self, space: Option<CoordinateSpace>) {
        if space.is_some() {
            self.state.lock().await.coordinate_space = space;
        }
    }

    /// Compute and remember the mapping from the current screen.
    ///
    /// Used when an action arrives in screenshot pixels but no screenshot has
    /// passed through the session yet (e.g. `screen_state` ran first). An
    /// action in image pixels without a mapping would silently click at half
    /// the intended position on a Retina display, so the caller gets an error
    /// instead of a guess.
    pub async fn refresh_coordinate_space(&self) -> crate::Result<CoordinateSpace> {
        let screenshot = self.adapter.screenshot(None).await?;
        let geometry = self.adapter.display_geometry().await?;
        let space = CoordinateSpace::from_screenshot(&screenshot, &geometry).ok_or_else(|| {
            ComputerError::Other(
                "cannot map screenshot pixels to screen points: display geometry unknown \
                     (use element ids or screen-point coordinates)"
                    .to_string(),
            )
        })?;
        self.record_coordinate_space(Some(space)).await;
        Ok(space)
    }

    /// Best-effort: remember the mapping for a screenshot the session produced.
    pub(super) async fn note_space_for(&self, screenshot: &Screenshot) {
        self.note_space(screenshot.width, screenshot.height).await;
    }

    /// Best-effort: remember the mapping for an image size the session saw.
    pub(super) async fn note_space(&self, image_width: u32, image_height: u32) {
        if image_width == 0 || image_height == 0 {
            return;
        }
        let geometry = match self.adapter.display_geometry().await {
            Ok(geometry) => geometry,
            Err(e) => {
                tracing::debug!("display geometry unavailable: {e}");
                return;
            }
        };
        let space = CoordinateSpace::new(image_width, image_height, &geometry);
        self.record_coordinate_space(space).await;
    }

    /// Best-effort: an adapter that returns screenshot dimensions as data
    /// (rather than a `Screenshot`) still tells us which space it showed.
    pub(super) async fn note_space_from_result(&self, result: &ActionResult) {
        let Some(data) = result.data.as_ref() else {
            return;
        };
        let width = data.get("width").and_then(serde_json::Value::as_u64);
        let height = data.get("height").and_then(serde_json::Value::as_u64);
        if let (Some(width), Some(height)) = (width, height) {
            self.note_space(width as u32, height as u32).await;
        }
    }

    /// Remember, or forget, that the pointer is resting on a probe.
    ///
    /// Only a `hover` that actually ran leaves the pointer on a control. A
    /// `pointer_move` is the move-away itself and a failed gesture moves
    /// nothing, so both clear it. Anything else leaves the fact alone: a click
    /// does not lift the pointer off a control either.
    pub(super) async fn note_pointer_rest(&self, action: &DesktopAction, result: &ActionResult) {
        // Resolved before the lock: `resolve_target` may re-read the tree, and
        // holding the session's state across that await would serialise every
        // other reader behind a platform call.
        let rest = match action {
            DesktopAction::Hover { target } if result.success => {
                // The bounds are read from the target the hover actually
                // aimed at, not re-resolved: a snapshot id names the element
                // it named when the probe ran. A target that cannot be
                // resolved leaves the bounds unknown, which still parks the
                // pointer — it just cannot prove the corner is off the
                // control. That is why the error is logged rather than
                // propagated: the record is a hint for where *not* to park,
                // not the reason to skip parking.
                let bounds = match target {
                    ClickTarget::Coordinate(_) => None,
                    other => match self.adapter.resolve_target(other).await {
                        Ok(resolved) => resolved.element.and_then(|element| element.bounds),
                        Err(e) => {
                            tracing::debug!("the hovered control's bounds could not be read: {e}");
                            None
                        }
                    },
                };
                Some(ProbeRest { bounds })
            }
            _ => None,
        };

        let mut state = self.state.lock().await;
        match action {
            // A failed move moved nothing: the pointer is still wherever it
            // was, so the probe rest must survive just as it does for a
            // failed hover.
            DesktopAction::PointerMove { .. } if result.success => state.pointer_on_probe = None,
            DesktopAction::Hover { .. } if result.success => state.pointer_on_probe = rest,
            // A failed hover moved nothing, so whatever the pointer was
            // resting on before is where it still is.
            DesktopAction::Hover { .. } => {}
            // A click does not lift the pointer off the control either.
            _ => {}
        }
    }

    // ── Snapshot bookkeeping (used by the loop's undo) ────────────────────

    pub(crate) async fn push_snapshot_count(&self, count: usize) {
        self.state.lock().await.snapshot_counts.push(count);
    }

    /// Undo the last `n` steps by rolling back the snapshots they took.
    pub async fn undo_steps(&self, n: usize) -> crate::Result<usize> {
        let (n, total, keep) = {
            let state = self.state.lock().await;
            let n = n.min(state.snapshot_counts.len());
            if n == 0 {
                return Ok(0);
            }
            let total: usize = state.snapshot_counts[state.snapshot_counts.len() - n..]
                .iter()
                .sum();
            let keep = state.snapshot_counts.len() - n;
            (n, total, keep)
        };

        if let Some(ref mgr) = self.rollback_manager {
            let mut mgr = mgr.lock().await;
            // Discard the bookkeeping only after the rollback succeeded: a
            // failed rollback must stay retryable.
            mgr.rollback_last(total)
                .await
                .map_err(|e| ComputerError::Other(format!("Rollback failed: {}", e)))?;
        }
        self.state.lock().await.snapshot_counts.truncate(keep);
        Ok(n)
    }

    /// Undo the most recent step.
    pub async fn undo_last_step(&self) -> crate::Result<bool> {
        self.undo_steps(1).await.map(|n| n > 0)
    }
}
