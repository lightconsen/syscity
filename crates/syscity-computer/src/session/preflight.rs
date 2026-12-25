//! Session-side observation binding and action preflight.
//!
//! An action is planned against an observation — a screenshot or tree read —
//! and the screen can change between that observation and the dispatch: a
//! dialog opens over the point, focus moves to another app, a window is
//! replaced, the display scale changes. This module keeps the session's view
//! of the observation binding and the mutation epoch, asks the adapter to
//! preflight the action with a bounded timeout, and turns a refusal into a
//! structured outcome that never reaches the adapter's `execute`.
//!
//! Everything here is additive and defaulted at the adapter trait: an adapter
//! that does not publish a binding or implement `preflight` keeps the old
//! behaviour (`Proceed`), and the session does not refuse its actions for a
//! missing binding it never promised.

use super::*;
use crate::{
    PreflightBackend, PreflightCode, PreflightRefusal, PreflightRequest, PreflightResult,
    PreflightVerdict,
};

/// What a preflight check decided, with the timing and backend telemetry the
/// step reports.
#[derive(Debug, Clone)]
pub(crate) struct PreflightCheck {
    pub(super) verdict: PreflightVerdict,
    pub(super) backend: PreflightBackend,
    pub(super) elapsed_ms: u64,
    pub(super) result: PreflightResult,
    pub(super) code: Option<PreflightCode>,
    /// The observation binding the check ran against, when the adapter
    /// published one.
    pub(super) binding: Option<crate::ObservationBinding>,
}

impl PreflightCheck {
    pub(super) fn refused(&self) -> Option<&PreflightRefusal> {
        match &self.verdict {
            PreflightVerdict::Refused(refusal) => Some(refusal),
            PreflightVerdict::Proceed => None,
        }
    }

    /// Fill the preflight fields of a step's timing record.
    pub(super) fn fill_timing(&self, timing: &mut StepTiming) {
        timing.preflight_ms = Some(self.elapsed_ms);
        timing.preflight_result = Some(self.result);
        timing.preflight_backend = Some(self.backend);
        timing.preflight_code = self.code;
    }

    /// The summary written into tool/result data.
    pub(super) fn data_json(&self) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        obj.insert("result".to_string(), serde_json::json!(self.result));
        obj.insert("backend".to_string(), serde_json::json!(self.backend.as_str()));
        obj.insert("elapsed_ms".to_string(), serde_json::json!(self.elapsed_ms));
        if let Some(code) = self.code {
            obj.insert("code".to_string(), serde_json::json!(code.as_str()));
        }
        if let Some(refusal) = self.refused() {
            obj.insert("code".to_string(), serde_json::json!(refusal.code));
            obj.insert("recovery".to_string(), serde_json::json!(refusal.recovery));
            if let Some(app) = &refusal.current_app {
                obj.insert("current_app".to_string(), serde_json::json!(app));
            }
            if let Some(occluder) = &refusal.occluder {
                obj.insert(
                    "occluder".to_string(),
                    serde_json::to_value(occluder).unwrap_or_default(),
                );
            }
        }
        serde_json::Value::Object(obj)
    }
}

/// Whether an action must be planned against a fresh observation before it
/// may be dispatched.
///
/// Read-only actions and file/process queries do not move the screen or the
/// pointer, so a refusal for a stale observation in front of them would only
/// prevent the caller from re-observing. Every input and window action does.
pub(super) fn action_needs_fresh_observation(action: &DesktopAction) -> bool {
    matches!(
        action,
        DesktopAction::Click { .. }
            | DesktopAction::DoubleClick { .. }
            | DesktopAction::Semantic { .. }
            | DesktopAction::Hover { .. }
            | DesktopAction::PointerMove { .. }
            | DesktopAction::Type { .. }
            | DesktopAction::KeyPress { .. }
            | DesktopAction::Scroll { .. }
            | DesktopAction::Drag { .. }
            | DesktopAction::LaunchApp { .. }
            | DesktopAction::ActivateWindow { .. }
            | DesktopAction::CloseWindow { .. }
            | DesktopAction::MoveWindow { .. }
            | DesktopAction::ResizeWindow { .. }
            | DesktopAction::MinimizeWindow { .. }
            | DesktopAction::MaximizeWindow { .. }
    )
}

/// Whether a dispatch error leaves open the possibility that the action
/// reached the system and did something.
///
/// A timeout, a budget spent while waiting for the dispatch, or a tool that
/// reported failure without saying it never ran are the cases where retrying
/// blindly can double an effect. An explicit unsupported/refused answer from
/// before dispatch is not one of them.
pub(crate) fn error_may_have_dispatched(error: &ComputerError) -> bool {
    matches!(
        error,
        ComputerError::Timeout
            | ComputerError::ToolFailed(_)
            | ComputerError::BudgetExhausted(_)
            | ComputerError::KillFailed(_)
            | ComputerError::ScreenshotFailed(_)
            | ComputerError::Other(_)
    )
}

