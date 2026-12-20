//! P3 session preflight: observation binding, mutation epochs, refusals and
//! uncertain deliveries.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use super::fixtures::LadderAdapter;
use super::*;
use crate::run_store::{Checkpoint, CompletedStep, RunStore};
use crate::use_loop::{ComputerUseLoop, LoopConfig, LoopDecision};
use crate::{
    ComputerAdapter, DeliveryDisposition, MacosPermissionKind, MouseButton, ObservationBinding,
    Occluder, Point, PreflightBackend, PreflightCode, PreflightRefusal, PreflightRequest,
    PreflightResult, PreflightVerdict, RetryDisposition, WaitCondition,
};

#[derive(Debug, Clone, Copy)]
enum FakeError {
    Timeout,
    ToolFailed,
    Permission,
}

impl FakeError {
    fn into_error(self) -> ComputerError {
        match self {
            Self::Timeout => ComputerError::Timeout,
            Self::ToolFailed => ComputerError::ToolFailed("adapter failed".to_string()),
            Self::Permission => ComputerError::PermissionMissing {
                kind: MacosPermissionKind::Accessibility,
            },
        }
    }
}

/// A fake adapter whose observation binding, preflight answer and dispatch
/// failure are fixed at construction, and which counts dispatches.
struct PreflightAdapter {
    binding: Option<ObservationBinding>,
    verdict: PreflightVerdict,
    preflight_error: Option<FakeError>,
    execute_error: Option<FakeError>,
    executed: AtomicUsize,
    requests: Mutex<Vec<PreflightRequest>>,
}

