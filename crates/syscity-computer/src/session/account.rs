//! Failure accounting: counters, auto-rollback, reflection, and the refusal
//! outcome shared by every pre-dispatch boundary.

use super::*;

impl ComputerSession {
    /// Record an action that failed before it could be verified.
    ///
    /// Returns the new consecutive-failure count.
    pub async fn record_error(&self, message: &str) -> usize {
        let mut state = self.state.lock().await;
        state.step += 1;
        state.consecutive_failures += 1;
        state.last_verification = Some(StepVerification::Failed);
        state.last_error = Some(message.to_string());
        state.consecutive_failures
    }

    /// A refusal, as a step: nothing delivered, nothing failed.
    ///
    /// One constructor for every pre-dispatch refusal, so "the boundary said
    /// no" looks the same in the result, in the evidence and in the run
    /// timeline whichever boundary it was — a disabled control, an app that is
    /// not on the list. It counts through [`account`](Self::account) with
    /// `Refused`, which is what keeps it out of the auto-rollback threshold.
    pub(super) async fn refused_outcome(
        &self,
        action: DesktopAction,
        reason: &str,
        recovery: &str,
        snapshots_taken: usize,
        budget: &StepBudget,
    ) -> StepOutcome {
        let mut evidence = crate::ActionEvidence::new(Rung::AxAction, ActionEffect::Refused)
            .with_delivery(crate::DeliveryDisposition::NotDelivered)
            .with_recovery(recovery.to_string());
        evidence.escalation = None;
        let mut result = ActionResult::error(format!("refused: {reason} — {recovery}"));
        // Carry the refusal's evidence on the result too: StepRecord and the
        // checkpoint keep `result`, so an outcome-only evidence field made a
        // refused step look like `rung: None / effect: None` in traces.
        result.evidence = Some(evidence.clone());
        // Nothing was delivered, so nothing failed either; a refusal must not
        // count toward the auto-rollback threshold.
        let verification = StepVerification::Unverifiable;
        let (rolled_back, reflection) = self
            .account(&action, &result, verification, ActionEffect::Refused)
            .await;
        StepOutcome {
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
            rollback_snapshot_id: None,
            rolled_back,
            settle_ms: None,
            budget: Some(budget.summary()),
            timing: StepTiming::default(),
        }
    }

