//! The step: one action, its escalation ladder, and what it established.

use super::*;

impl ComputerSession {
    // ── The step ──────────────────────────────────────────────────────────

    /// Execute one action and establish what it did.
    ///
    /// Click-like actions on an element walk the ladder
    /// `ax_action → pixel → keyboard`: each rung is attempted only while the
    /// previous one is *observed* to have had no effect. Escalation is
    /// evidence-driven, not retry-driven — a rung we could not check does not
    /// hand off to the next, because a blind second click is how a UI ends up
    /// in a state nobody intended.
    pub async fn execute(&self, action: DesktopAction) -> crate::Result<StepOutcome> {
        self.execute_with_budget(action, None).await
    }

    /// Execute one action in a batch, deciding whether to look afterwards.
    ///
    /// `look_after` is the batch's whole point. A batch is several actions a
    /// person would take off one glance (`click → type → Tab → type`), and the
    /// cost being removed is the settle-and-capture between them. So every
    /// action but the last runs *unobserved*: it is dispatched, its failure is
    /// still an error, and it is still accounted — but there is no post-action
    /// capture and no pixel diff, because the diff would be paid for and then
    /// thrown away by the next action in the same batch.
    ///
    /// The last action is observed exactly as [`Self::execute`] would, so the
    /// step that follows the batch sees where the batch actually ended up.
    ///
    /// One thing an unobserved action keeps is the *refusal* checks: the app
    /// boundary, the disabled-target rule and the ladder's own errors all
    /// still run. What it gives up is the escalation loop's evidence (a diff),
    /// which means it also gives up escalation — a batched click that silently
    /// did nothing is not re-tried on another rung, because the next action
    /// was already planned on top of it and a retry would run it twice. The
    /// model learns the batch did not land from the last action's frame; a
    /// mis-landed intermediate action is a reason to batch more conservatively,
    /// which the prompt says.
    pub async fn execute_in_batch(
        &self,
        action: DesktopAction,
        look_after: bool,
    ) -> crate::Result<StepOutcome> {
        self.execute_with_budget_observed(action, None, look_after)
            .await
    }

    /// Execute one action under a budget the caller set for this call.
    ///
    /// The tool wraps a step in the same ceiling the tool registry applies to
    /// the whole call, with a margin, so the step ends by saying it ran out of
    /// time rather than by being killed mid-sentence from outside. A session
    /// configured with a `step_budget` still has one; a budget passed here
    /// overrides it, because it belongs to *this* call.
    pub async fn execute_with_budget(
        &self,
        action: DesktopAction,
        budget: Option<StepBudget>,
    ) -> crate::Result<StepOutcome> {
        self.execute_with_budget_observed(action, budget, true)
            .await
    }