impl PreflightAdapter {
    fn new(binding: Option<ObservationBinding>) -> Self {
        Self {
            binding,
            verdict: PreflightVerdict::Proceed,
            preflight_error: None,
            execute_error: None,
            executed: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn refusing(mut self, refusal: PreflightRefusal) -> Self {
        self.verdict = PreflightVerdict::Refused(refusal);
        self
    }

    fn with_preflight_error(mut self, error: FakeError) -> Self {
        self.preflight_error = Some(error);
        self
    }

    fn with_execute_error(mut self, error: FakeError) -> Self {
        self.execute_error = Some(error);
        self
    }

    fn executions(&self) -> usize {
        self.executed.load(Ordering::SeqCst)
    }

    async fn requests(&self) -> Vec<PreflightRequest> {
        self.requests.lock().await.clone()
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for PreflightAdapter {
    async fn screenshot(&self, _region: Option<Rect>) -> crate::Result<Screenshot> {
        Ok(Screenshot::new(String::new(), 100, 100))
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<UiElement>> {
        Ok(Vec::new())
    }

    async fn resolve_target(&self, target: &ClickTarget) -> crate::Result<ActionTarget> {
        match target {
            ClickTarget::Coordinate(point) => Ok(ActionTarget::point(point.x, point.y)),
            _ => Ok(ActionTarget {
                point: Some(Point::new(10, 20)),
                element: Some(crate::element_index::ResolvedElement {
                    id: "e1".to_string(),
                    role: "AXButton".to_string(),
                    label: Some("Save".to_string()),
                    center: Some(Point::new(10, 20)),
                    bounds: Some(Rect::new(10, 20, 20, 10)),
                    path: vec![0, 0],
                    actions: None,
                    enabled: Tri::Known(true),
                    protected: false,
                }),
                app: Some("Test".to_string()),
                snapshot: None,
            }),
        }
    }

    async fn execute(&self, _action: DesktopAction) -> crate::Result<ActionResult> {
        self.executed.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.execute_error {
            return Err(error.into_error());
        }
        Ok(ActionResult::success("done"))
    }

    async fn wait_for(&self, _condition: WaitCondition, _timeout: Duration) -> crate::Result<bool> {
        Ok(true)
    }

    fn observation_binding(&self) -> Option<ObservationBinding> {
        self.binding.clone()
    }

    async fn preflight(&self, req: &PreflightRequest) -> crate::Result<PreflightVerdict> {
        self.requests.lock().await.push(req.clone());
        if let Some(error) = self.preflight_error {
            return Err(error.into_error());
        }
        Ok(self.verdict.clone())
    }
}

fn observed(backend: &str) -> ObservationBinding {
    ObservationBinding {
        snapshot_id: Some(7),
        observation_seq: 1,
        app_pid: Some(42),
        app_name: Some("Test".to_string()),
        window_number: Some(99),
        display_id: Some("1".to_string()),
        display_bounds: Some(Rect::new(0, 0, 100, 100)),
        coordinate_space_known: true,
        captured_at_ms: 1_000,
        backend: Some(backend.to_string()),
        display_pixel_width: Some(200),
        display_pixel_height: Some(200),
        ..Default::default()
    }
}

fn click_at(x: i32, y: i32) -> DesktopAction {
    DesktopAction::Click {
        target: ClickTarget::Coordinate(Point::new(x, y)),
        button: MouseButton::Left,
    }
}

fn fast_session(adapter: Arc<impl ComputerAdapter + 'static>) -> ComputerSession {
    ComputerSession::new(adapter).with_config(SessionConfig {
        settle: SettleConfig {
            initial_delay_ms: 0,
            poll_interval_ms: 0,
            max_rounds: 1,
            stable_threshold: 0.5,
            min_window_ms: 0,
        },
        ..SessionConfig::default()
    })
}

fn preflight_data(outcome: &StepOutcome) -> &serde_json::Value {
    outcome
        .result
        .data
        .as_ref()
        .and_then(|data| data.get("preflight"))
        .expect("the result carries preflight data")
}

fn assert_refused(
    outcome: &StepOutcome,
    expected_code: PreflightCode,
    recovery_fragment: &str,
) -> crate::ActionEvidence {
    assert_refused_with_result(outcome, expected_code, recovery_fragment, PreflightResult::Refused)
}

fn assert_refused_with_result(
    outcome: &StepOutcome,
    expected_code: PreflightCode,
    recovery_fragment: &str,
    expected_result: PreflightResult,
) -> crate::ActionEvidence {
    assert!(!outcome.result.success, "a refusal is not a success");
    let evidence = outcome.evidence.as_ref().expect("evidence").clone();
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.retry, RetryDisposition::Safe);
    assert!(evidence.escalation.is_none(), "a refusal must not escalate to another rung");
    let recovery = evidence.recovery.as_deref().expect("refusal recovery");
    assert!(
        recovery.contains(recovery_fragment),
        "recovery {recovery:?} should mention {recovery_fragment:?}"
    );
    assert_eq!(outcome.verification, StepVerification::Unverifiable);
    assert_eq!(outcome.timing.preflight_result, Some(expected_result));
    assert_eq!(outcome.timing.preflight_code, Some(expected_code));
    assert!(outcome.timing.preflight_ms.is_some());
    let preflight = preflight_data(outcome);
    assert_eq!(preflight["result"].as_str(), Some(expected_result.as_str()));
    assert_eq!(preflight["code"].as_str(), Some(expected_code.as_str()));
    evidence
}

#[tokio::test]
async fn a_proceeding_preflight_dispatches_verifies_and_reports_timing_and_data() {
    let adapter = Arc::new(PreflightAdapter::new(Some(observed("native"))));
    let session = fast_session(adapter.clone());
    let action = DesktopAction::PointerMove { to: Point::new(5, 6) };
    let outcome = session.execute(action.clone()).await.expect("step outcome");

    assert!(outcome.result.success, "{}", outcome.result.message);
    assert_eq!(adapter.executions(), 1, "the action was dispatched once");
    assert_eq!(outcome.verification, StepVerification::Verified);
    let evidence = outcome.evidence.as_ref().expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Confirmed);
    assert_eq!(evidence.rung, Rung::Pixel);
    assert!(evidence.escalation.is_none());

    assert_eq!(outcome.timing.preflight_result, Some(PreflightResult::Proceed));
    assert_eq!(outcome.timing.preflight_backend, Some(PreflightBackend::Native));
    assert_eq!(outcome.timing.preflight_code, None);
    assert!(outcome.timing.preflight_ms.is_some());

    let data = outcome.result.data.as_ref().expect("result data");
    assert_eq!(data["preflight"]["result"].as_str(), Some("proceed"));
    assert_eq!(data["preflight"]["backend"].as_str(), Some("native"));
    assert!(data["preflight"]["elapsed_ms"].is_u64());
    assert!(data["preflight"].get("code").is_none());

    let requests = adapter.requests().await;
    assert_eq!(requests.len(), 1);
    let req = &requests[0];
    assert_eq!(req.action, action);
    assert!(req.target.is_none(), "a pointer move names no target to resolve");
    assert_eq!(req.binding.as_ref().and_then(|b| b.backend.as_deref()), Some("native"));
    assert_eq!(req.expected_epoch, 0);
    assert_eq!(req.current_epoch, Some(0));
    assert_eq!(req.rung, Some(Rung::Pixel));
    assert_eq!(req.delivery, DeliveryMode::Foreground);
}

#[tokio::test]
async fn a_mutating_dispatch_stales_an_unchanged_observation_without_executing() {
    let adapter = Arc::new(PreflightAdapter::new(Some(observed("native"))));
    let session = fast_session(adapter.clone());

    let first = session
        .execute(click_at(10, 20))
        .await
        .expect("first outcome");
    assert!(first.result.success, "{}", first.result.message);
    assert_eq!(adapter.executions(), 1);
    assert_eq!(first.timing.preflight_result, Some(PreflightResult::Proceed));

    // The adapter keeps publishing the same observation while the session's
    // mutation epoch moved on. The stale observation cannot justify a second
    // dispatch even though the adapter's own answer is `Proceed`.
    let second = session
        .execute(click_at(10, 20))
        .await
        .expect("second outcome");
    assert_refused(&second, PreflightCode::StaleObservation, "re-observe");
    assert_eq!(adapter.executions(), 1, "a stale observation must not reach execute");

    let requests = adapter.requests().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].expected_epoch, 0);
    assert_eq!(requests[0].current_epoch, Some(0));
    assert_eq!(requests[1].expected_epoch, 0);
    assert_eq!(requests[1].current_epoch, Some(1));
}

#[tokio::test]
async fn refusal_codes_map_to_typed_timing_and_never_dispatch() {
    for (wire, expected) in [
        ("focus_changed", PreflightCode::FocusChanged),
        ("geometry_changed", PreflightCode::GeometryChanged),
        ("stale_observation", PreflightCode::StaleObservation),
        ("target_missing", PreflightCode::TargetMissing),
        ("occluded", PreflightCode::Occluded),
    ] {
        let recovery = format!("recover from {wire}");
        let adapter = Arc::new(
            PreflightAdapter::new(Some(observed("native")))
                .refusing(PreflightRefusal::new(wire, recovery.clone())),
        );
        let session = fast_session(adapter.clone());
        let outcome = session.execute(click_at(10, 20)).await.expect("outcome");

        assert_refused(&outcome, expected, &recovery);
        assert_eq!(adapter.executions(), 0, "{wire}: a refused preflight must not dispatch");
        assert!(outcome.result.message.contains(wire), "{}", outcome.result.message);
        assert_eq!(outcome.timing.preflight_backend, Some(PreflightBackend::Native));
        assert_eq!(preflight_data(&outcome)["backend"].as_str(), Some("native"));
        assert_eq!(adapter.requests().await.len(), 1);
    }
}

#[tokio::test]
async fn an_occluded_refusal_carries_the_occluder_and_current_app() {
    let occluder =
        Occluder::new("AXWindow", Some("Save".to_string())).with_bounds(Rect::new(50, 60, 120, 80));
    let recovery = "dismiss the dialog covering the target, then re-observe";
    let refusal = PreflightRefusal::new("occluded", recovery)
        .with_occluder(occluder.clone())
        .with_current_app("Safari".to_string());
    let adapter = Arc::new(PreflightAdapter::new(Some(observed("native"))).refusing(refusal));
    let session = fast_session(adapter.clone());
    let outcome = session.execute(click_at(10, 20)).await.expect("outcome");

    let evidence = assert_refused(&outcome, PreflightCode::Occluded, "dismiss the dialog");
    assert_eq!(evidence.occluder.as_ref(), Some(&occluder));
    assert_eq!(adapter.executions(), 0);

    let data = outcome.result.data.as_ref().expect("result data");
    let preflight = &data["preflight"];
    assert_eq!(preflight["occluder"]["role"].as_str(), Some("AXWindow"));
    assert_eq!(preflight["occluder"]["label"].as_str(), Some("Save"));
    assert_eq!(preflight["occluder"]["bounds"]["x"].as_i64(), Some(50));
    assert_eq!(preflight["occluder"]["bounds"]["y"].as_i64(), Some(60));
    assert_eq!(preflight["occluder"]["bounds"]["width"].as_u64(), Some(120));
    assert_eq!(preflight["occluder"]["bounds"]["height"].as_u64(), Some(80));
    assert_eq!(preflight["current_app"].as_str(), Some("Safari"));
    assert_eq!(data["occluder"]["role"].as_str(), Some("AXWindow"));
}

#[tokio::test]
async fn a_missing_permission_refuses_before_dispatch() {
    let adapter = Arc::new(
        PreflightAdapter::new(Some(observed("native"))).with_preflight_error(FakeError::Permission),
    );
    let session = fast_session(adapter.clone());
    let outcome = session.execute(click_at(10, 20)).await.expect("outcome");

    let evidence = assert_refused(
        &outcome,
        PreflightCode::PermissionMissing,
        "grant macOS Accessibility permission",
    );
    assert!(
        evidence
            .recovery
            .as_deref()
            .is_some_and(|recovery| recovery.contains("System Settings")),
        "recovery should point at the settings pane: {:?}",
        evidence.recovery
    );
    assert_eq!(adapter.executions(), 0, "no action may be sent without a grant");
    assert_eq!(adapter.requests().await.len(), 1);
}

#[tokio::test]
async fn a_generic_preflight_error_is_reported_as_an_error_refusal() {
    let adapter = Arc::new(
        PreflightAdapter::new(Some(observed("native"))).with_preflight_error(FakeError::ToolFailed),
    );
    let session = fast_session(adapter.clone());
    let outcome = session.execute(click_at(10, 20)).await.expect("outcome");

    let evidence = assert_refused_with_result(
        &outcome,
        PreflightCode::Error,
        "re-observe before retrying",
        PreflightResult::Error,
    );
    assert!(evidence.escalation.is_none());
    assert_eq!(preflight_data(&outcome)["result"].as_str(), Some("error"));
    assert_eq!(adapter.executions(), 0);
}

#[tokio::test]
async fn uncertain_dispatch_timeout_or_failure_is_unsafe_to_retry_and_not_retried() {
    for error in [FakeError::Timeout, FakeError::ToolFailed] {
        let adapter =
            Arc::new(PreflightAdapter::new(Some(observed("native"))).with_execute_error(error));
        let session = fast_session(adapter.clone());
        let outcome = session.execute(click_at(10, 20)).await.expect("outcome");

        assert!(!outcome.result.success);
        assert_eq!(
            adapter.executions(),
            1,
            "{error:?}: an uncertain dispatch is not automatically retried"
        );
        assert_eq!(outcome.verification, StepVerification::Unverifiable);
        let evidence = outcome.evidence.as_ref().expect("evidence");
        assert_eq!(evidence.effect, ActionEffect::Unverifiable);
        assert_eq!(evidence.delivery, DeliveryDisposition::DeliveryUncertain);
        assert_eq!(evidence.retry, RetryDisposition::Unsafe);
        assert!(evidence.escalation.is_none());
        assert!(
            evidence
                .recovery
                .as_deref()
                .is_some_and(|recovery| recovery.contains("re-observe")),
            "{:?}",
            evidence.recovery
        );

        assert_eq!(outcome.timing.preflight_result, Some(PreflightResult::Proceed));
        assert!(outcome.timing.preflight_ms.is_some());
        let data = outcome.result.data.as_ref().expect("result data");
        assert_eq!(data["uncertain"].as_bool(), Some(true));
        assert_eq!(data["preflight"]["result"].as_str(), Some("proceed"));
        assert!(outcome.result.message.starts_with("uncertain:"), "{}", outcome.result.message);
    }
}

#[tokio::test]
async fn a_legacy_binding_is_still_preflighted() {
    let recovery = "the legacy observation no longer matches";
    let adapter = Arc::new(
        PreflightAdapter::new(Some(observed("legacy")))
            .refusing(PreflightRefusal::new("geometry_changed", recovery)),
    );
    let session = fast_session(adapter.clone());
    let outcome = session.execute(click_at(10, 20)).await.expect("outcome");

    assert_refused(&outcome, PreflightCode::GeometryChanged, recovery);
    assert_eq!(adapter.executions(), 0);
    assert_eq!(outcome.timing.preflight_backend, Some(PreflightBackend::Legacy));
    let requests = adapter.requests().await;
    assert_eq!(requests.len(), 1, "legacy bindings still go through preflight");
    assert_eq!(
        requests[0]
            .binding
            .as_ref()
            .and_then(|b| b.backend.as_deref()),
        Some("legacy")
    );
    assert_eq!(preflight_data(&outcome)["backend"].as_str(), Some("legacy"));
}

#[tokio::test]
async fn an_adapter_without_binding_or_preflight_keeps_the_default_behaviour() {
    let adapter = Arc::new(LadderAdapter::new("AXButton", true));
    let session = fast_session(adapter.clone());
    let outcome = session.execute(click_at(1, 2)).await.expect("outcome");

    assert!(outcome.result.success, "{}", outcome.result.message);
    assert!(!adapter.recorded().await.is_empty(), "the default adapter still dispatched");
    assert_eq!(outcome.timing.preflight_result, Some(PreflightResult::Proceed));
    assert_eq!(outcome.timing.preflight_backend, Some(PreflightBackend::Default));
    assert_eq!(outcome.timing.preflight_code, None);
    let preflight = preflight_data(&outcome);
    assert_eq!(preflight["result"].as_str(), Some("proceed"));
    assert_eq!(preflight["backend"].as_str(), Some("default"));
}

#[tokio::test]
async fn a_resumed_run_starts_after_completed_steps_and_preflights_only_new_actions() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = RunStore::with_dir(dir.path().to_path_buf());
    let mut checkpoint = Checkpoint::new("resume-run", "fill the form", &LoopConfig::default());
    for step in 0..2 {
        checkpoint.completed.push(CompletedStep {
            step,
            action: click_at(10 + step as i32, 20),
            verification: StepVerification::Verified,
            result: format!("clicked {step}"),
            screenshot_before_ref: None,
            screenshot_ref: None,
            sensitive: false,
            rung: Some(Rung::Pixel),
            effect: Some(ActionEffect::Confirmed),
            aim_missed: None,
            mutation_epoch: None,
            backend: None,
            observation: None,
            cleanup: None,
            held_input: None,
            rollback_snapshot_id: None,
            evidence: None,
        });
    }
    store.save(&checkpoint).await.expect("checkpoint saved");
    let loaded = store.load("resume-run").await.expect("checkpoint loaded");
    assert_eq!(loaded.next_step(), 2);
    let resume = loaded.resume_state();
    assert_eq!(resume.start_step, 2);
    assert_eq!(resume.history.len(), 2);