    /// A structured refusal that carries a stable refusal code, optional
    /// occluder and the app that would have received the action.
    ///
    /// Nothing was delivered, so the retry disposition is `Safe` and the step
    /// is accounted as `Refused`: it does not count toward auto-rollback.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn coded_refusal_outcome(
        &self,
        action: DesktopAction,
        code: &str,
        reason: &str,
        recovery: &str,
        rung: Rung,
        tried: Vec<Rung>,
        occluder: Option<crate::types::Occluder>,
        current_app: Option<String>,
        snapshots_taken: usize,
        budget: &StepBudget,
    ) -> StepOutcome {
        let mut evidence = crate::ActionEvidence::new(rung, ActionEffect::Refused)
            .with_delivery(crate::DeliveryDisposition::NotDelivered)
            .with_recovery(recovery.to_string())
            .with_tried(tried);
        if let Some(occluder) = occluder.clone() {
            evidence = evidence.with_occluder(occluder);
        }
        evidence.escalation = None;
        let mut data = serde_json::json!({
            "refusal_code": code,
            "reason": reason,
            "recovery": recovery,
        });
        if let Some(obj) = data.as_object_mut() {
            if let Some(occluder) = occluder.as_ref() {
                obj.insert(
                    "occluder".to_string(),
                    serde_json::to_value(occluder).unwrap_or_default(),
                );
            }
            if let Some(app) = current_app.as_ref() {
                obj.insert("current_app".to_string(), serde_json::json!(app));
            }
        }
        let mut result = ActionResult::error(format!("refused: {reason} — {recovery}"))
            .with_data(data)
            .with_evidence(evidence.clone());
        // The refusal is visible to a caller that only reads `result.data`;
        // `with_evidence` does not overwrite the fields inserted above.
        if let Some(obj) = result.data.as_mut().and_then(|d| d.as_object_mut()) {
            obj.insert("refusal_code".to_string(), serde_json::json!(code));
        }
        let verification = StepVerification::Unverifiable;
        let (rolled_back, reflection) = self
            .account(&action, &result, verification, ActionEffect::Refused)
            .await;
        StepOutcome {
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
            rollback_snapshot_id: None,
            rolled_back,
            settle_ms: None,
            budget: Some(budget.summary()),
            timing: StepTiming::default(),
        }
    }

    /// A preflight-refused step: nothing was dispatched, so nothing failed.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn preflight_refused_outcome(
        &self,
        action: DesktopAction,
        rung: Rung,
        refusal: PreflightRefusal,
        tried: Vec<Rung>,
        binding: Option<ObservationBinding>,
        epoch: u64,
        snapshots_taken: usize,
        budget: &StepBudget,
    ) -> StepOutcome {
        self.record_preflight_refusal(Some(refusal.clone())).await;
        let message = refusal.message();
        let recovery = refusal.recovery.clone();
        let reason = refusal.code.clone();
        let cleanup = if self.input_ready().await {
            CleanupState::NotNeeded
        } else {
            CleanupState::Pending
        };
        let mut evidence = crate::ActionEvidence::new(rung, ActionEffect::Refused)
            .with_delivery(crate::DeliveryDisposition::NotDelivered)
            .with_recovery(recovery.clone())
            .with_tried(tried)
            .with_preflight_refusal(refusal.clone())
            .with_observation(binding, epoch)
            .with_dispatched(false)
            .with_cleanup(cleanup);
        evidence.escalation = None;
        if let Some(occluder) = refusal.occluder {
            evidence.occluder = Some(occluder);
        }
        let mut result = ActionResult::error(message).with_data(serde_json::json!({
            "refusal_code": reason.clone(),
            "reason": reason,
            "recovery": recovery,
        }));
        result.evidence = Some(evidence.clone());
        let verification = StepVerification::Unverifiable;
        let (rolled_back, reflection) = self
            .account(&action, &result, verification, ActionEffect::Refused)
            .await;
        StepOutcome {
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
            rollback_snapshot_id: self.last_rollback_snapshot_id().await,
            rolled_back,
            settle_ms: None,
            budget: Some(budget.summary()),
            timing: StepTiming::default(),
        }
    }

    /// A mutating dispatch that errored or timed out after reaching the
    /// backend: side effects may have happened, so delivery is uncertain and
    /// retrying is unsafe until a fresh observation.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn uncertain_mutation_outcome(
        &self,
        action: DesktopAction,
        rung: Rung,
        error: ComputerError,
        safe_backend: Option<String>,
        binding: Option<ObservationBinding>,
        epoch: u64,
        tried: Vec<Rung>,
        snapshots_taken: usize,
        budget: &StepBudget,
    ) -> StepOutcome {
        let recovery = "the action may have partly happened — re-observe the screen before \
                        deciding whether to act again; do not retry blindly";
        let mut evidence = crate::ActionEvidence::new(rung, ActionEffect::Unverifiable)
            .with_uncertain_mutation(None)
            .with_recovery(recovery.to_string())
            .with_tried(tried)
            .with_observation(binding, epoch)
            .with_cleanup(CleanupState::Pending);
        if let Some(backend) = safe_backend {
            evidence = evidence.with_native_backend(backend);
        }
        evidence.escalation = None;
        let mut result = ActionResult::error(format!(
            "uncertain: mutation may have partly happened ({error}) — {recovery}"
        ))
        .with_data(serde_json::json!({ "uncertain": true }));
        result.evidence = Some(evidence.clone());
        let verification = StepVerification::Unverifiable;
        let (rolled_back, reflection) = self
            .account(&action, &result, verification, ActionEffect::Unverifiable)
            .await;
        StepOutcome {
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
            rollback_snapshot_id: self.last_rollback_snapshot_id().await,
            rolled_back,
            settle_ms: None,
            budget: Some(budget.summary()),
            timing: StepTiming::default(),
        }
    }

    /// Update failure counters, trigger auto-rollback, and reflect.
    pub(super) async fn account(
        &self,
        action: &DesktopAction,
        result: &ActionResult,
        verification: StepVerification,
        effect: ActionEffect,
    ) -> (bool, Option<FailureAnalysis>) {
        let mut reflection = None;
        let mut rolled_back = false;

        let (failures, attempt) = {
            let mut state = self.state.lock().await;
            state.step += 1;
            state.last_verification = Some(verification);
            match verification {
                StepVerification::Verified => {
                    state.consecutive_failures = 0;
                    state.rollback_triggered = false;
                    state.last_error = None;
                }
                StepVerification::Failed => {
                    state.consecutive_failures += 1;
                    state.last_error = Some(format!("verified failed ({})", effect.as_str()));
                }
                // Move no counter: counting it as a failure would roll back
                // work that may be fine; counting it as a success would reset
                // failures that were real.
                StepVerification::Unverifiable => {}
            }
            (state.consecutive_failures, state.consecutive_failures as u32)
        };

        // Share the action evidence with the rollback manager without tying
        // it to snapshots: file rollback stays independent, but the manager
        // keeps what each accounted action established.
        let observed_evidence = result
            .evidence
            .clone()
            .unwrap_or_else(|| score_evidence(verification, None));
        if let Some(ref mgr) = self.rollback_manager {
            let mut manager = mgr.lock().await;
            manager.record_action_evidence(observed_evidence);
        }

        if verification == StepVerification::Failed {
            let analysis = self.reflection.analyze_failure(
                &VerificationCriteria::Success,
                action,
                result,
                attempt,
            );
            reflection = Some(analysis);

            let should_rollback = {
                let mut state = self.state.lock().await;
                if failures >= self.config.auto_rollback_threshold && !state.rollback_triggered {
                    state.rollback_triggered = true;
                    true
                } else {
                    false
                }
            };
            if should_rollback {
                tracing::warn!("auto-rollback after {} consecutive failures", failures);
                if let Some(ref mgr) = self.rollback_manager {
                    let mut mgr = mgr.lock().await;
                    match mgr.rollback().await {
                        Ok(()) => {
                            rolled_back = true;
                            tracing::info!("auto-rollback completed");
                        }
                        Err(e) => tracing::error!("auto-rollback failed: {}", e),
                    }
                }
            }
        }

        // Refusals also feed reflection: the next decision should see why the
        // boundary said no and what recovery it asked for, without counting
        // the refusal as a failed action or triggering auto-rollback.
        if effect == ActionEffect::Refused && reflection.is_none() {
            reflection = Some(self.reflection.analyze_failure(
                &VerificationCriteria::Success,
                action,
                result,
                attempt,
            ));
        }

        (rolled_back, reflection)
    }
}

