//! Observation binding and pre-dispatch preflight integration.
//!
//! The session owns the step's timing, evidence and accounting, while the
//! platform adapter knows the live desktop. This module is the narrow bridge:
//! it builds a platform-neutral [`PreflightRequest`] from the action and the
//! baseline tree, records the adapter's observation epoch, and stores the
//! structured refusal when preflight says no.

use super::*;
use crate::types::{
    ObservationBinding, PreflightRefusal, PreflightRefusalCode, PreflightRequest, PreflightVerdict,
};

impl ComputerSession {
    /// The latest observation binding recorded for this session.
    pub async fn current_observation(&self) -> Option<ObservationBinding> {
        self.state.lock().await.observation.clone()
    }

    /// Monotonic epoch of recorded observation bindings.
    pub async fn observation_epoch(&self) -> u64 {
        self.state.lock().await.observation_epoch
    }

    /// The last preflight refusal, when the previous refusal was structured.
    pub async fn last_preflight_refusal(&self) -> Option<PreflightRefusal> {
        self.state.lock().await.last_preflight_refusal.clone()
    }

    /// Record a new observation binding, advancing the epoch whenever the
    /// identity or content of the observation changes.
    pub(super) async fn record_observation(&self, binding: ObservationBinding) {
        let mut state = self.state.lock().await;
        let changed = state
            .observation
            .as_ref()
            .is_none_or(|current| current != &binding);
        if changed {
            state.observation_epoch = state.observation_epoch.saturating_add(1);
            state.observation = Some(binding);
        }
    }