/// Whether an action could have a side effect at all.
///
/// A timeout on a pure read is a failed read, not an uncertain mutation.
pub(crate) fn action_has_side_effects(action: &DesktopAction) -> bool {
    !matches!(
        action,
        DesktopAction::Screenshot { .. }
            | DesktopAction::ReadUiTree { .. }
            | DesktopAction::ListWindows
            | DesktopAction::GetWindowGeometry { .. }
            | DesktopAction::ListProcesses { .. }
            | DesktopAction::GetSystemStatus
            | DesktopAction::ClipboardGet
            | DesktopAction::Wait { .. }
    )
}

impl ComputerSession {
    /// Read the adapter's current binding and synchronise the session's
    /// epoch bookkeeping with it.
    ///
    /// Returns `(binding, observation_epoch, mutation_epoch)`. A binding the
    /// adapter publishes for the first time (or one whose sequence changed)
    /// is stamped with the current mutation epoch; an adapter that publishes
    /// no binding clears the remembered one and lets the next fresh binding
    /// start a new generation.
    pub(super) async fn sync_observation_binding(
        &self,
    ) -> (Option<crate::ObservationBinding>, u64, u64) {
        let published = self.adapter.observation_binding();
        let adapter_epoch = self.adapter.mutation_epoch();
        let mut state = self.state.lock().await;
        // An adapter that tracks its own mutation epoch (the native X11
        // backend, restored tracker snapshots) participates in the same
        // monotonic epoch sequence: never let the session's count lag behind
        // what the backend observed.
        state.mutation_epoch = state.mutation_epoch.max(adapter_epoch);
        state.observation = published.clone();
        state.retained_observation = published.clone();
        let mutation_epoch = state.mutation_epoch;
        let observation_epoch = match &published {
            Some(binding) => {
                let changed = state.last_binding.as_ref() != Some(binding);
                if changed {
                    state.last_binding = Some(binding.clone());
                    state.observation_epoch = state.observation_epoch.saturating_add(1);
                    state.binding_mutation_epoch = mutation_epoch;
                }
                state.binding_mutation_epoch
            }
            None => {
                state.last_binding = None;
                state.binding_mutation_epoch = mutation_epoch;
                mutation_epoch
            }
        };
        (published, observation_epoch, mutation_epoch)
    }

    /// Build the preflight decision for an action already admitted as part of
    /// a batch. The batch admission validated the observation once; this only
    /// reports the admission's recorded refusal (if any) and checks live input
    /// readiness without re-asking the adapter.
    pub(super) async fn check_batch_preflight(
        &self,
        batch: &BatchPreflight,
        elapsed_ms: u64,
    ) -> PreflightCheck {
        let binding = self.observation_binding().await;
        let backend = preflight_backend(binding.as_ref());
        if let Some(refusal) = batch.refusal.clone() {
            let code = crate::PreflightCode::from_code(&refusal.code);
            let result = if refusal.code == "preflight_error" {
                PreflightResult::Error
            } else {
                PreflightResult::Refused
            };
            return PreflightCheck {
                verdict: PreflightVerdict::Refused(refusal),
                backend,
                elapsed_ms,
                result,
                code: Some(code),
                binding,
            };
        }
        if !self.adapter.input_ready() {
            let refusal = PreflightRefusal::new(
                crate::PreflightRefusalCode::InputNotReady,
                "a previous input cleanup is pending or failed; input is blocked",
            );
            return PreflightCheck {
                verdict: PreflightVerdict::Refused(refusal),
                backend,
                elapsed_ms,
                result: PreflightResult::Refused,
                code: Some(crate::PreflightCode::InputNotReady),
                binding,
            };
        }
        PreflightCheck {
            verdict: PreflightVerdict::Proceed,
            backend,
            elapsed_ms,
            result: PreflightResult::Proceed,
            code: None,
            binding,
        }
    }