    /// The body of [`Self::execute_with_budget`], with the option to skip the
    /// post-action look.
    ///
    /// `observed == false` is the batched case: dispatch and account, but do
    /// not settle, capture or diff. See [`Self::execute_in_batch`].
    pub(super) async fn execute_with_budget_observed(
        &self,
        action: DesktopAction,
        budget: Option<StepBudget>,
        observed: bool,
    ) -> crate::Result<StepOutcome> {
        if let Some(problem) = action.option_error() {
            return Err(ComputerError::Other(format!("invalid action options: {problem}")));
        }
        let reaped = self.reap_expired_held_input().await;
        if reaped != crate::types::CleanupState::NotNeeded {
            tracing::debug!(?reaped, "held-input max-age cleanup attempt finished");
        }
        let budget = match budget {
            Some(budget) => budget,
            None => self.step_budget(),
        };
        let mutating = is_screen_mutating_action(&action);
        // Isolated targets (SSH remote, OSWorld VM, Xvfb headless) are held to
        // the same governance even for effectful actions that do not change
        // the screen: approval provenance, held-input tracking, admission,
        // preflight and mutation-epoch advancement. Locally, non-mutating
        // actions keep their historical direct-dispatch path.
        let isolation = self.adapter.isolation_target();
        let effectful = action.needs_input_lock();
        let guarded = mutating || (isolation.is_isolated() && effectful);
        // A baseline is only worth taking when the step will compare against
        // it. In a batch, only the last action is observed.
        let watch_screen = mutating && observed;

        // The per-app boundary, checked before anything is captured or
        // dispatched. It has to come first: a step that refuses because the app
        // is not on the list must leave no trace of having started, and the
        // filesystem snapshots below are a side effect.
        let app_refusal = match crate::budget::within(
            &budget,
            "the app boundary check",
            self.app_scope_refusal(&action),
        )
        .await
        {
            Ok(reason) => reason,
            Err(e) => {
                return Ok(self
                    .refused_outcome(
                        action,
                        &e.to_string(),
                        "the step ran out of time before it could act — raise the step budget \
                         or retry",
                        0,
                        &budget,
                    )
                    .await)
            }
        };
        if let Some(refusal) = app_refusal {
            let recovery = "act only on the apps on the [computer] allow_apps list, or ask the \
                            operator to add this one — the action was not sent";
            return Ok(self
                .coded_refusal_outcome(
                    action,
                    refusal.code,
                    &refusal.reason,
                    recovery,
                    Rung::AxAction,
                    Vec::new(),
                    None,
                    None,
                    0,
                    &budget,
                )
                .await);
        }

        // An isolated target may only be driven with approval provenance.
        // Empty `approved_by` means the session was built outside an approved
        // call; effectful actions on a remote/VM/headless target must not
        // therefore become a way around the approval gate.
        if isolation.is_isolated() && effectful && self.config.approved_by.trim().is_empty() {
            let binding = self.observation_binding().await;
            let epoch = self.mutation_epoch().await;
            let refusal = PreflightRefusal::new(
                "isolation_approval_required",
                format!(
                    "acting on the isolated target ({}) requires approval provenance; run \
                     through an approved computer tool or run before touching it",
                    isolation.label()
                ),
            );
            return Ok(self
                .preflight_refused_outcome(
                    action,
                    Rung::AxAction,
                    refusal,
                    Vec::new(),
                    binding,
                    epoch,
                    0,
                    &budget,
                )
                .await);
        }

        // Held input from an interrupted/cancelled gesture blocks new input
        // until cleanup is confirmed. Try cleanup once; if it still is not
        // confirmed, refuse before snapshots or dispatch.
        if guarded && !self.input_ready().await {
            let ledger_blocked = self.pending_cleanup().await.is_some()
                || self
                    .authority
                    .held_for(&self.owner)
                    .is_some_and(|held| held.blocks_input());
            if ledger_blocked {
                if matches!(self.adapter.cleanup_state(), CleanupState::Failed) {
                    // The adapter already failed to release the held input;
                    // do not retry cleanup from inside a new action.
                    return Ok(self
                        .input_not_ready_outcome(action, Rung::AxAction, Vec::new(), 0, &budget)
                        .await);
                }
                self.cleanup_held_input().await;
            } else {
                // The adapter itself reports input not ready (for example a
                // native backend with a retained gesture) even though this
                // session's ledger is clear. Ask the adapter to release it
                // once before refusing the action.
                if let Err(error) = self.adapter.cleanup_input(None).await {
                    tracing::warn!(
                        "adapter held-input cleanup before dispatch failed for {}: {}",
                        self.owner,
                        error
                    );
                    return Ok(self
                        .input_not_ready_outcome(action, Rung::AxAction, Vec::new(), 0, &budget)
                        .await);
                }
            }
            if !self.input_ready().await {
                let binding = self.observation_binding().await;
                let epoch = self.mutation_epoch().await;
                let refusal = if ledger_blocked {
                    PreflightRefusal::new(
                        "held_input_pending",
                        "held input from an earlier interrupted gesture has not been confirmed \
                         released; confirm cleanup before acting",
                    )
                } else {
                    PreflightRefusal::new(
                        crate::platform_linux::preflight::STALE_OBSERVATION,
                        "held input from an earlier action is still pending; cleanup did not \
                         confirm input_ready before dispatch — the action was not sent",
                    )
                };
                return Ok(self
                    .preflight_refused_outcome(
                        action,
                        Rung::AxAction,
                        refusal,
                        Vec::new(),
                        binding,
                        epoch,
                        0,
                        &budget,
                    )
                    .await);
            }
        }

        // Filesystem snapshots, so a step that wrecks something can be undone.
        let (snapshots_taken, rollback_snapshot_id) = match crate::budget::within(
            &budget,
            "the pre-action filesystem snapshot",
            self.snapshot_before(),
        )
        .await
        {
            Ok(taken) => taken,
            Err(e) => {
                return Ok(self
                    .refused_outcome(
                        action,
                        &e.to_string(),
                        "the step ran out of time before it could act — raise the step budget \
                         or retry",
                        0,
                        &budget,
                    )
                    .await)
            }
        };
        if snapshots_taken > 0 {
            self.push_snapshot_count(snapshots_taken).await;
        }
        self.set_last_rollback_snapshot_id(rollback_snapshot_id.clone())
            .await;

        let ladder = match crate::budget::within(
            &budget,
            "resolving the action ladder",
            self.ladder_for(&action),
        )
        .await
        {
            Ok(ladder) => ladder,
            Err(e) => {
                return Ok(self
                    .refused_outcome(
                        action,
                        &e.to_string(),
                        "the step ran out of time before it could act — raise the step budget \
                         or retry",
                        snapshots_taken,
                        &budget,
                    )
                    .await)
            }
        };
        let mut tried = Vec::new();
        let mut last_error: Option<ComputerError> = None;
        // The rung that was actually dispatched last, for refusal evidence.
        let mut attempted: Option<Rung> = None;
        // Phase timings for the final rung (telemetry on StepOutcome).
        let mut perceive_ms: Option<u64>;
        let mut safety_ms: Option<u64>;
        let mut dispatch_ms: Option<u64>;

        // A control that said it is disabled gets a refusal, not a click.
        // Clicking it anyway means clicking whatever draws on top of it, and
        // the pixel rung would report success for a press nothing received.
        let disabled = match crate::budget::within(
            &budget,
            "the disabled-target check",
            self.disabled_target(&action),
        )
        .await
        {
            Ok(reason) => reason,
            Err(e) => {
                return Ok(self
                    .refused_outcome(
                        action,
                        &e.to_string(),
                        "the step ran out of time before it could act — raise the step budget \
                         or retry",
                        snapshots_taken,
                        &budget,
                    )
                    .await)
            }
        };
        if let Some(reason) = disabled {
            let recovery = "wait for the control to become enabled, or ask the user how to \
                            proceed";
            return Ok(self
                .refused_outcome(action, &reason, recovery, snapshots_taken, &budget)
                .await);
        }

        // The probe's tooltip is still on screen. Unless this step is itself a
        // pointer gesture, park the pointer before dispatching: a `hover`
        // leaves the pointer where it was put, and everything the probe opened
        // is drawn into the next capture — which is the frame the *next*
        // decision is made from. Waiting for the model to remember to move it
        // away made that discipline a prompt rule; this makes it a fact.
        let parked_at = self.park_after_hover(&action, &budget).await;

        for (index, rung) in ladder.iter().copied().enumerate() {
            let last_rung = index + 1 == ladder.len();

            // A rung started with the budget already spent has no time to
            // dispatch or verify; starting it would be the schedule's
            // problem, not the desktop's.
            if budget.is_exhausted() {
                last_error = Some(ComputerError::BudgetExhausted(format!(
                    "the step spent its {} ms before rung {rung:?} could run",
                    budget.total().map(|t| t.as_millis()).unwrap_or_default()
                )));
                break;
            }

            // Baseline for this attempt: one screenshot, and the tree only
            // when a diff will need it.
            let perceive_start = std::time::Instant::now();
            let screenshot_before = if watch_screen {
                crate::budget::within(&budget, "the baseline screenshot", async {
                    self.adapter.screenshot(None).await
                })
                .await
                .ok()
                .and_then(Result::ok)
            } else {
                None
            };
            // Stamp the tree with the sequence number *before* the read:
            // recording it after the read used the current sequence, so a
            // frame published while the tree was being read looked covered by
            // the tree instead of making it stale.
            let tree_read_seq = self.perception_hub().map(|hub| hub.current_seq());
            let mut tree_before = if watch_screen {
                crate::budget::within(&budget, "the baseline tree read", async {
                    self.adapter.read_ui_tree(None).await
                })
                .await
                .ok()
                .and_then(Result::ok)
            } else {
                None
            };
            // Every capture the session takes names a coordinate space the
            // caller may quote back in a later action.
            if let Some(screenshot) = screenshot_before.as_ref() {
                if let Err(e) = crate::budget::within(
                    &budget,
                    "recording the capture's coordinate space",
                    self.note_space_for(screenshot),
                )
                .await
                {
                    tracing::debug!("coordinate-space note skipped: {e}");
                }
            }
            perceive_ms = watch_screen.then(|| perceive_start.elapsed().as_millis() as u64);

            // Safety gate, bound to the snapshot this rung is acting on: the
            // sensitive-UI scan runs on the same tree the action is about to
            // be dispatched against, not after it.
            let safety_start = std::time::Instant::now();
            let tree_seq = match (&self.perception_hub(), tree_before.is_some(), tree_read_seq) {
                (Some(hub), true, Some(seq)) => {
                    hub.record_tree_at(seq, tree_before.clone().unwrap_or_default());
                    Some(seq)
                }
                _ => None,
            };
            let mut sensitive_before = tree_before
                .as_deref()
                .map(scan_sensitive)
                .unwrap_or_default();
            let mut sensitive_target = match crate::budget::within(
                &budget,
                "the sensitive-target check",
                self.target_is_sensitive(&action, &sensitive_before, tree_before.as_deref()),
            )
            .await
            {
                Ok(flag) => flag,
                Err(e) => {
                    return Ok(self
                        .refused_outcome(
                            action,
                            &e.to_string(),
                            "the step ran out of time before it could act — raise the step \
                             budget or retry",
                            snapshots_taken,
                            &budget,
                        )
                        .await)
                }
            };
            // Provider-side protected/password identity is the second refusal
            // layer: even when tree heuristics miss the control, the adapter's
            // accessibility facts still mark it sensitive.
            if !sensitive_target {
                sensitive_target =
                    match crate::budget::within(
                        &budget,
                        "the provider protected-target check",
                        self.provider_protected_target(&action),
                    )
                    .await
                    {
                        Ok(flag) => flag,
                        Err(e) => return Ok(self
                            .refused_outcome(
                                action,
                                &e.to_string(),
                                "the step ran out of time before it could act — raise the step \
                                 budget or retry",
                                snapshots_taken,
                                &budget,
                            )
                            .await),
                    };
            }

            attempted = Some(rung);

            // Sensitive-UI gate: a flagged control is not acted on just because
            // a prompt says not to. It requires the session to carry an
            // explicit opt-in (a person's confirmation); otherwise refuse
            // before any dispatch.
            if sensitive_target && !self.config.allow_sensitive_targets {
                let reason = "the action targets a control flagged as sensitive or protected \
                              (password / payment / destructive confirmation)";
                let recovery = "ask the user to confirm this specific action and approve it \
                                (or opt in with allow_sensitive_targets); the action was not sent";
                let refusal = crate::PreflightRefusal::new(
                    crate::PreflightRefusalCode::TargetSensitive,
                    reason,
                )
                .with_recovery(recovery);
                let mut evidence = crate::ActionEvidence::new(rung, ActionEffect::Refused)
                    .with_delivery(crate::DeliveryDisposition::NotDelivered)
                    .with_recovery(recovery.to_string())
                    .with_tried(tried.clone())
                    .with_preflight_refusal(refusal.clone())
                    .with_dispatched(false);
                evidence.escalation = None;
                let mut result = ActionResult::error(format!("refused: {reason} — {recovery}"));
                result.evidence = Some(evidence.clone());
                self.note_preflight_refusal(&refusal, &mut result).await;
                self.note_preflight_outcome_with(
                    &crate::PreflightVerdict::Refused(refusal),
                    0,
                    &mut result,
                    None,
                )
                .await;
                let (rolled_back, reflection) = self
                    .account(
                        &action,
                        &result,
                        StepVerification::Unverifiable,
                        ActionEffect::Refused,
                    )
                    .await;
                return Ok(StepOutcome {
                    action,
                    result,
                    verification: StepVerification::Unverifiable,
                    evidence: Some(evidence),
                    state_after: None,
                    screenshot_before: None,
                    diff: None,
                    sensitive_before: sensitive_before.clone(),
                    sensitive_after: self.sensitive_findings().await,
                    sensitive_target: true,
                    reflection,
                    snapshots_taken,
                    rollback_snapshot_id: rollback_snapshot_id.clone(),
                    rolled_back,
                    settle_ms: None,
                    budget: Some(budget.summary()),
                    timing: StepTiming::default(),
                });
            }

            // The pixel rung aims at a point, and a point is not an element:
            // a dialog, a notification, or another window can be drawn over
            // it. Ask the platform what would actually receive the event
            // first. Only a positive "something else is there" refuses; an
            // unanswered hit test is not clearance, but it is not a refusal
            // either, and must not block an action nobody could check.
            if rung == Rung::Pixel && !self.adapter.preflight_handles_occlusion() {
                let occlusion =
                    match crate::budget::within(
                        &budget,
                        "the occlusion hit test",
                        self.occluded_target(&action),
                    )
                    .await
                    {
                        Ok(refusal) => refusal,
                        Err(e) => return Ok(self
                            .refused_outcome(
                                action,
                                &e.to_string(),
                                "the step ran out of time before it could act — raise the step \
                                 budget or retry",
                                snapshots_taken,
                                &budget,
                            )
                            .await),
                    };
                if let Some(mut refusal) = occlusion {
                    refusal.result.evidence = Some(refusal.evidence.clone());
                    let (rolled_back, reflection) = self
                        .account(
                            &action,
                            &refusal.result,
                            StepVerification::Unverifiable,
                            ActionEffect::Refused,
                        )
                        .await;
                    let mut outcome = StepOutcome {
                        action,
                        result: refusal.result,
                        verification: StepVerification::Unverifiable,
                        evidence: Some(refusal.evidence),
                        state_after: None,
                        screenshot_before: None,
                        diff: None,
                        sensitive_before: Vec::new(),
                        sensitive_after: self.sensitive_findings().await,
                        sensitive_target: false,
                        reflection,
                        snapshots_taken,
                        rollback_snapshot_id: rollback_snapshot_id.clone(),
                        rolled_back,
                        settle_ms: None,
                        budget: Some(budget.summary()),
                        timing: StepTiming::default(),
                    };
                    if let Some(evidence) = outcome.evidence.as_mut() {
                        evidence.tried = tried;
                    }
                    return Ok(outcome);
                }
            }

            // The boundary, again, for the rungs that deliver to a point or a
            // focus rather than to an element. An action that named an allowed
            // app passed the pre-dispatch check, but the pixel and keyboard
            // rungs are fallbacks that run *after* another rung had no effect
            // — the moment a covering window or a different frontmost app
            // decides who receives the event. Asking here is what keeps "may
            // act on Safari" from typing into whatever happens to be in front
            // when the accessibility rung answers "no effect".
            let border_refusal = match crate::budget::within(
                &budget,
                "the per-rung app boundary check",
                self.rung_border_refusal(&action, rung),
            )
            .await
            {
                Ok(reason) => reason,
                Err(e) => {
                    return Ok(self
                        .refused_outcome(
                            action,
                            &e.to_string(),
                            "the step ran out of time before it could act — raise the step \
                             budget or retry",
                            snapshots_taken,
                            &budget,
                        )
                        .await)
                }
            };
            if let Some(refusal) = border_refusal {
                return Ok(self
                    .coded_refusal_outcome(
                        action,
                        refusal.code,
                        &refusal.reason,
                        &refusal.reason,
                        rung,
                        tried.clone(),
                        None,
                        None,
                        snapshots_taken,
                        &budget,
                    )
                    .await);
            }

            // Safety gate, seq-bound: with a perception hub attached, a frame
            // that changed since the tree was read means the action would be
            // dispatched against a screen that is no longer there. Re-read the
            // tree once and re-scan; if it changes again, refuse rather than
            // act on a stale picture.
            if let (Some(hub), Some(seq)) = (self.perception_hub(), tree_seq) {
                if hub.changed_after(seq) {
                    let fresh_read_seq = hub.current_seq();
                    let fresh = crate::budget::within(
                        &budget,
                        "the pre-dispatch tree reread",
                        self.adapter.read_ui_tree(None),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok);
                    match fresh {
                        Some(tree) => {
                            hub.record_tree_at(fresh_read_seq, tree.clone());
                            let fresh_seq = fresh_read_seq;
                            tree_before = Some(tree);
                            sensitive_before = tree_before
                                .as_deref()
                                .map(scan_sensitive)
                                .unwrap_or_default();
                            sensitive_target = match crate::budget::within(
                                &budget,
                                "the sensitive-target recheck",
                                self.target_is_sensitive(
                                    &action,
                                    &sensitive_before,
                                    tree_before.as_deref(),
                                ),
                            )
                            .await
                            {
                                Ok(flag) => flag,
                                Err(e) => {
                                    return Ok(self
                                        .refused_outcome(
                                            action,
                                            &e.to_string(),
                                            "the step ran out of time before it could act — \
                                             raise the step budget or retry",
                                            snapshots_taken,
                                            &budget,
                                        )
                                        .await)
                                }
                            };
                            if hub.changed_after(fresh_seq) {
                                return Ok(self
                                    .refused_outcome(
                                        action,
                                        "the screen changed again before the action could be dispatched",
                                        "re-observe the screen and re-plan the action",
                                        snapshots_taken,
                                        &budget,
                                    )
                                    .await);
                            }
                        }
                        None => {
                            return Ok(self
                                .refused_outcome(
                                    action,
                                    "the screen changed between reading the tree and dispatching, and the tree could not be re-read",
                                    "let the screen settle and try again",
                                    snapshots_taken,
                                    &budget,
                                )
                                .await);
                        }
                    }
                }
            }
            safety_ms = Some(safety_start.elapsed().as_millis() as u64);

            // Provider-declared protected controls are refused before any
            // observation or preflight work, regardless of the heuristic
            // sensitive-UI opt-in.
            if action.needs_input_lock() {
                if let Some(element) = self.protected_target(&action).await {
                    let refusal = PreflightRefusal::for_code(
                        crate::platform_linux::preflight::PROTECTED_CONTROL,
                    );
                    let what = match element.label.as_deref().filter(|l| !l.is_empty()) {
                        Some(label) => format!("{} {:?}", element.role, label),
                        None => element.role.clone(),
                    };
                    let reason = format!("the target {what} is a protected control");
                    return Ok(self
                        .coded_refusal_outcome(
                            action,
                            &refusal.code,
                            &reason,
                            &refusal.recovery,
                            rung,
                            tried.clone(),
                            None,
                            None,
                            snapshots_taken,
                            &budget,
                        )
                        .await);
                }
            }

            // Preflight: check, without dispatching, that the observation the
            // action was planned against still holds. A refusal never reaches
            // dispatch, and a proceed is the only path to `dispatch`.
            //
            // An action admitted as part of a batch was validated against one
            // shared observation before the batch began; it does not ask the
            // adapter again, only checks the batch's recorded refusal and live
            // input readiness.
            let preflight_start = std::time::Instant::now();
            let batch_preflight = self.take_batch_preflight(&action).await;
            let batch_meta = batch_preflight.as_ref().map(|b| b.meta());
            let check = match batch_preflight.as_ref() {
                Some(batch) => {
                    let elapsed_ms = preflight_start.elapsed().as_millis() as u64;
                    self.check_batch_preflight(batch, elapsed_ms).await
                }
                None => self.check_preflight(&action, rung, &budget).await,
            };
            let preflight_elapsed = check.elapsed_ms;
            let preflight_verdict = check.verdict.clone();
            if let Some(refusal) = check.refused().cloned() {
                self.record_preflight_refusal(Some(refusal.clone())).await;
                let epoch = self.mutation_epoch().await;
                let cleanup = if self.input_ready().await {
                    CleanupState::NotNeeded
                } else {
                    CleanupState::Pending
                };
                let evidence = Self::preflight_refusal_evidence(rung, &refusal, &tried)
                    .with_preflight_refusal(refusal.clone())
                    .with_observation(check.binding.clone(), epoch)
                    .with_dispatched(false)
                    .with_cleanup(cleanup);
                let mut result = Self::preflight_refusal_result(&check, &refusal, &evidence);
                self.note_preflight_refusal(&refusal, &mut result).await;
                self.note_preflight_outcome_with(
                    &preflight_verdict,
                    preflight_elapsed,
                    &mut result,
                    batch_meta,
                )
                .await;
                let (rolled_back, reflection) = self
                    .account(
                        &action,
                        &result,
                        StepVerification::Unverifiable,
                        ActionEffect::Refused,
                    )
                    .await;
                // A refusal is not a verification failure, so it never moves
                // the rollback counter — but it is a step the model should
                // see reflected on, so its root cause is recorded too.
                let reflection = reflection.or_else(|| {
                    Some(self.reflection.analyze_failure(
                        &VerificationCriteria::Success,
                        &action,
                        &result,
                        0,
                    ))
                });
                let mut timing = StepTiming {
                    perceive_ms,
                    safety_ms,
                    dispatch_ms: Some(0),
                    event_driven_settle: false,
                    ..Default::default()
                };
                check.fill_timing(&mut timing);
                return Ok(StepOutcome {
                    action,
                    result,
                    verification: StepVerification::Unverifiable,
                    evidence: Some(evidence),
                    state_after: None,
                    screenshot_before: None,
                    diff: None,
                    sensitive_before: sensitive_before.clone(),
                    sensitive_after: self.sensitive_findings().await,
                    sensitive_target,
                    reflection,
                    snapshots_taken,
                    rollback_snapshot_id: rollback_snapshot_id.clone(),
                    rolled_back,
                    settle_ms: None,
                    budget: Some(budget.summary()),
                    timing,
                });
            }
            let preflight_check = Some(check);

            // Perception and preflight can spend the last of the budget. A
            // dispatch started with none left is cancelled before it reaches
            // the adapter — that is a refusal, not an uncertain delivery.
            if budget.is_exhausted() {
                last_error = Some(ComputerError::BudgetExhausted(format!(
                    "the step spent its {} ms before rung {rung:?} could dispatch",
                    budget.total().map(|t| t.as_millis()).unwrap_or_default()
                )));
                break;
            }

            let dispatch_start = std::time::Instant::now();
            let mut dispatch_observation: Option<ObservationBinding> = None;
            let mut dispatch_epoch: Option<u64> = None;
            let mut dispatch_backend: Option<String> = None;

            // The pre-dispatch checks can spend the last of the budget. Do not
            // open admission or call into the backend with no time left:
            // nothing was dispatched, so this is a budget refusal, not an
            // uncertain mutation.
            let dispatch_result = if budget.is_exhausted() {
                Err(ComputerError::BudgetExhausted(format!(
                    "the step spent its {} ms before rung {rung:?} could dispatch",
                    budget.total().map(|t| t.as_millis()).unwrap_or_default()
                )))
            } else if guarded {
                // Admission: one mutating owner plus cross-process desktop
                // serialization for the duration of this dispatch. A busy
                // desktop is a refusal before any native call.
                let timeout = budget
                    .cap(std::time::Duration::from_secs(5))
                    .max(std::time::Duration::from_millis(1));
                let authority_lease = match self
                    .authority
                    .acquire(
                        crate::authority::AuthorityRequest::mutating(
                            self.owner.clone(),
                            Vec::new(),
                        )
                        .with_timeout(timeout),
                    )
                    .await
                {
                    Ok(lease) => lease,
                    Err(e) => {
                        let refusal = e.as_preflight_refusal();
                        let binding = self.observation_binding().await;
                        let epoch = self.mutation_epoch().await;
                        return Ok(self
                            .preflight_refused_outcome(
                                action,
                                rung,
                                refusal,
                                tried.clone(),
                                binding,
                                epoch,
                                snapshots_taken,
                                &budget,
                            )
                            .await);
                    }
                };

                // Observation/preflight already ran immediately above; the
                // binding it validated is the one this dispatch is judged on.
                let binding = preflight_check.as_ref().and_then(|c| c.binding.clone());
                dispatch_observation = binding.clone();
                dispatch_backend = binding.as_ref().and_then(|b| b.backend.clone());

                // Any potentially mutating dispatch advances the epoch, even
                // when the backend later reports an error.
                let epoch = self.advance_mutation_epoch().await;
                dispatch_epoch = Some(epoch);
                // Record the gesture as possibly holding input before calling
                // into the backend. If this future is cancelled, times out or
                // unwinds mid-gesture, the record stays pending and blocks new
                // input until cleanup is confirmed.
                self.record_held_input(dispatch_backend.clone(), binding.clone(), None, None)
                    .await;
                let result = self.dispatch(&action, rung, &budget).await;
                drop(authority_lease);
                match result {
                    Ok(result) => Ok(result),
                    Err(e) if is_uncertain_mutation_error(&e) => {
                        let backend_name = binding.as_ref().and_then(|b| b.backend.clone());
                        self.record_held_input(backend_name, binding.clone(), None, None)
                            .await;
                        let mut outcome = self
                            .uncertain_mutation_outcome(
                                action,
                                rung,
                                e,
                                dispatch_backend.clone(),
                                binding,
                                epoch,
                                tried.clone(),
                                snapshots_taken,
                                &budget,
                            )
                            .await;
                        let data = outcome
                            .result
                            .data
                            .get_or_insert_with(|| serde_json::json!({}));
                        if let Some(obj) = data.as_object_mut() {
                            obj.insert("uncertain".to_string(), serde_json::json!(true));
                            if let Some(check) = preflight_check.as_ref() {
                                obj.insert("preflight".to_string(), check.data_json());
                            }
                        }
                        if let Some(check) = preflight_check.as_ref() {
                            check.fill_timing(&mut outcome.timing);
                        }
                        return Ok(outcome);
                    }
                    Err(e) => {
                        self.complete_held_input().await;
                        Err(e)
                    }
                }
            } else {
                self.dispatch(&action, rung, &budget).await
            };
            dispatch_ms = Some(dispatch_start.elapsed().as_millis() as u64);
            let result = match dispatch_result {
                Ok(result) => result,
                Err(e) => {
                    // A dispatch that may have reached the system and timed out
                    // (or failed without saying it never ran) is uncertain, not
                    // a rung that did not run: retrying or escalating it can
                    // double the effect. Report it honestly and stop.
                    if action_has_side_effects(&action) && error_may_have_dispatched(&e) {
                        tracing::warn!("rung {:?} outcome is uncertain: {}", rung, e);
                        let msg = e.to_string();
                        let recovery = format!(
                            "the action's delivery outcome is uncertain ({msg}); it may have \
                             taken effect — re-observe the screen before acting again, and do \
                             not retry automatically"
                        );
                        let mut evidence =
                            crate::ActionEvidence::new(rung, ActionEffect::Unverifiable)
                                .with_delivery(crate::DeliveryDisposition::DeliveryUncertain)
                                .with_retry(crate::RetryDisposition::Unsafe)
                                .with_recovery(recovery.clone())
                                .with_tried(tried.clone());
                        evidence.escalation = None;
                        let mut data = serde_json::json!({ "uncertain": true });
                        if let Some(check) = preflight_check.as_ref() {
                            data["preflight"] = check.data_json();
                        }
                        let result = ActionResult::error(format!("uncertain: {msg} — {recovery}"))
                            .with_data(data)
                            .with_evidence(evidence.clone());
                        let (rolled_back, reflection) = self
                            .account(
                                &action,
                                &result,
                                StepVerification::Unverifiable,
                                ActionEffect::Unverifiable,
                            )
                            .await;
                        let mut timing = StepTiming {
                            perceive_ms,
                            safety_ms,
                            dispatch_ms,
                            event_driven_settle: false,
                            ..Default::default()
                        };
                        if let Some(check) = preflight_check.as_ref() {
                            check.fill_timing(&mut timing);
                        }
                        return Ok(StepOutcome {
                            action,
                            result,
                            verification: StepVerification::Unverifiable,
                            evidence: Some(evidence),
                            state_after: None,
                            screenshot_before: None,
                            diff: None,
                            sensitive_before,
                            sensitive_after: self.sensitive_findings().await,
                            sensitive_target,
                            reflection,
                            snapshots_taken,
                            rollback_snapshot_id: rollback_snapshot_id.clone(),
                            rolled_back,
                            settle_ms: None,
                            budget: Some(budget.summary()),
                            timing,
                        });
                    }
                    // A rung that could not run is not a failed action: the
                    // next rung is exactly the answer.
                    tracing::info!("rung {:?} unavailable: {}", rung, e);
                    let cleanup = self.cleanup_after_failure("rung dispatch error").await;
                    if cleanup.blocks_new_input() {
                        tracing::warn!(
                            "held-input cleanup after rung {:?} error is {}; input is blocked \
                             until resolved",
                            rung,
                            cleanup.as_str()
                        );
                    }
                    // Background delivery was asked for and the platform said
                    // no. Escalating would deliver the same action in the
                    // foreground — the one thing that must not happen here.
                    let terminal = matches!(e, ComputerError::BackgroundInputUnavailable(_));
                    last_error = Some(e);
                    if terminal {
                        break;
                    }
                    // The keyboard rung presses keys into whatever holds
                    // focus; it is a fallback for a click that ran but had no
                    // effect. After a pixel rung that never ran, a stray
                    // Return would land in some other window — stop instead.
                    if rung == Rung::Pixel {
                        break;
                    }
                    continue;
                }
            };
            let mut result = result;
            if let Some(check) = preflight_check.as_ref() {
                let data = result.data.get_or_insert_with(|| serde_json::json!({}));
                if let Some(obj) = data.as_object_mut() {
                    obj.entry("preflight".to_string())
                        .or_insert_with(|| check.data_json());
                }
            }
            if let Err(e) = crate::budget::within(
                &budget,
                "recording the result's coordinate space",
                self.note_space_from_result(&result),
            )
            .await
            {
                tracing::debug!("result coordinate-space note skipped: {e}");
            }
            if let Err(e) = crate::budget::within(
                &budget,
                "noting where the pointer came to rest",
                self.note_pointer_rest(&action, &result),
            )
            .await
            {
                tracing::debug!("pointer-rest note skipped: {e}");
            }
            // A park that ran before this step is part of what happened to
            // the screen, so it travels in the result's structured data
            // rather than only in the log — a caller replaying the session
            // can see the pointer was moved on purpose.
            if let Some(point) = parked_at {
                let data = result.data.get_or_insert_with(|| serde_json::json!({}));
                if let Some(obj) = data.as_object_mut() {
                    obj.insert(
                        "pointer_parked".to_string(),
                        serde_json::json!({ "x": point.x, "y": point.y }),
                    );
                }
            }
            let mut driver_evidence = result
                .evidence
                .clone()
                .unwrap_or_else(|| crate::ActionEvidence::new(rung, ActionEffect::Unverifiable));
            driver_evidence.tried = tried.clone();
            if guarded {
                if driver_evidence.observation.is_none() {
                    driver_evidence.observation = dispatch_observation.clone();
                }
                if driver_evidence.mutation_epoch.is_none() {
                    driver_evidence.mutation_epoch = dispatch_epoch;
                }
                if driver_evidence.backend.is_none() {
                    driver_evidence.backend = dispatch_backend.clone();
                }
                if driver_evidence.dispatched.is_none() {
                    driver_evidence.dispatched = Some(true);
                }
                if driver_evidence.cleanup.is_none() {
                    driver_evidence.cleanup = Some(if isolation.is_isolated() {
                        CleanupState::Completed
                    } else {
                        CleanupState::NotNeeded
                    });
                }
                if driver_evidence
                    .cleanup
                    .is_some_and(|cleanup| !cleanup.blocks_new_input())
                {
                    self.complete_held_input().await;
                }
            }
            if driver_evidence
                .cleanup
                .is_some_and(|cleanup| cleanup.blocks_new_input())
            {
                let cleaned = self
                    .cleanup_after_failure("action left held input pending")
                    .await;
                driver_evidence.cleanup = Some(cleaned);
                if cleaned.blocks_new_input() {
                    driver_evidence.effect = ActionEffect::Unverifiable;
                    driver_evidence.escalation = None;
                    driver_evidence.recovery = Some(
                        "held-input cleanup is still pending or failed; resolve it and \
                         re-observe before any further input"
                            .to_string(),
                    );
                    tracing::warn!(
                        "held-input cleanup remains {} after action; reporting unverifiable",
                        cleaned.as_str()
                    );
                }
            }
            result.evidence = Some(driver_evidence.clone());
            self.note_preflight_outcome_with(
                &preflight_verdict,
                preflight_elapsed,
                &mut result,
                batch_meta,
            )
            .await;

            // Settle, then capture the state verification compares against.
            let settle_start = std::time::Instant::now();
            let (state_after, event_driven_settle) = if watch_screen {
                self.settle_and_capture(screenshot_before.as_ref(), &budget)
                    .await
            } else {
                (None, false)
            };
            // How long the screen took to stop changing is evidence about the
            // action: a step that settled instantly did nothing observable.
            let settle_ms = state_after
                .is_some()
                .then(|| settle_start.elapsed().as_millis() as u64);

            // A successor observation must still describe the same display
            // and app/window context. If the action or a racing window
            // change replaced the context, say so rather than treating the
            // frame as a continuation of the old context.
            if watch_screen {
                if let Some(before) = preflight_check.as_ref().and_then(|c| c.binding.as_ref()) {
                    if let Some(after) = self.adapter.observation_binding() {
                        if observation_context_changed(before, &after) {
                            tracing::warn!(
                                "successor observation context changed (before pid={:?} \
                                 window={:?} display={:?}; after pid={:?} window={:?} \
                                 display={:?})",
                                before.app_pid,
                                before.window_number,
                                before.display_id,
                                after.app_pid,
                                after.window_number,
                                after.display_id,
                            );
                            let data = result.data.get_or_insert_with(|| serde_json::json!({}));
                            if let Some(obj) = data.as_object_mut() {
                                obj.insert(
                                    "successor_context_changed".to_string(),
                                    serde_json::json!(true),
                                );
                            }
                        }
                    }
                }
            }

            // An unobserved action has nothing to verify against: no
            // baseline, no frame after, no tree. Saying `Unverifiable` is the
            // honest answer — the batch's last action is what gets observed.
            let (verification, diff, hint) = if self.config.verify && observed {
                self.verify_step_with_budget(
                    &action,
                    &result,
                    tree_before.as_deref(),
                    screenshot_before.as_ref(),
                    state_after.as_ref().map(|s| &s.screenshot),
                    state_after.as_ref(),
                    &budget,
                )
                .await?
            } else {
                (StepVerification::Unverifiable, None, None)
            };

            let mut evidence = score_evidence(verification, Some(&driver_evidence));
            // A tree-derived verdict outranks the pixel verdict: the screen
            // changed, but the field says only half the text arrived.
            if let Some(hint) = hint {
                evidence.effect = hint.effect;
                evidence.escalation = None;
                evidence.recovery = hint.recovery;
            }
            if evidence
                .cleanup
                .is_some_and(|cleanup| cleanup.blocks_new_input())
            {
                evidence.effect = ActionEffect::Unverifiable;
                evidence.escalation = None;
                evidence.retry = crate::RetryDisposition::Unsafe;
                if evidence.recovery.is_none() {
                    evidence.recovery = Some(
                        "resolve held-input cleanup and re-observe before retrying".to_string(),
                    );
                }
            }

            let keep_going = !last_rung
                && matches!(evidence.effect, ActionEffect::SuspectedNoop)
                && evidence.delivery != crate::DeliveryDisposition::DeliveryUncertain
                && evidence.mutation_may_have_occurred != Some(true);

            if keep_going {
                tracing::info!("{} had no visible effect; escalating", evidence.summary());
                tried.push(rung);
                continue;
            }

            // Both senses of the screen travel with the result: the tree for
            // structure, the screenshot for what the tree cannot describe.
            // Either alone is the failure mode this pairs away.
            if result.screenshot_after.is_none() {
                if let Some(state) = state_after.as_ref() {
                    result.screenshot_after = Some(state.screenshot.clone());
                }
            }

            let sensitive_after = state_after
                .as_ref()
                .map(|state| scan_sensitive(&state.ui_tree))
                .unwrap_or_default();
            self.record_sensitive(sensitive_after.clone()).await;

            result.evidence = Some(evidence.clone());
            let (rolled_back, reflection) = self
                .account(&action, &result, verification, evidence.effect)
                .await;

            let mut timing = StepTiming {
                perceive_ms,
                safety_ms,
                dispatch_ms,
                event_driven_settle,
                ..Default::default()
            };
            if let Some(check) = preflight_check.as_ref() {
                check.fill_timing(&mut timing);
            }
            return Ok(StepOutcome {
                action,
                result,
                verification,
                evidence: Some(evidence),
                state_after,
                // The baseline this rung was verified against: the last rung
                // that actually ran owns it.
                screenshot_before,
                diff,
                sensitive_before,
                sensitive_after,
                sensitive_target,
                reflection,
                snapshots_taken,
                rollback_snapshot_id: rollback_snapshot_id.clone(),
                rolled_back,
                settle_ms,
                budget: Some(budget.summary()),
                timing,
            });
        }

        let error = last_error.unwrap_or_else(|| {
            ComputerError::ToolFailed("no action rung could be executed".to_string())
        });

        // Every rung failed before delivering anything. When the reason is one
        // the caller can act on — a stale id, a missing permission — say so as
        // a refusal: the same request will be refused the same way, so the
        // model needs to change something, not retry.
        if let Some(recovery) = refusal_recovery(&error) {
            let mut evidence =
                crate::ActionEvidence::new(attempted.unwrap_or(Rung::Pixel), ActionEffect::Refused)
                    .with_delivery(crate::DeliveryDisposition::NotDelivered)
                    .with_recovery(recovery.to_string())
                    .with_tried(tried);
            evidence.escalation = None;
            let message = format!("refused: {error} — {recovery}");
            let mut result = ActionResult::error(message);
            result.evidence = Some(evidence.clone());
            // Nothing was delivered, so nothing was verified — but nothing
            // failed either. Recording a refusal as a verification failure
            // makes three refusals in a row roll back work that may be fine.
            let verification = StepVerification::Unverifiable;
            let (rolled_back, reflection) = self
                .account(&action, &result, verification, ActionEffect::Refused)
                .await;
            return Ok(StepOutcome {
                action,
                result,
                verification,
                evidence: Some(evidence),
                state_after: None,
                screenshot_before: None,
                diff: None,
                sensitive_before: Vec::new(),
                sensitive_after: self.sensitive_findings().await,
                sensitive_target: false,
                reflection,
                snapshots_taken,
                rollback_snapshot_id: rollback_snapshot_id.clone(),
                rolled_back,
                settle_ms: None,
                budget: Some(budget.summary()),
                timing: StepTiming::default(),
            });
        }

        // No rung could run, and none of them was a refusal: the ladder
        // failed for a reason retrying might fix (a timeout, a tool failure).
        // The evidence still travels — which rungs were tried, which was
        // last — because "nothing worked" without "what was tried" is what
        // makes a failure unactionable.
        let mut evidence =
            crate::ActionEvidence::new(attempted.unwrap_or(Rung::Pixel), ActionEffect::Refused)
                .with_delivery(crate::DeliveryDisposition::NotDelivered)
                .with_tried(tried);
        evidence.escalation = None;
        Err(ComputerError::NoRung {
            error: error.to_string(),
            evidence: Box::new(evidence),
        })
    }
}