    /// Build the preflight request for one rung. The adapter may resolve a
    /// semantic element to its bounds and point; failing to resolve does not
    /// invent geometry.
    pub(super) async fn preflight_request_for(
        &self,
        action: &DesktopAction,
        rung: Rung,
        _tree: Option<&[UiElement]>,
        sensitive: bool,
    ) -> PreflightRequest {
        if let Some(binding) = self.adapter.observation_binding() {
            self.record_observation(binding).await;
        }
        let binding = self.current_observation().await;
        self.preflight_request_with_observation(action, rung, sensitive, binding)
            .await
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
        let resolved = match action {
            DesktopAction::Click { target, .. }
            | DesktopAction::DoubleClick { target, .. }
            | DesktopAction::Type { target: Some(target), .. }
            | DesktopAction::Hover { target }
            | DesktopAction::Scroll { target, .. }
            | DesktopAction::Drag { from: target, .. } => {
                self.adapter.resolve_target(target).await.ok()
            }
            _ => None,
        };
        let sensitive = sensitive
            || resolved
                .as_ref()
                .is_some_and(|target| self.adapter.target_protected(Some(target)));
        let (target_point, target_bounds, target_role, target_label, target_token) =
            match resolved.as_ref() {
                Some(target) => (
                    target.point,
                    target.element.as_ref().and_then(|e| e.bounds),
                    target.element.as_ref().map(|e| e.role.clone()),
                    target.element.as_ref().and_then(|e| e.label.clone()),
                    target.element.as_ref().map(|e| e.id.clone()),
                ),
                None => (None, None, None, None, None),
            };
        // If the adapter resolved a coordinate target without a point field,
        // preserve the coordinate directly.
        let target_point = target_point.or(match action {
            DesktopAction::Click {
                target: ClickTarget::Coordinate(p),
                ..
            }
            | DesktopAction::DoubleClick {
                target: ClickTarget::Coordinate(p),
                ..
            }
            | DesktopAction::Type {
                target: Some(ClickTarget::Coordinate(p)),
                ..
            }
            | DesktopAction::Hover {
                target: ClickTarget::Coordinate(p),
            }
            | DesktopAction::Scroll {
                target: ClickTarget::Coordinate(p),
                ..
            }
            | DesktopAction::Drag {
                from: ClickTarget::Coordinate(p),
                ..
            } => Some(*p),
            DesktopAction::PointerMove { to } => Some(*to),
            _ => None,
        });
        let session_id = if self.config.conversation_id.is_empty() {
            None
        } else {
            Some(self.config.conversation_id.clone())
        };
        // Only actions that actually deliver at a point need a hit test and
        // foreground check. A semantic click/type on its AxAction rung does
        // not touch the pointer; a blind type or a key press has no point at
        // all, so demanding one would refuse every keystroke on a native
        // desktop.
        let pointer_action = matches!(
            action,
            DesktopAction::Click { .. }
                | DesktopAction::DoubleClick { .. }
                | DesktopAction::Hover { .. }
                | DesktopAction::PointerMove { .. }
                | DesktopAction::Scroll { .. }
                | DesktopAction::Drag { .. }
        ) || matches!(action, DesktopAction::Type { target: Some(_), .. });
        PreflightRequest {
            session_id,
            action: action_name(action).to_string(),
            observation: binding,
            target_point,
            target_bounds,
            target_role,
            target_label,
            target_token,
            requires_pointer_hit: pointer_action && matches!(rung, Rung::Pixel | Rung::Keyboard),
            requires_visibility: matches!(
                action,
                DesktopAction::Click { .. }
                    | DesktopAction::DoubleClick { .. }
                    | DesktopAction::Hover { .. }
                    | DesktopAction::Type { .. }
                    | DesktopAction::KeyPress { .. }
                    | DesktopAction::Scroll { .. }
                    | DesktopAction::Drag { .. }
            ),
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
        let backend = result
            .evidence
            .as_ref()
            .and_then(|evidence| evidence.native_backend.clone());
        let observed_epoch = self.state.lock().await.observation_epoch;
        let mut payload = serde_json::json!({
            "verdict": match verdict {
                PreflightVerdict::Proceed => "proceed",
                PreflightVerdict::Refuse(_) => "refuse",
            },
            "elapsed_ms": elapsed_ms,
            "observation_epoch": observed_epoch,
        });
        if let Some(object) = payload.as_object_mut() {
            if let Some(backend) = backend {
                object.insert("native_backend".to_string(), serde_json::json!(backend));
            }
            if let Some((index, lane, epoch)) = batch {
                object.insert("batch_index".to_string(), serde_json::json!(index));
                object.insert("batch_lane".to_string(), serde_json::json!(lane));
                object.insert("batch_observation_epoch".to_string(), serde_json::json!(epoch));
            }
            if let PreflightVerdict::Refuse(refusal) = verdict {
                object.insert("refusal_code".to_string(), serde_json::json!(refusal.code.as_str()));
                object.insert("recovery".to_string(), serde_json::json!(refusal.recovery));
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
            self.record_observation(binding).await;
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
                Ok(verdict) => verdict,
                Err(error) => crate::PreflightVerdict::Refuse(crate::PreflightRefusal::new(
                    crate::PreflightRefusalCode::BackendUnavailable,
                    format!("batch preflight did not finish within the step budget: {error}"),
                )),
            };
            if let crate::PreflightVerdict::Refuse(refusal) = verdict {
                admission.admitted = false;
                admission.refused_index = Some(index);
                admission.refusal = Some(refusal.clone());
                admission.detail = Some(refusal.detail.clone());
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
        let refusal = crate::PreflightRefusal::new(
            crate::PreflightRefusalCode::BackendUnavailable,
            detail.clone(),
        );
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
            (state.observation.clone(), state.observation_epoch, state.step)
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
            obj.insert("refusal_code".to_string(), serde_json::json!(refusal.code.as_str()));
            obj.insert(
                "refusal_requires_reobserve".to_string(),
                serde_json::json!(refusal_requires_reobserve(refusal.code)),
            );
        }
    }

    /// Best-effort cleanup after a failed dispatch. The adapter owns the
    /// held-input ledger; the session only asks it once and logs a failure
    /// loudly so a pending cleanup is visible in the next preflight.
    pub(super) async fn cleanup_after_failure(&self, reason: &str) -> crate::CleanupState {
        match self.adapter.cleanup_input().await {
            Ok(()) => {
                if self.adapter.input_ready() {
                    crate::CleanupState::Completed
                } else {
                    tracing::warn!(
                        "[computer] input cleanup completed after {reason}, but adapter is not ready"
                    );
                    crate::CleanupState::Pending
                }
            }
            Err(e) => {
                tracing::warn!("[computer] input cleanup failed after {reason}: {e}");
                crate::CleanupState::Failed
            }
        }
    }

    /// The stable name for an action, used in preflight evidence.
    pub(super) fn preflight_action_name(action: &DesktopAction) -> String {
        action_name(action).to_string()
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
        | DesktopAction::Drag { .. } => Some("desktop-input"),
        _ => None,
    }
}

/// Whether a refusal code blocks input until the caller changes something.
pub fn refusal_requires_reobserve(code: PreflightRefusalCode) -> bool {
    matches!(
        code,
        PreflightRefusalCode::StaleObservation
            | PreflightRefusalCode::FocusChanged
            | PreflightRefusalCode::GeometryChanged
            | PreflightRefusalCode::Minimized
            | PreflightRefusalCode::Occluded
            | PreflightRefusalCode::TargetMissing
            | PreflightRefusalCode::WrongSession
            | PreflightRefusalCode::SecureDesktop
            | PreflightRefusalCode::TargetSensitive
    )
}