    /// Run the adapter's preflight for one rung under the step budget.
    ///
    /// The returned check is always safe to act on: adapter errors become a
    /// refusal (`permission_missing` for permission errors, `preflight_error`
    /// otherwise), and a session-level epoch mismatch overrides every answer
    /// except a permission refusal so permissions keep priority in the
    /// documented order.
    pub(super) async fn check_preflight(
        &self,
        action: &DesktopAction,
        rung: Rung,
        budget: &StepBudget,
    ) -> PreflightCheck {
        let start = std::time::Instant::now();
        let (binding, observation_epoch, mutation_epoch) = self.sync_observation_binding().await;
        let backend = preflight_backend(binding.as_ref());
        let needs_fresh = action_needs_fresh_observation(action);
        let target = self.preflight_request_target(action).await;
        let sensitive = target
            .as_ref()
            .and_then(|target| target.element.as_ref())
            .is_some_and(|element| element.protected);
        let expected_epoch = if needs_fresh && binding.is_some() {
            observation_epoch
        } else {
            mutation_epoch
        };
        let mut req = crate::PreflightRequest::new(action.clone(), expected_epoch)
            .with_target(target)
            .with_binding(binding.clone())
            .with_rung(rung)
            .with_delivery(self.config.delivery)
            .with_sensitive(sensitive)
            .with_session_id(self.preflight_session_id());
        req.current_epoch = Some(mutation_epoch);

        let adapter_result = if self.adapter.native_preflight_supported() {
            crate::budget::within(budget, "the action preflight", self.adapter.preflight(&req))
                .await
        } else {
            Ok(Ok(PreflightVerdict::Proceed))
        };

        let elapsed_ms = start.elapsed().as_millis() as u64;
        let mut check = match adapter_result {
            Ok(Ok(PreflightVerdict::Proceed)) => PreflightCheck {
                verdict: PreflightVerdict::Proceed,
                backend,
                elapsed_ms,
                result: PreflightResult::Proceed,
                code: None,
                binding: binding.clone(),
            },
            Ok(Ok(PreflightVerdict::Refused(refusal))) => {
                let code = PreflightCode::from_code(&refusal.code);
                PreflightCheck {
                    verdict: PreflightVerdict::Refused(refusal),
                    backend,
                    elapsed_ms,
                    result: PreflightResult::Refused,
                    code: Some(code),
                    binding: binding.clone(),
                }
            }
            Ok(Err(error)) => {
                let (code, refusal_code, recovery, error_result) =
                    refusal_for_error(&error, backend);
                PreflightCheck {
                    verdict: PreflightVerdict::Refused(crate::PreflightRefusal::new(
                        refusal_code,
                        recovery,
                    )),
                    backend,
                    elapsed_ms,
                    result: error_result,
                    code: Some(code),
                    binding: binding.clone(),
                }
            }
            Err(error) => {
                // The budget ran out while the preflight was running. Treat
                // it as a refusal, not a dispatch: the screen was not checked.
                let recovery = format!(
                    "the action preflight ran out of the step's time budget ({error}) — \
                     re-observe and retry with a larger budget; the action was not sent"
                );
                PreflightCheck {
                    verdict: PreflightVerdict::Refused(crate::PreflightRefusal::new(
                        "preflight_error",
                        recovery,
                    )),
                    backend,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    result: PreflightResult::Error,
                    code: Some(PreflightCode::Error),
                    binding: binding.clone(),
                }
            }
        };

        // Permissions outrank an epoch mismatch, so a missing grant is named
        // as itself rather than hidden behind "stale observation". Any other
        // answer — Proceed or a weaker refusal — is overridden by a mutated
        // epoch because the observation the action was planned against is
        // demonstrably old.
        if needs_fresh
            && binding.is_some()
            && observation_epoch < mutation_epoch
            && !check
                .refused()
                .is_some_and(|r| r.code == "permission_missing")
        {
            let recovery = "the screen changed after this observation (another action was \
                            dispatched) — re-observe with a screenshot or UI-tree read and \
                            re-plan against a fresh snapshot; the action was not sent";
            check = PreflightCheck {
                verdict: PreflightVerdict::Refused(crate::PreflightRefusal::new(
                    "stale_observation",
                    recovery,
                )),
                backend,
                elapsed_ms: check.elapsed_ms,
                result: PreflightResult::Refused,
                code: Some(PreflightCode::StaleObservation),
                binding: check.binding,
            };
        }
        check
    }

    /// Build the evidence for a preflight refusal.
    pub(super) fn preflight_refusal_evidence(
        rung: Rung,
        refusal: &crate::PreflightRefusal,
        tried: &[Rung],
    ) -> crate::ActionEvidence {
        let mut evidence = crate::ActionEvidence::new(rung, ActionEffect::Refused)
            .with_delivery(crate::DeliveryDisposition::NotDelivered)
            .with_recovery(refusal.recovery.clone())
            .with_tried(tried.to_vec());
        evidence.escalation = None;
        if let Some(occluder) = refusal.occluder.clone() {
            evidence = evidence.with_occluder(occluder);
        }
        evidence
    }

    /// Build the result payload for a refused preflight.
    pub(super) fn preflight_refusal_result(
        check: &PreflightCheck,
        refusal: &crate::PreflightRefusal,
        evidence: &crate::ActionEvidence,
    ) -> ActionResult {
        let message = refusal.message();
        let mut data = serde_json::Map::new();
        data.insert("refusal_code".to_string(), serde_json::json!(refusal.code));
        data.insert("reason".to_string(), serde_json::json!(refusal.code));
        data.insert("recovery".to_string(), serde_json::json!(refusal.recovery));
        if let Some(app) = &refusal.current_app {
            data.insert("current_app".to_string(), serde_json::json!(app));
        }
        if let Some(occluder) = &refusal.occluder {
            data.insert("occluder".to_string(), serde_json::to_value(occluder).unwrap_or_default());
        }
        data.insert("preflight".to_string(), check.data_json());
        let result = ActionResult::error(message).with_data(serde_json::Value::Object(data));
        result.with_evidence(evidence.clone())
    }

    /// The latest observation binding recorded for this session.
    pub async fn current_observation(&self) -> Option<ObservationBinding> {
        self.state.lock().await.retained_observation.clone()
    }

    /// Monotonic epoch of recorded observation bindings.
    pub async fn observation_epoch(&self) -> u64 {
        self.state.lock().await.observation_epoch
    }

    /// Resolve the action's target for preflight, including bare coordinate
    /// targets which have no accessibility element to resolve.
    async fn preflight_request_target(&self, action: &DesktopAction) -> Option<ActionTarget> {
        if let Some(target) = self.preflight_target(action).await {
            return Some(target);
        }
        coordinate_target_point(action).map(|point| ActionTarget::point(point.x, point.y))
    }