/// Errors that can arrive after native input may already have been delivered.
/// A mutating dispatch error of this kind must not fall through to another
/// rung: the screen may have changed and retrying compounds it.
fn is_uncertain_mutation_error(error: &ComputerError) -> bool {
    matches!(
        error,
        ComputerError::Timeout
            | ComputerError::ToolFailed(_)
            | ComputerError::Other(_)
            // `dispatch` wraps the native call in the step budget; a timeout
            // there means the request was already in flight.
            | ComputerError::BudgetExhausted(_)
    )
}

/// Whether two observations are of different app/window/display contexts.
///
/// Only a positive change on both sides counts; an adapter that stopped
/// publishing a field is not evidence that the context changed.
fn observation_context_changed(
    before: &crate::ObservationBinding,
    after: &crate::ObservationBinding,
) -> bool {
    let changed = |a: Option<u64>, b: Option<u64>| matches!((a, b), (Some(a), Some(b)) if a != b);
    let pid_changed = matches!(
        (before.app_pid, after.app_pid),
        (Some(a), Some(b)) if a != b
    );
    let app_changed = match (before.app_name.as_deref(), after.app_name.as_deref()) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    };
    let display_changed = match (before.display_id.as_deref(), after.display_id.as_deref()) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    };
    pid_changed
        || app_changed
        || display_changed
        || changed(before.window_number, after.window_number)
}
