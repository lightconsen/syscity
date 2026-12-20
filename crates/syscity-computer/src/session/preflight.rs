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
use crate::{PreflightBackend, PreflightCode, PreflightRefusal, PreflightResult, PreflightVerdict};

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
        let mutation_epoch = state.mutation_epoch;
        let observation_epoch = match &published {
            Some(binding) => {
                let changed = state.last_binding.as_ref() != Some(binding);
                if changed {
                    state.last_binding = Some(binding.clone());
                    state.observation_epoch = mutation_epoch;
                }
                state.observation_epoch
            }
            None => {
                state.last_binding = None;
                state.observation_epoch = mutation_epoch;
                mutation_epoch
            }
        };
        (published, observation_epoch, mutation_epoch)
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
        let target = self.preflight_target(action).await;
        let expected_epoch = if needs_fresh && binding.is_some() {
            observation_epoch
        } else {
            mutation_epoch
        };
        let req = crate::PreflightRequest {
            action: action.clone(),
            target,
            binding: binding.clone(),
            expected_epoch,
            current_epoch: Some(mutation_epoch),
            delivery: self.config.delivery,
            rung: Some(rung),
        };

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
        let message = format!("refused: {} — {}", refusal.code, refusal.recovery);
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