    /// The desktop session id the request carries, when configured.
    fn preflight_session_id(&self) -> Option<String> {
        if self.config.conversation_id.is_empty() {
            None
        } else {
            Some(self.config.conversation_id.clone())
        }
    }

    /// Build the preflight request for one rung. The adapter may resolve a
    /// semantic element to its bounds and point; failing to resolve does not
    /// invent geometry.
    #[allow(dead_code)]
    pub(super) async fn preflight_request_for(
        &self,
        action: &DesktopAction,
        rung: Rung,
        _tree: Option<&[UiElement]>,
        sensitive: bool,
    ) -> PreflightRequest {
        if let Some(binding) = self.adapter.observation_binding() {
            self.record_observation(Some(binding)).await;
        }
        let binding = self.observation_binding().await;
        let mut request = self
            .preflight_request_with_observation(action, rung, sensitive, binding)
            .await;
        if request.target.is_none() {
            if let DesktopAction::PointerMove { to } = action {
                request.target = Some(ActionTarget::point(to.x, to.y));
            }
        }
        request
    }

    /// Build a preflight request against an explicit observation binding.
    /// Batch admission uses one shared binding for every action so a later
    /// dispatch cannot silently move the plan to a newer observation.
    pub(super) async fn preflight_request_with_observation(
        &self,
        action: &DesktopAction,
        rung: Rung,
        sensitive: bool,
        binding: Option<ObservationBinding>,
    ) -> PreflightRequest {
        let target = self.preflight_request_target(action).await;
        let sensitive = sensitive
            || target.as_ref().is_some_and(|target| {
                target
                    .element
                    .as_ref()
                    .is_some_and(|element| element.protected)
                    || self.adapter.target_protected(Some(target))
            });
        let (binding_mutation_epoch, mutation_epoch) = {
            let state = self.state.lock().await;
            (state.binding_mutation_epoch, state.mutation_epoch)
        };
        let expected_epoch = if action_needs_fresh_observation(action) && binding.is_some() {
            binding_mutation_epoch
        } else {
            mutation_epoch
        };
        PreflightRequest {
            action: action.clone(),
            target,
            binding,
            expected_epoch,
            current_epoch: Some(mutation_epoch),
            delivery: self.config.delivery,
            rung: Some(rung),
            session_id: self.preflight_session_id(),
            sensitive,
        }
    }

    /// Whether the adapter's provider layer marks the action's element target
    /// password/protected. Used for the session-side half of the double
    /// refusal, before any input/UIA dispatch.
    pub(super) async fn provider_protected_target(&self, action: &DesktopAction) -> bool {
        let target = match action {
            DesktopAction::Click { target, .. }
            | DesktopAction::DoubleClick { target, .. }
            | DesktopAction::Type { target: Some(target), .. }
            | DesktopAction::Scroll { target, .. }
            | DesktopAction::Semantic { target, .. }
            | DesktopAction::Drag { from: target, .. } => {
                self.adapter.resolve_target(target).await.ok()
            }
            _ => None,
        };
        target
            .as_ref()
            .is_some_and(|target| self.adapter.target_protected(Some(target)))
    }