/// Combine what the screen showed with what the driver established.
///
/// The driver's `Confirmed` survives only when nothing contradicted it — a
/// failed diff means the action was delivered but had no visible effect, which
/// is `SuspectedNoop`, not `Confirmed`. And "the platform accepted the call"
/// is not `Confirmed` at all: a driver that reached the element but could not
/// observe what happened there says `DeliveredUnverified`, and the effect
/// stays `Unverifiable`. Nothing in this function may promote an unobserved
/// effect to a confirmed one.
pub fn score_evidence(
    verification: StepVerification,
    driver: Option<&crate::ActionEvidence>,
) -> crate::ActionEvidence {
    let rung = driver.map(|d| d.rung).unwrap_or(Rung::Pixel);
    let tried = driver.map(|d| d.tried.clone()).unwrap_or_default();
    let driver_effect = driver.map(|d| d.effect);
    let driver_delivery = driver.map(|d| d.delivery).unwrap_or_default();

    let effect = match verification {
        StepVerification::Verified => ActionEffect::Confirmed,
        StepVerification::Failed => match driver_effect {
            // The driver knows something the pixels do not: the action was
            // delivered and partly took, or never ran at all.
            Some(ActionEffect::Partial) => ActionEffect::Partial,
            Some(ActionEffect::Refused) => ActionEffect::Refused,
            _ => ActionEffect::SuspectedNoop,
        },
        StepVerification::Unverifiable => match driver_effect {
            // A driver that claims `Confirmed` without having observed the
            // effect is reporting a successful *call*, not a result. If it
            // also admitted it could not verify (`DeliveredUnverified`), the
            // honest effect is `Unverifiable`; keeping its `Confirmed` here is
            // how an ax rung that silently did nothing reads as done.
            // An unverified step has no observed effect. A driver saying
            // "Confirmed" is reporting a successful call, not a result, so it
            // must never become a confirmed effect here (this branch used to
            // keep `Confirmed` whenever delivery was not explicitly marked
            // DeliveredUnverified, contradicting the invariant above).
            Some(ActionEffect::Confirmed) => ActionEffect::Unverifiable,
            Some(ActionEffect::Partial) => ActionEffect::Partial,
            Some(ActionEffect::Refused) => ActionEffect::Refused,
            _ => ActionEffect::Unverifiable,
        },
    };

    // The delivery disposition follows the final effect: an effect that was
    // observed is a delivery that was verified, whatever the driver thought.
    let mut delivery = match effect {
        ActionEffect::Confirmed => crate::DeliveryDisposition::DeliveredVerified,
        ActionEffect::Refused => crate::DeliveryDisposition::NotDelivered,
        ActionEffect::SuspectedNoop | ActionEffect::Partial => {
            if driver_delivery == crate::DeliveryDisposition::NotDelivered {
                crate::DeliveryDisposition::NotDelivered
            } else {
                crate::DeliveryDisposition::DeliveredUnverified
            }
        }
        ActionEffect::Unverifiable => {
            if verification == StepVerification::Unverifiable
                && driver_effect == Some(ActionEffect::Confirmed)
            {
                crate::DeliveryDisposition::DeliveredUnverified
            } else {
                driver_delivery
            }
        }
    };

    let mutation_uncertain = driver.is_some_and(|d| {
        d.delivery == crate::DeliveryDisposition::DeliveryUncertain
            || d.mutation_may_have_occurred == Some(true)
    });
    if mutation_uncertain {
        delivery = crate::DeliveryDisposition::DeliveryUncertain;
    }

    let escalation = match (effect, rung) {
        // Partial and Refused never escalate: one already changed the screen,
        // the other never ran; another rung either doubles or repeats.
        (ActionEffect::Confirmed | ActionEffect::Partial | ActionEffect::Refused, _) => None,
        (ActionEffect::SuspectedNoop, Rung::AxAction) => Some(Escalation::Px),
        (ActionEffect::SuspectedNoop, Rung::Pixel) => Some(Escalation::Foreground),
        (ActionEffect::SuspectedNoop, Rung::Keyboard) => Some(Escalation::Page),
        // The page is the last rung there is.
        (ActionEffect::SuspectedNoop, Rung::Page) => None,
        // A pixel click we could not check may simply have gone to a window
        // that was not frontmost.
        (ActionEffect::Unverifiable, Rung::Pixel) => Some(Escalation::Foreground),
        (ActionEffect::Unverifiable, _) => None,
    };

    let mut evidence = crate::ActionEvidence {
        rung,
        effect,
        delivery,
        retry: delivery.retry(),
        escalation,
        tried,
        recovery: driver.and_then(|d| d.recovery.clone()),
        occluder: driver.and_then(|d| d.occluder.clone()),
        cleanup: driver.and_then(|d| d.cleanup),
        dispatched: driver.and_then(|d| d.dispatched),
        mutation_may_have_occurred: driver.and_then(|d| d.mutation_may_have_occurred),
        accepted_prefix: driver.and_then(|d| d.accepted_prefix),
        backend: driver.and_then(|d| d.backend.clone()),
        preflight_refusal: driver.and_then(|d| d.preflight_refusal.clone()),
        observation: driver.and_then(|d| d.observation.clone()),
        mutation_epoch: driver.and_then(|d| d.mutation_epoch),
        held_input: driver.and_then(|d| d.held_input.clone()),
        rollback_snapshot_id: driver.and_then(|d| d.rollback_snapshot_id.clone()),
    };
    // An adapter that admitted the delivery outcome is uncertain is never
    // upgraded to a confirmed delivery by a missing observation and is never
    // marked safe to retry. Its escalation disposition is still scored from
    // the rung/effect above: a pixel delivery that may have landed has no
    // safer fallback, which the escalation ceiling reports instead of
    // pretending the outcome is known.
    if driver_delivery == crate::DeliveryDisposition::DeliveryUncertain
        && evidence.effect != ActionEffect::Refused
    {
        if evidence.effect != ActionEffect::Confirmed {
            evidence.effect = ActionEffect::Unverifiable;
        }
        evidence.delivery = crate::DeliveryDisposition::DeliveryUncertain;
        evidence.retry = crate::RetryDisposition::Unsafe;
    }
    evidence
}
