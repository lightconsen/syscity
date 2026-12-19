//! Construction, counters, and session-scoped memory: notes, sensitive
//! findings, coordinate space, snapshot counts, undo.

use super::*;

impl ComputerSession {
    pub fn new(adapter: Arc<dyn ComputerAdapter>) -> Self {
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
        }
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
    pub async fn reset(&self) {
        let mut state = self.state.lock().await;
        *state = SessionState::default();
    }

    /// The session's current screen-mutation generation.
    pub async fn mutation_epoch(&self) -> u64 {
        self.state.lock().await.mutation_epoch
    }

    /// Bump the mutation generation after a potentially mutating dispatch.
    pub(super) async fn bump_mutation_epoch(&self) {
        let mut state = self.state.lock().await;
        state.mutation_epoch = state.mutation_epoch.saturating_add(1);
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