    /// Attach preflight timing, verdict and backend diagnostics to the result.
    /// Batch and observation context are included when the action was admitted
    /// as part of a batch.
    pub(super) async fn note_preflight_outcome_with(
        &self,
        verdict: &PreflightVerdict,
        elapsed_ms: u64,
        result: &mut ActionResult,
        batch: Option<(usize, &'static str, u64)>,
    ) {
        let evidence_backend = result
            .evidence
            .as_ref()
            .and_then(|evidence| evidence.backend.clone());
        let (observed_epoch, binding) = {
            let state = self.state.lock().await;
            (state.observation_epoch, state.observation.clone())
        };
        let backend = preflight_backend(binding.as_ref());
        let refusal = verdict.refusal();
        let result_label = match refusal {
            None => "proceed",
            Some(refusal) if refusal.code == "preflight_error" => "error",
            Some(_) => "refused",
        };
        let code = refusal.map(|refusal| crate::PreflightCode::from_code(&refusal.code));
        let mut payload = serde_json::json!({
            "verdict": match verdict {
                PreflightVerdict::Proceed => "proceed",
                PreflightVerdict::Refused(_) => "refuse",
            },
            "result": result_label,
            "backend": backend.as_str(),
            "elapsed_ms": elapsed_ms,
            "observation_epoch": observed_epoch,
        });
        if let Some(object) = payload.as_object_mut() {
            if let Some(backend) = evidence_backend {
                object.insert("native_backend".to_string(), serde_json::json!(backend));
            }
            if let Some((index, lane, epoch)) = batch {
                object.insert("batch_index".to_string(), serde_json::json!(index));
                object.insert("batch_lane".to_string(), serde_json::json!(lane));
                object.insert("batch_observation_epoch".to_string(), serde_json::json!(epoch));
            }
            if let PreflightVerdict::Refused(refusal) = verdict {
                if let Some(code) = code {
                    object.insert("code".to_string(), serde_json::json!(code.as_str()));
                }
                object.insert("refusal_code".to_string(), serde_json::json!(refusal.code));
                object.insert("recovery".to_string(), serde_json::json!(refusal.recovery));
                if !refusal.detail.is_empty() {
                    object.insert("detail".to_string(), serde_json::json!(refusal.detail));
                }
                if let Some(occluder) = &refusal.occluder {
                    object.insert(
                        "occluder".to_string(),
                        serde_json::to_value(occluder).unwrap_or_default(),
                    );
                }
                if let Some(app) = &refusal.current_app {
                    object.insert("current_app".to_string(), serde_json::json!(app));
                }
            }
        }
        let data = result.data.get_or_insert_with(|| serde_json::json!({}));
        if let Some(object) = data.as_object_mut() {
            object.insert("preflight".to_string(), payload);
        }
        if matches!(verdict, PreflightVerdict::Proceed) {
            self.state.lock().await.last_preflight_refusal = None;
        }
    }

    /// Admit a batch against one observation and one desktop-input lane.
    ///
    /// Every action is preflighted before the first one dispatches. The
    /// session keeps the admission around so the loop executes the admitted
    /// prefix without asking the adapter to validate again against an
    /// observation the first action already changed. Refusals stop admission
    /// at the first action they apply to; the loop marks everything after it
    /// `not_run` instead of dispatching.
    pub async fn admit_batch(&self, actions: &[DesktopAction]) -> BatchAdmission {
        let mut admission = BatchAdmission {
            admitted: true,
            ..BatchAdmission::default()
        };
        if actions.is_empty() {
            return admission;
        }
        if let Some(binding) = self.adapter.observation_binding() {
            self.record_observation(Some(binding)).await;
        }
        let (binding, epoch) = {
            let state = self.state.lock().await;
            (state.observation.clone(), state.observation_epoch)
        };
        admission.observation = binding.clone();
        admission.observation_epoch = epoch;

        let Some(lane) = batch_lane(&actions[0]) else {
            return self
                .batch_lane_refusal(actions, 0, None, epoch, binding, "is not on a batchable lane")
                .await;
        };
        admission.lane = Some(lane.to_string());
        let budget = self.step_budget();
        for (index, action) in actions.iter().enumerate() {
            let Some(action_lane) = batch_lane(action) else {
                return self
                    .batch_lane_refusal(
                        actions,
                        index,
                        Some(lane),
                        epoch,
                        binding,
                        "is not batchable",
                    )
                    .await;
            };
            if action_lane != lane {
                return self
                    .batch_lane_refusal(
                        actions,
                        index,
                        Some(lane),
                        epoch,
                        binding,
                        "switches batch lane",
                    )
                    .await;
            }
            let rung = self
                .ladder_for(action)
                .await
                .first()
                .copied()
                .unwrap_or(Rung::Pixel);
            let protected = self.provider_protected_target(action).await;
            let request = self
                .preflight_request_with_observation(action, rung, protected, binding.clone())
                .await;
            let verdict = match crate::budget::within(
                &budget,
                "the native batch preflight",
                self.adapter.preflight(&request),
            )
            .await
            {
                Ok(Ok(verdict)) => verdict,
                Ok(Err(error)) => PreflightVerdict::Refused(PreflightRefusal::new(
                    crate::PreflightRefusalCode::BackendUnavailable,
                    format!("batch preflight failed: {error}"),
                )),
                Err(error) => PreflightVerdict::Refused(PreflightRefusal::new(
                    crate::PreflightRefusalCode::BackendUnavailable,
                    format!("batch preflight did not finish within the step budget: {error}"),
                )),
            };
            if let PreflightVerdict::Refused(refusal) = verdict {
                admission.admitted = false;
                admission.refused_index = Some(index);
                admission.refusal = Some(refusal.clone());
                admission.detail = (!refusal.detail.is_empty()).then(|| refusal.detail.clone());
                let mut state = self.state.lock().await;
                state.batch_plan = Some(BatchPlan {
                    actions: actions.to_vec(),
                    next_index: 0,
                    refusal_at: Some((index, refusal)),
                    observation: binding,
                    observation_epoch: epoch,
                    lane,
                });
                state.batch_admission = Some(admission.clone());
                return admission;
            }
        }
        let mut state = self.state.lock().await;
        state.batch_plan = Some(BatchPlan {
            actions: actions.to_vec(),
            next_index: 0,
            refusal_at: None,
            observation: binding,
            observation_epoch: epoch,
            lane,
        });
        state.batch_admission = Some(admission.clone());
        admission
    }

    async fn batch_lane_refusal(
        &self,
        actions: &[DesktopAction],
        index: usize,
        expected_lane: Option<&'static str>,
        epoch: u64,
        binding: Option<ObservationBinding>,
        why: &str,
    ) -> BatchAdmission {
        let detail = format!(
            "action {} ({}) {why}; a batch must use one desktop-input lane",
            index,
            actions
                .get(index)
                .map(Self::preflight_action_name)
                .unwrap_or_default()
        );
        let refusal =
            PreflightRefusal::new(crate::PreflightRefusalCode::BackendUnavailable, detail.clone());
        let admission = BatchAdmission {
            admitted: false,
            refused_index: Some(index),
            refusal: Some(refusal.clone()),
            detail: Some(detail),
            observation: binding.clone(),
            observation_epoch: epoch,
            lane: expected_lane.map(str::to_string),
        };
        let mut state = self.state.lock().await;
        state.batch_plan = Some(BatchPlan {
            actions: actions.to_vec(),
            next_index: 0,
            refusal_at: Some((index, refusal)),
            observation: binding,
            observation_epoch: epoch,
            lane: expected_lane.unwrap_or("invalid"),
        });
        state.batch_admission = Some(admission.clone());
        admission
    }

    /// Consume the batch admission entry matching this action. A mismatched
    /// action clears the plan and falls back to ordinary per-action preflight.
    pub(super) async fn take_batch_preflight(
        &self,
        action: &DesktopAction,
    ) -> Option<BatchPreflight> {
        let mut state = self.state.lock().await;
        let plan = state.batch_plan.as_mut()?;
        let Some(expected) = plan.actions.get(plan.next_index) else {
            state.batch_plan = None;
            return None;
        };
        if expected != action {
            state.batch_plan = None;
            return None;
        }
        let index = plan.next_index;
        plan.next_index += 1;
        let refusal = plan
            .refusal_at
            .as_ref()
            .filter(|(at, _)| *at == index)
            .map(|(_, refusal)| refusal.clone());
        let context = BatchPreflight {
            index,
            lane: plan.lane,
            observation_epoch: plan.observation_epoch,
            refusal,
        };
        if plan.next_index >= plan.actions.len()
            || plan.refusal_at.as_ref().map(|(at, _)| *at) == Some(index)
        {
            state.batch_plan = None;
        }
        Some(context)
    }

    /// Current batch admission result, if a batch is active or just ran.
    pub async fn batch_admission(&self) -> Option<BatchAdmission> {
        self.state.lock().await.batch_admission.clone()
    }

    /// Forget any active batch admission. Called when a batch ends, including
    /// on refusal or error, so the next independent step runs a fresh
    /// observation-bound preflight.
    pub async fn clear_batch_admission(&self) {
        let mut state = self.state.lock().await;
        state.batch_plan = None;
        state.batch_admission = None;
    }

    /// Snapshot the runtime observation and held-input state for a checkpoint.
    ///
    /// The owner metadata names the session/run/step so a later recovery can
    /// match a pending cleanup or target lock to the action that left it.
    pub async fn runtime_checkpoint_state(
        &self,
        run_id: Option<String>,
    ) -> crate::run_store::RunRuntimeState {
        let (observation, observation_epoch, step) = {
            let state = self.state.lock().await;
            (state.retained_observation.clone(), state.observation_epoch, state.step)
        };
        let input_cleanup = self.adapter.cleanup_state();
        let held_input_pending = !self.adapter.input_ready() || input_cleanup.blocks_new_input();
        let session_id = if self.config.conversation_id.is_empty() {
            None
        } else {
            Some(self.config.conversation_id.clone())
        };
        let input_owner = held_input_pending.then(|| {
            let mut owner = crate::platform_tools::target_lock::TargetOwner::local(session_id);
            if let Some(run_id) = run_id {
                owner = owner.with_run(run_id);
            }
            owner.with_step(step)
        });
        crate::run_store::RunRuntimeState {
            observation,
            observation_epoch,
            input_cleanup,
            held_input_pending,
            input_owner,
        }
    }

    /// Attach the refusal's structured fields to the result payload and
    /// remember it on the session.
    pub(super) async fn note_preflight_refusal(
        &self,
        refusal: &PreflightRefusal,
        result: &mut ActionResult,
    ) {
        self.state.lock().await.last_preflight_refusal = Some(refusal.clone());
        let data = result.data.get_or_insert_with(|| serde_json::json!({}));
        if let Some(obj) = data.as_object_mut() {
            obj.insert(
                "preflight_refusal".to_string(),
                serde_json::to_value(refusal).unwrap_or_default(),
            );
            obj.insert("refusal_code".to_string(), serde_json::json!(refusal.code));
            obj.insert(
                "refusal_requires_reobserve".to_string(),
                serde_json::json!(refusal_requires_reobserve(refusal.code.as_str())),
            );
        }
    }

    /// Structured refusal when live input is blocked by a pending or failed
    /// held-input cleanup. The adapter is never asked to preflight or dispatch
    /// while input is blocked.
    pub(super) async fn input_not_ready_outcome(
        &self,
        action: DesktopAction,
        rung: Rung,
        tried: Vec<Rung>,
        snapshots_taken: usize,
        budget: &StepBudget,
    ) -> StepOutcome {
        let (binding, _observation_epoch, mutation_epoch) = self.sync_observation_binding().await;
        let refusal = PreflightRefusal::new(
            crate::PreflightRefusalCode::InputNotReady,
            "a previous input cleanup is pending or failed; input is blocked",
        );
        let backend = preflight_backend(binding.as_ref());
        let check = PreflightCheck {
            verdict: PreflightVerdict::Refused(refusal.clone()),
            backend,
            elapsed_ms: 0,
            result: PreflightResult::Refused,
            code: Some(PreflightCode::InputNotReady),
            binding: binding.clone(),
        };
        let evidence = Self::preflight_refusal_evidence(rung, &refusal, &tried)
            .with_preflight_refusal(refusal.clone())
            .with_observation(binding, mutation_epoch)
            .with_dispatched(false)
            .with_cleanup(CleanupState::Pending);
        let mut result = Self::preflight_refusal_result(&check, &refusal, &evidence);
        self.note_preflight_refusal(&refusal, &mut result).await;
        self.note_preflight_outcome_with(&check.verdict, 0, &mut result, None)
            .await;
        let (rolled_back, reflection) = self
            .account(&action, &result, StepVerification::Unverifiable, ActionEffect::Refused)
            .await;
        let reflection = reflection.or_else(|| {
            Some(self.reflection.analyze_failure(
                &VerificationCriteria::Success,
                &action,
                &result,
                0,
            ))
        });
        let mut timing = StepTiming {
            dispatch_ms: Some(0),
            ..Default::default()
        };
        check.fill_timing(&mut timing);
        let rollback_snapshot_id = self.last_rollback_snapshot_id().await;
        StepOutcome {
            action,
            result,
            verification: StepVerification::Unverifiable,
            evidence: Some(evidence),
            state_after: None,
            screenshot_before: None,
            diff: None,
            sensitive_before: Vec::new(),
            sensitive_after: self.sensitive_findings().await,
            sensitive_target: false,
            reflection,
            snapshots_taken,
            rollback_snapshot_id,
            rolled_back,
            settle_ms: None,
            budget: Some(budget.summary()),
            timing,
        }
    }

    /// Best-effort cleanup after a failed dispatch. The adapter owns the
    /// held-input ledger; the session only asks it once, synchronises both
    /// ledgers with the outcome, and logs a failure loudly so a pending
    /// cleanup is visible in the next preflight.
    pub(super) async fn cleanup_after_failure(&self, reason: &str) -> CleanupState {
        let held_session = self.pending_cleanup().await;
        let held_authority = self.authority.held_for(&self.owner);
        let adapter_cleanup = self.adapter.cleanup_state();
        let authority_blocked = held_authority
            .as_ref()
            .is_some_and(|held| held.blocks_input());
        if held_session.is_none()
            && !authority_blocked
            && self.adapter.input_ready()
            && !adapter_cleanup.blocks_new_input()
        {
            return CleanupState::NotNeeded;
        }
        let backend = held_session
            .as_ref()
            .and_then(|held| held.backend.clone())
            .or_else(|| {
                held_authority
                    .as_ref()
                    .and_then(|held| held.backend.clone())
            });
        let binding = held_session
            .as_ref()
            .and_then(|held| held.observation.clone())
            .or_else(|| {
                held_authority
                    .as_ref()
                    .and_then(|held| held.observation.clone())
            })
            .or(self.observation_binding().await);
        let outcome = match self.adapter.cleanup_input(binding.as_ref()).await {
            Ok(state) => {
                if state.blocks_new_input() {
                    tracing::warn!(
                        "[computer] input cleanup after {reason} is not complete: {}",
                        state.as_str()
                    );
                    state
                } else if self.adapter.input_ready() {
                    CleanupState::Completed
                } else {
                    tracing::warn!(
                        "[computer] input cleanup completed after {reason}, but adapter is not ready"
                    );
                    CleanupState::Pending
                }
            }
            Err(e) => {
                tracing::warn!("[computer] input cleanup failed after {reason}: {e}");
                CleanupState::Failed
            }
        };
        self.apply_cleanup_outcome(backend, outcome).await;
        outcome
    }

    /// The stable name for an action, used in preflight evidence.
    pub(super) fn preflight_action_name(action: &DesktopAction) -> String {
        action_name(action).to_string()
    }
}

fn coordinate_target_point(action: &DesktopAction) -> Option<crate::Point> {
    match action {
        DesktopAction::Click {
            target: ClickTarget::Coordinate(point),
            ..
        }
        | DesktopAction::DoubleClick {
            target: ClickTarget::Coordinate(point),
            ..
        }
        | DesktopAction::Type {
            target: Some(ClickTarget::Coordinate(point)),
            ..
        }
        | DesktopAction::Hover {
            target: ClickTarget::Coordinate(point),
        }
        | DesktopAction::Scroll {
            target: ClickTarget::Coordinate(point),
            ..
        }
        | DesktopAction::Drag {
            from: ClickTarget::Coordinate(point),
            ..
        } => Some(*point),
        _ => None,
    }
}

fn action_name(action: &DesktopAction) -> &'static str {
    match action {
        DesktopAction::Screenshot { .. } => "screenshot",
        DesktopAction::Click { .. } => "click",
        DesktopAction::DoubleClick { .. } => "double_click",
        DesktopAction::Scroll { .. } => "scroll",
        DesktopAction::Drag { .. } => "drag",
        DesktopAction::Hover { .. } => "hover",
        DesktopAction::MoveWindow { .. } => "move_window",
        DesktopAction::ResizeWindow { .. } => "resize_window",
        DesktopAction::CloseWindow { .. } => "close_window",
        DesktopAction::Type { .. } => "type",
        DesktopAction::KeyPress { .. } => "key_press",
        DesktopAction::ClipboardGet => "clipboard_get",
        DesktopAction::ClipboardSet { .. } => "clipboard_set",
        DesktopAction::PointerMove { .. } => "pointer_move",
        DesktopAction::ReadUiTree { .. } => "read_ui_tree",
        DesktopAction::Semantic { .. } => "semantic",
        DesktopAction::LaunchApp { .. } => "launch_app",
        DesktopAction::ActivateWindow { .. } => "activate_window",
        DesktopAction::Wait { .. } => "wait",
        DesktopAction::GetSystemStatus => "get_system_status",
        DesktopAction::ListProcesses { .. } => "list_processes",
        DesktopAction::KillProcess { .. } => "kill_process",
        DesktopAction::RestartProcess { .. } => "restart_process",
        DesktopAction::SetProcessPriority { .. } => "set_process_priority",
        DesktopAction::ListWindows => "list_windows",
        DesktopAction::GetWindowGeometry { .. } => "get_window_geometry",
        DesktopAction::MinimizeWindow { .. } => "minimize_window",
        DesktopAction::MaximizeWindow { .. } => "maximize_window",
    }
}