    let adapter = Arc::new(PreflightAdapter::new(Some(observed("native"))));
    let loop_ = ComputerUseLoop::new(adapter.clone())
        .with_config(LoopConfig {
            max_steps: 8,
            settle_delay_ms: 0,
            ..LoopConfig::default()
        })
        .with_resume(resume);
    let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let first = Arc::new(AtomicBool::new(true));
    let outcome = loop_
        .run("fill the form", {
            let seen = seen.clone();
            let first = first.clone();
            move |state| {
                let seen = seen.clone();
                let first = first.clone();
                async move {
                    seen.lock().await.push((state.step, state.history.len()));
                    if first.swap(false, Ordering::SeqCst) {
                        Ok(LoopDecision::Action(DesktopAction::PointerMove {
                            to: Point::new(5, 6),
                        }))
                    } else {
                        Ok(LoopDecision::Done {
                            message: "resumed and finished".to_string(),
                        })
                    }
                }
            }
        })
        .await
        .expect("the resumed run finishes");

    assert!(outcome.success, "{}", outcome.message);
    assert_eq!(adapter.executions(), 1, "checkpointed actions must not be replayed");
    assert_eq!(outcome.history.len(), 3);
    assert_eq!(outcome.history[0].step, 0);
    assert_eq!(outcome.history[1].step, 1);
    assert_eq!(outcome.history[2].step, 2);
    assert_eq!(outcome.history[2].action, DesktopAction::PointerMove { to: Point::new(5, 6) });
    assert_eq!(outcome.history[2].verification, StepVerification::Verified);
    assert_eq!(
        *seen.lock().await,
        vec![(2, 2), (3, 3)],
        "the decision sees the earlier steps and continues at the checkpoint's step"
    );

    let requests = adapter.requests().await;
    assert_eq!(requests.len(), 1, "only the new action was preflighted");
    assert_eq!(requests[0].expected_epoch, 0);
    assert_eq!(requests[0].current_epoch, Some(0));
    let data = outcome.history[2]
        .result
        .data
        .as_ref()
        .expect("preflight data on the new step");
    assert_eq!(data["preflight"]["result"].as_str(), Some("proceed"));
    assert_eq!(data["preflight"]["backend"].as_str(), Some("native"));
    assert!(data["preflight"]["elapsed_ms"].is_u64());
}