/// Result of checking a whole batch before its first action dispatches.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, Default)]
pub struct BatchAdmission {
    pub admitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<PreflightRefusal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<ObservationBinding>,
    #[serde(default)]
    pub observation_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct BatchPlan {
    actions: Vec<DesktopAction>,
    next_index: usize,
    refusal_at: Option<(usize, PreflightRefusal)>,
    // Kept for diagnostics and a future handoff to the adapter; the runtime
    // already validated actions against this shared binding at admission.
    #[allow(dead_code)]
    observation: Option<ObservationBinding>,
    observation_epoch: u64,
    lane: &'static str,
}

#[derive(Debug, Clone)]
pub(super) struct BatchPreflight {
    pub(crate) index: usize,
    pub(crate) lane: &'static str,
    pub(crate) observation_epoch: u64,
    pub(crate) refusal: Option<PreflightRefusal>,
}

impl BatchPreflight {
    pub(super) fn meta(&self) -> (usize, &'static str, u64) {
        (self.index, self.lane, self.observation_epoch)
    }
}

/// The desktop-input batch lane an action can be admitted on.
pub fn batch_lane(action: &DesktopAction) -> Option<&'static str> {
    match action {
        DesktopAction::Click { .. }
        | DesktopAction::DoubleClick { .. }
        | DesktopAction::Hover { .. }
        | DesktopAction::PointerMove { .. }
        | DesktopAction::Type { .. }
        | DesktopAction::KeyPress { .. }
        | DesktopAction::Scroll { .. }
        | DesktopAction::Semantic { .. }
        | DesktopAction::Drag { .. } => Some("desktop-input"),
        _ => None,
    }
}

/// Whether a refusal code blocks input until the caller changes something.
pub fn refusal_requires_reobserve(code: impl Into<String>) -> bool {
    let code = code.into();
    matches!(
        code.as_str(),
        "stale_observation"
            | "focus_changed"
            | "geometry_changed"
            | "minimized"
            | "occluded"
            | "target_missing"
            | "wrong_session"
            | "secure_desktop"
            | "target_sensitive"
    )
}

/// Which backend a binding came from, for preflight telemetry.
fn preflight_backend(binding: Option<&crate::ObservationBinding>) -> PreflightBackend {
    match binding.and_then(|b| b.backend.as_deref()) {
        Some("native") => PreflightBackend::Native,
        Some("legacy") => PreflightBackend::Legacy,
        _ => PreflightBackend::Default,
    }
}

/// Map an adapter preflight error to a refusal code and recovery advice.
fn refusal_for_error(
    error: &ComputerError,
    _backend: PreflightBackend,
) -> (PreflightCode, &'static str, String, PreflightResult) {
    match error {
        ComputerError::PermissionMissing { kind } => {
            let recovery = format!(
                "grant macOS {} permission in System Settings → {}, then restart the gateway \
                 if the grant does not take effect; the action was not sent",
                kind.display_name(),
                kind.settings_pane()
            );
            (
                PreflightCode::PermissionMissing,
                "permission_missing",
                recovery,
                PreflightResult::Refused,
            )
        }
        ComputerError::AccessibilityDenied => (
            PreflightCode::PermissionMissing,
            "permission_missing",
            "grant Accessibility permission to the gateway (System Settings → Privacy & \
             Security → Accessibility), then retry; the action was not sent"
                .to_string(),
            PreflightResult::Refused,
        ),
        ComputerError::ScreenRecordingDenied => (
            PreflightCode::PermissionMissing,
            "permission_missing",
            "grant Screen Recording permission to the gateway (System Settings → Privacy & \
             Security → Screen Recording), then restart the process; the action was not sent"
                .to_string(),
            PreflightResult::Refused,
        ),
        other => {
            let recovery = format!(
                "the action preflight could not verify that the screen is still as observed \
                 ({other}) — re-observe before retrying; the action was not sent"
            );
            (PreflightCode::Error, "preflight_error", recovery, PreflightResult::Error)
        }
    }
}
