//! Observation binding, native preflight, batch admission and held-input
//! checkpoint integration for the computer session.

use std::collections::VecDeque;
use std::sync::Mutex;

use super::fixtures::click_element;
use super::*;
use crate::types::{
    CleanupState, DeliveryDisposition, ObservationBinding, Point, PreflightRefusal,
    PreflightRefusalCode, PreflightRequest, PreflightVerdict, RetryDisposition,
};
use crate::ResolvedElement;

struct ProbeState {
    binding: Option<ObservationBinding>,
    requests: Vec<PreflightRequest>,
    verdicts: VecDeque<PreflightVerdict>,
    input_ready: bool,
    cleanup: CleanupState,
    cleanup_succeeds: bool,
    cleanup_calls: usize,
    protected: bool,
    executed: Vec<DesktopAction>,
    result: Option<ActionResult>,
    result_evidence: Option<ActionEvidence>,
    tree: Vec<UiElement>,
}

/// A native adapter stub that records preflight requests, resolves one
/// addressable element, and can refuse verdicts, mark targets protected,
/// inject driver evidence and leave held input pending.
struct ProbeAdapter {
    state: Mutex<ProbeState>,
}

impl ProbeAdapter {
    fn new() -> Self {
        Self {
            state: Mutex::new(ProbeState {
                binding: None,
                requests: Vec::new(),
                verdicts: VecDeque::new(),
                input_ready: true,
                cleanup: CleanupState::NotNeeded,
                cleanup_succeeds: false,
                cleanup_calls: 0,
                protected: false,
                executed: Vec::new(),
                result: None,
                result_evidence: None,
                tree: Vec::new(),
            }),
        }
    }

    fn with_binding(self, binding: ObservationBinding) -> Self {
        self.state.lock().expect("probe state").binding = Some(binding);
        self
    }

    fn set_binding(&self, binding: Option<ObservationBinding>) {
        self.state.lock().expect("probe state").binding = binding;
    }

    fn push_verdicts(&self, verdicts: impl IntoIterator<Item = PreflightVerdict>) {
        let mut state = self.state.lock().expect("probe state");
        state.verdicts.extend(verdicts);
    }

    fn set_input_state(&self, ready: bool, cleanup: CleanupState) {
        let mut state = self.state.lock().expect("probe state");
        state.input_ready = ready;
        state.cleanup = cleanup;
    }

    fn set_cleanup_succeeds(&self, succeeds: bool) {
        self.state.lock().expect("probe state").cleanup_succeeds = succeeds;
    }

    fn set_protected(&self, protected: bool) {
        self.state.lock().expect("probe state").protected = protected;
    }

    fn set_tree(&self, tree: Vec<UiElement>) {
        self.state.lock().expect("probe state").tree = tree;
    }

    fn set_result_evidence(&self, evidence: ActionEvidence) {
        self.state.lock().expect("probe state").result_evidence = Some(evidence);
    }

    fn requests(&self) -> Vec<PreflightRequest> {
        self.state.lock().expect("probe state").requests.clone()
    }

    fn executed(&self) -> Vec<DesktopAction> {
        self.state.lock().expect("probe state").executed.clone()
    }

    fn cleanup_calls(&self) -> usize {
        self.state.lock().expect("probe state").cleanup_calls
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for ProbeAdapter {
    async fn screenshot(&self, _region: Option<Rect>) -> crate::Result<Screenshot> {
        Ok(Screenshot::test_frame("probe"))
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<UiElement>> {
        Ok(self.state.lock().expect("probe state").tree.clone())
    }

    async fn execute(&self, action: DesktopAction) -> crate::Result<ActionResult> {
        let mut state = self.state.lock().expect("probe state");
        state.executed.push(action);
        let mut result = state
            .result
            .clone()
            .unwrap_or_else(|| ActionResult::success("probe executed"));
        if let Some(evidence) = state.result_evidence.take() {
            result.evidence = Some(evidence);
        }
        Ok(result)
    }

    async fn wait_for(&self, _condition: WaitCondition, _timeout: Duration) -> crate::Result<bool> {
        Ok(true)
    }

    async fn resolve_target(&self, target: &ClickTarget) -> crate::Result<ActionTarget> {
        match target {
            ClickTarget::Coordinate(point) => Ok(ActionTarget::point(point.x, point.y)),
            _ => Ok(ActionTarget {
                point: Some(Point::new(100, 100)),
                element: Some(ResolvedElement {
                    id: "e1".to_string(),
                    role: "AXButton".to_string(),
                    label: Some("Save".to_string()),
                    center: Some(Point::new(100, 100)),
                    bounds: Some(Rect::new(90, 90, 20, 20)),
                    path: vec![0],
                    actions: Some(Vec::new()),
                    enabled: Tri::Known(true),
                    protected: false,
                }),
                app: Some("TestApp".to_string()),
                snapshot: None,
            }),
        }
    }

    fn observation_binding(&self) -> Option<ObservationBinding> {
        self.state.lock().expect("probe state").binding.clone()
    }

    async fn preflight(&self, request: &PreflightRequest) -> crate::Result<PreflightVerdict> {
        let mut state = self.state.lock().expect("probe state");
        state.requests.push(request.clone());
        Ok(state
            .verdicts
            .pop_front()
            .unwrap_or(PreflightVerdict::Proceed))
    }

    async fn cleanup_input(
        &self,
        _binding: Option<&ObservationBinding>,
    ) -> crate::Result<CleanupState> {
        let mut state = self.state.lock().expect("probe state");
        state.cleanup_calls += 1;
        if state.cleanup_succeeds {
            state.cleanup = CleanupState::Completed;
            state.input_ready = true;
            Ok(state.cleanup)
        } else {
            state.cleanup = CleanupState::Failed;
            state.input_ready = false;
            Err(ComputerError::ToolFailed("held input cleanup failed".to_string()))
        }
    }

    fn input_ready(&self) -> bool {
        self.state.lock().expect("probe state").input_ready
    }

    fn cleanup_state(&self) -> CleanupState {
        self.state.lock().expect("probe state").cleanup
    }

    fn target_protected(&self, _target: Option<&ActionTarget>) -> bool {
        self.state.lock().expect("probe state").protected
    }

    async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
        Ok(crate::DisplayGeometry::new(vec![
            crate::DisplayInfo::new(0, 0, 100, 100).primary()
        ]))
    }
}

fn probe_session(adapter: &Arc<ProbeAdapter>) -> ComputerSession {
    ComputerSession::new(adapter.clone()).with_config(SessionConfig {
        verify: false,
        settle: SettleConfig {
            initial_delay_ms: 0,
            poll_interval_ms: 0,
            max_rounds: 1,
            stable_threshold: 0.5,
            min_window_ms: 0,
        },
        conversation_id: "conv-test".to_string(),
        ..SessionConfig::default()
    })
}

fn sample_binding(seq: u64) -> ObservationBinding {
    let mut binding = ObservationBinding::new("windows-uia")
        .with_observation_seq(seq)
        .with_window(
            "hwnd-0x1234",
            Some(Rect::new(0, 0, 800, 600)),
            Some("Notepad".to_string()),
            Some(4321),
            Some(7),
        )
        .with_display(r"\\.\DISPLAY1", Rect::new(0, 0, 1920, 1080), f64::from(1.0_f32));
    binding.snapshot_id = Some(seq);
    binding.window_hwnd_token = Some("hwnd-0x1234".to_string());
    binding.window_generation = Some(3);
    binding.captured_at_ms = 1_000 + seq;
    binding.coordinate_space_known = true;
    binding
}

fn request_action_name(request: &PreflightRequest) -> String {
    ComputerSession::preflight_action_name(&request.action)
}

fn request_target_point(request: &PreflightRequest) -> Option<Point> {
    request.target.as_ref().and_then(|target| target.point)
}

fn request_target_bounds(request: &PreflightRequest) -> Option<Rect> {
    request
        .target
        .as_ref()
        .and_then(|target| target.element.as_ref())
        .and_then(|element| element.bounds)
}

fn request_target_role(request: &PreflightRequest) -> Option<String> {
    request
        .target
        .as_ref()
        .and_then(|target| target.element.as_ref())
        .map(|element| element.role.clone())
}

fn request_target_label(request: &PreflightRequest) -> Option<String> {
    request
        .target
        .as_ref()
        .and_then(|target| target.element.as_ref())
        .and_then(|element| element.label.clone())
}

fn request_target_token(request: &PreflightRequest) -> Option<String> {
    request
        .target
        .as_ref()
        .and_then(|target| target.element.as_ref())
        .map(|element| element.id.clone())
}

fn requires_pointer_hit(request: &PreflightRequest) -> bool {
    let pointer_action = matches!(
        request.action,
        DesktopAction::Click { .. }
            | DesktopAction::DoubleClick { .. }
            | DesktopAction::Hover { .. }
            | DesktopAction::PointerMove { .. }
            | DesktopAction::Scroll { .. }
            | DesktopAction::Drag { .. }
    ) || matches!(request.action, DesktopAction::Type { target: Some(_), .. });
    let rung = request.rung.unwrap_or(Rung::Pixel);
    pointer_action && matches!(rung, Rung::Pixel | Rung::Keyboard)
}

fn requires_visibility(request: &PreflightRequest) -> bool {
    matches!(
        request.action,
        DesktopAction::Click { .. }
            | DesktopAction::DoubleClick { .. }
            | DesktopAction::Hover { .. }
            | DesktopAction::Type { .. }
            | DesktopAction::KeyPress { .. }
            | DesktopAction::Scroll { .. }
            | DesktopAction::Drag { .. }
    )
}

fn click_coord(x: i32, y: i32) -> DesktopAction {
    DesktopAction::Click {
        target: ClickTarget::Coordinate(Point::new(x, y)),
        button: MouseButton::Left,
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

#[tokio::test]
async fn preflight_request_resolves_semantic_geometry_and_requirements() {
    let adapter = Arc::new(ProbeAdapter::new());
    let session = probe_session(&adapter);

    let hover = DesktopAction::Hover {
        target: ClickTarget::ElementId("e1".to_string()),
    };
    let request = session
        .preflight_request_for(&hover, Rung::Pixel, None, false)
        .await;
    assert_eq!(request.session_id.as_deref(), Some("conv-test"));
    assert_eq!(request_action_name(&request), "hover");
    assert_eq!(request_target_point(&request), Some(Point::new(100, 100)));
    assert_eq!(request_target_bounds(&request), Some(Rect::new(90, 90, 20, 20)));
    assert_eq!(request_target_role(&request).as_deref(), Some("AXButton"));
    assert_eq!(request_target_label(&request).as_deref(), Some("Save"));
    assert_eq!(request_target_token(&request).as_deref(), Some("e1"));
    assert!(requires_pointer_hit(&request));
    assert!(requires_visibility(&request));
    assert!(!request.sensitive);

    let hover_point = DesktopAction::Hover {
        target: ClickTarget::Coordinate(Point::new(7, 8)),
    };
    let request = session
        .preflight_request_for(&hover_point, Rung::Pixel, None, false)
        .await;
    assert_eq!(request_target_point(&request), Some(Point::new(7, 8)));
    assert!(request_target_bounds(&request).is_none());
    assert!(request_target_role(&request).is_none());
    assert!(request_target_token(&request).is_none());
    assert!(requires_pointer_hit(&request));
    assert!(requires_visibility(&request));

    let move_action = DesktopAction::PointerMove { to: Point::new(12, 34) };
    let request = session
        .preflight_request_for(&move_action, Rung::Pixel, None, false)
        .await;
    assert_eq!(request_action_name(&request), "pointer_move");
    assert_eq!(request_target_point(&request), Some(Point::new(12, 34)));
    assert!(requires_pointer_hit(&request));
    assert!(!requires_visibility(&request));

    let blind = blind_type("hello");
    let request = session
        .preflight_request_for(&blind, Rung::Keyboard, None, false)
        .await;
    assert_eq!(request_action_name(&request), "type");
    assert!(request_target_point(&request).is_none());
    assert!(request_target_role(&request).is_none());
    assert!(!requires_pointer_hit(&request));
    assert!(requires_visibility(&request));

    let key = DesktopAction::KeyPress {
        keys: vec!["ctrl".to_string(), "c".to_string()],
    };
    let request = session
        .preflight_request_for(&key, Rung::Keyboard, None, false)
        .await;
    assert_eq!(request_action_name(&request), "key_press");
    assert!(request_target_point(&request).is_none());
    assert!(!requires_pointer_hit(&request));
    assert!(requires_visibility(&request));

    let click = click_element("e1");
    let request = session
        .preflight_request_for(&click, Rung::AxAction, None, false)
        .await;
    assert_eq!(request_action_name(&request), "click");
    assert_eq!(request_target_token(&request).as_deref(), Some("e1"));
    assert!(!requires_pointer_hit(&request));
    assert!(requires_visibility(&request));

    let coordinate_click = click_coord(4, 5);
    let request = session
        .preflight_request_for(&coordinate_click, Rung::Pixel, None, false)
        .await;
    assert_eq!(request_target_point(&request), Some(Point::new(4, 5)));
    assert!(requires_pointer_hit(&request));
    assert!(requires_visibility(&request));

    let typed = DesktopAction::Type {
        text: "fill".to_string(),
        target: Some(ClickTarget::ElementId("e1".to_string())),
        replace: false,
        interval_ms: None,
    };
    let request = session
        .preflight_request_for(&typed, Rung::Keyboard, None, false)
        .await;
    assert_eq!(request_target_token(&request).as_deref(), Some("e1"));
    assert!(requires_pointer_hit(&request));
    assert!(requires_visibility(&request));

    let sensitive = session
        .preflight_request_for(&click, Rung::AxAction, None, true)
        .await;
    assert!(sensitive.sensitive);
}

#[tokio::test]
async fn observation_binding_is_recorded_and_epoch_advances_only_on_change() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    let session = probe_session(&adapter);
    assert_eq!(session.observation_epoch().await, 0);
    assert!(session.current_observation().await.is_none());

    let click = click_element("e1");
    let request = session
        .preflight_request_for(&click, Rung::AxAction, None, false)
        .await;
    assert_eq!(request.binding, Some(sample_binding(1)));
    assert_eq!(session.observation_epoch().await, 1);
    assert_eq!(session.current_observation().await, Some(sample_binding(1)));

    let _ = session
        .preflight_request_for(&click, Rung::AxAction, None, false)
        .await;
    assert_eq!(session.observation_epoch().await, 1, "an unchanged binding keeps the epoch");

    adapter.set_binding(Some(sample_binding(2)));
    let request = session
        .preflight_request_for(&click, Rung::AxAction, None, false)
        .await;
    assert_eq!(request.binding, Some(sample_binding(2)));
    assert_eq!(session.observation_epoch().await, 2);
    assert_eq!(session.current_observation().await, Some(sample_binding(2)));
}

#[tokio::test]
async fn batch_admission_shares_one_binding_across_batchable_actions() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    let session = probe_session(&adapter);
    let actions = vec![click_coord(10, 20), blind_type("hi")];

    let admission = session.admit_batch(&actions).await;
    assert!(admission.admitted);
    assert!(admission.refused_index.is_none());
    assert!(admission.refusal.is_none());
    assert!(admission.detail.is_none());
    assert_eq!(admission.lane.as_deref(), Some("desktop-input"));
    assert_eq!(admission.observation, Some(sample_binding(1)));
    assert_eq!(admission.observation_epoch, 1);
    assert_eq!(session.batch_admission().await, Some(admission));

    let requests = adapter.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(request_action_name(&requests[0]), "click");
    assert!(requires_pointer_hit(&requests[0]));
    assert_eq!(request_action_name(&requests[1]), "type");
    assert!(!requires_pointer_hit(&requests[1]));
    for request in &requests {
        assert_eq!(request.binding, Some(sample_binding(1)));
        assert_eq!(request.session_id.as_deref(), Some("conv-test"));
    }
    assert!(
        adapter.executed().is_empty(),
        "admission preflights the batch without dispatching it"
    );
}

#[tokio::test]
async fn batch_admission_refuses_mixed_lane_before_preflight() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    let session = probe_session(&adapter);
    let actions = vec![click_coord(1, 1), DesktopAction::Wait { milliseconds: 5 }];

    let admission = session.admit_batch(&actions).await;
    assert!(!admission.admitted);
    assert_eq!(admission.refused_index, Some(1));
    assert_eq!(admission.lane.as_deref(), Some("desktop-input"));
    let refusal = admission.refusal.expect("lane refusal");
    assert_eq!(refusal.code, PreflightRefusalCode::BackendUnavailable);
    let detail = admission.detail.expect("lane refusal detail");
    assert!(detail.contains("action 1 (wait) is not batchable"), "{detail}");
    assert_eq!(adapter.requests().len(), 1, "admission stops at the first non-lane action");
    assert!(adapter.executed().is_empty());
}

#[tokio::test]
async fn batch_admission_refuses_unbatchable_first_action() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    let session = probe_session(&adapter);
    let actions = vec![DesktopAction::Wait { milliseconds: 5 }];

    let admission = session.admit_batch(&actions).await;
    assert!(!admission.admitted);
    assert_eq!(admission.refused_index, Some(0));
    assert!(admission.lane.is_none());
    let detail = admission.detail.expect("lane refusal detail");
    assert!(detail.contains("is not on a batchable lane"), "{detail}");
    assert!(adapter.requests().is_empty());
    assert!(adapter.executed().is_empty());
}

#[tokio::test]
async fn batch_admission_stops_at_first_adapter_refusal() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    adapter.push_verdicts([
        PreflightVerdict::Proceed,
        PreflightVerdict::Refused(PreflightRefusal::new(
            PreflightRefusalCode::FocusChanged,
            "other window focused",
        )),
    ]);
    let session = probe_session(&adapter);
    let actions = vec![click_coord(10, 20), blind_type("hi")];

    let admission = session.admit_batch(&actions).await;
    assert!(!admission.admitted);
    assert_eq!(admission.refused_index, Some(1));
    let refusal = admission.refusal.as_ref().expect("adapter refusal");
    assert_eq!(refusal.code, PreflightRefusalCode::FocusChanged);
    assert_eq!(refusal.detail, "other window focused");
    assert_eq!(admission.detail.as_deref(), Some("other window focused"));
    assert_eq!(admission.lane.as_deref(), Some("desktop-input"));
    assert_eq!(admission.observation, Some(sample_binding(1)));
    assert_eq!(admission.observation_epoch, 1);
    assert_eq!(session.batch_admission().await, Some(admission));

    let requests = adapter.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.binding, Some(sample_binding(1)));
    }
    assert!(
        session.last_preflight_refusal().await.is_none(),
        "admission alone does not record an executed refusal"
    );
}

#[tokio::test]
async fn admitted_batch_executes_without_reasking_adapter() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    let session = probe_session(&adapter);
    let actions = vec![click_coord(10, 20), blind_type("hi")];

    let admission = session.admit_batch(&actions).await;
    assert!(admission.admitted);
    assert_eq!(adapter.requests().len(), 2);

    let first = session
        .execute_in_batch(actions[0].clone(), false)
        .await
        .expect("admitted first action");
    assert!(first.result.success);
    let first_data = first.result.data.as_ref().expect("preflight data");
    let first_preflight = &first_data["preflight"];
    assert_eq!(first_preflight["verdict"], "proceed");
    assert_eq!(first_preflight["batch_index"], 0);
    assert_eq!(first_preflight["batch_lane"], "desktop-input");
    assert_eq!(first_preflight["batch_observation_epoch"], 1);
    assert_eq!(first_preflight["observation_epoch"], 1);
    assert!(first_preflight.get("refusal_code").is_none());
    assert!(first_preflight["elapsed_ms"].is_u64());
    assert_eq!(
        adapter.requests().len(),
        2,
        "the admitted batch must not re-run adapter preflight"
    );
    assert_eq!(adapter.executed().len(), 1);

    let second = session
        .execute_in_batch(actions[1].clone(), false)
        .await
        .expect("admitted second action");
    assert!(second.result.success);
    let second_data = second.result.data.as_ref().expect("preflight data");
    let second_preflight = &second_data["preflight"];
    assert_eq!(second_preflight["verdict"], "proceed");
    assert_eq!(second_preflight["batch_index"], 1);
    assert_eq!(second_preflight["batch_lane"], "desktop-input");
    assert_eq!(second_preflight["batch_observation_epoch"], 1);
    assert_eq!(adapter.requests().len(), 2);
    assert_eq!(adapter.executed().len(), 2);

    session.clear_batch_admission().await;
    assert!(session.batch_admission().await.is_none());
}

#[tokio::test]
async fn admission_refusal_stops_batch_before_refused_action_dispatches() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    adapter.push_verdicts([
        PreflightVerdict::Proceed,
        PreflightVerdict::Refused(PreflightRefusal::new(
            PreflightRefusalCode::FocusChanged,
            "other window focused",
        )),
    ]);
    let session = probe_session(&adapter);
    let actions = vec![
        click_coord(10, 20),
        click_coord(30, 40),
        blind_type("ignored"),
    ];

    let admission = session.admit_batch(&actions).await;
    assert!(!admission.admitted);
    assert_eq!(admission.refused_index, Some(1));
    assert_eq!(adapter.requests().len(), 2);
    assert!(adapter.executed().is_empty());

    let first = session
        .execute_in_batch(actions[0].clone(), false)
        .await
        .expect("first action admitted");
    assert!(first.result.success);
    assert_eq!(first.result.data.as_ref().expect("data")["preflight"]["batch_index"], 0);
    assert_eq!(adapter.executed().len(), 1);
    assert_eq!(adapter.requests().len(), 2);

    let second = session
        .execute_in_batch(actions[1].clone(), false)
        .await
        .expect("refusal is an outcome");
    assert!(!second.result.success);
    assert_eq!(second.verification, StepVerification::Unverifiable);
    let message = &second.result.message;
    assert!(message.contains("refused: focus_changed: other window focused"), "{message}");
    let data = second.result.data.as_ref().expect("refusal data");
    assert_eq!(data["refusal_code"], "focus_changed");
    assert_eq!(data["refusal_requires_reobserve"], true);
    let preflight = &data["preflight"];
    assert_eq!(preflight["verdict"], "refuse");
    assert_eq!(preflight["batch_index"], 1);
    assert_eq!(preflight["batch_lane"], "desktop-input");
    assert_eq!(preflight["batch_observation_epoch"], 1);
    assert_eq!(preflight["refusal_code"], "focus_changed");
    assert!(
        preflight["recovery"]
            .as_str()
            .is_some_and(|recovery| recovery.contains("re-observe")),
        "{preflight}"
    );

    let evidence = second.evidence.expect("refusal evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.retry, RetryDisposition::Safe);
    assert_eq!(evidence.dispatched, Some(false));
    assert!(evidence.escalation.is_none());
    let refusal = evidence
        .preflight_refusal
        .as_ref()
        .expect("structured refusal");
    assert_eq!(refusal.code, PreflightRefusalCode::FocusChanged);
    assert_eq!(second.result.evidence, Some(evidence));
    assert_eq!(adapter.executed().len(), 1, "the refused action must not dispatch");
    assert_eq!(
        adapter.requests().len(),
        2,
        "no preflight is re-run for the refused admitted action"
    );
    assert_eq!(
        session
            .last_preflight_refusal()
            .await
            .expect("recorded refusal")
            .code,
        PreflightRefusalCode::FocusChanged
    );
    assert_eq!(session.consecutive_failures().await, 0);
    assert!(second.reflection.is_some(), "a refusal feeds reflection");
}

#[tokio::test]
async fn standalone_preflight_refusal_is_structured_and_not_delivered() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    let refusal = PreflightRefusal::new(PreflightRefusalCode::StaleObservation, "window replaced")
        .with_recovery("custom recovery");
    adapter.push_verdicts([PreflightVerdict::Refused(refusal.clone())]);
    let session = probe_session(&adapter);

    let outcome = session
        .execute(click_coord(1, 2))
        .await
        .expect("a refusal is an outcome");

    assert!(!outcome.result.success);
    assert_eq!(
        outcome.result.message,
        "refused: stale_observation: window replaced — custom recovery"
    );
    assert_eq!(outcome.verification, StepVerification::Unverifiable);
    assert!(adapter.executed().is_empty());
    let requests = adapter.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(request_action_name(&requests[0]), "click");
    assert_eq!(requests[0].binding, Some(sample_binding(1)));
    assert!(requires_pointer_hit(&requests[0]));

    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.rung, Rung::Pixel);
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.retry, RetryDisposition::Safe);
    assert_eq!(evidence.dispatched, Some(false));
    assert!(evidence.escalation.is_none());
    assert_eq!(evidence.recovery.as_deref(), Some("custom recovery"));
    assert_eq!(evidence.preflight_refusal, Some(refusal.clone()));
    assert_eq!(outcome.result.evidence, Some(evidence));

    let data = outcome.result.data.as_ref().expect("preflight data");
    assert_eq!(data["refusal_code"], "stale_observation");
    assert_eq!(data["refusal_requires_reobserve"], true);
    assert_eq!(data["preflight_refusal"]["code"], "stale_observation");
    assert_eq!(data["preflight_refusal"]["detail"], "window replaced");
    assert_eq!(data["preflight_refusal"]["recovery"], "custom recovery");
    let preflight = &data["preflight"];
    assert_eq!(preflight["verdict"], "refuse");
    assert_eq!(preflight["refusal_code"], "stale_observation");
    assert_eq!(preflight["recovery"], "custom recovery");
    assert_eq!(preflight["observation_epoch"], 1);
    assert!(preflight["elapsed_ms"].is_u64());
    assert!(preflight.get("batch_index").is_none());

    assert!(outcome.timing.preflight_ms.is_some());
    assert_eq!(outcome.timing.dispatch_ms, Some(0));
    assert!(outcome.timing.safety_ms.is_some());
    assert_eq!(session.last_preflight_refusal().await, Some(refusal));
    assert_eq!(session.consecutive_failures().await, 0);
    assert_eq!(session.current_observation().await, Some(sample_binding(1)));
}

#[tokio::test]
async fn input_not_ready_refuses_without_calling_adapter_preflight() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    adapter.set_input_state(false, CleanupState::Pending);
    let session = probe_session(&adapter);

    let outcome = session
        .execute(click_coord(1, 2))
        .await
        .expect("a refusal is an outcome");

    assert!(!outcome.result.success);
    assert!(
        outcome.result.message.contains("refused: input_not_ready")
            && outcome.result.message.contains("input is blocked"),
        "{}",
        outcome.result.message
    );
    assert!(
        adapter.requests().is_empty(),
        "the adapter is not called while input is blocked"
    );
    assert!(adapter.executed().is_empty());
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.retry, RetryDisposition::Safe);
    assert_eq!(evidence.dispatched, Some(false));
    assert!(evidence.escalation.is_none());
    let refusal = evidence.preflight_refusal.expect("structured refusal");
    assert_eq!(refusal.code, PreflightRefusalCode::InputNotReady);

    let data = outcome.result.data.as_ref().expect("refusal data");
    assert_eq!(data["refusal_code"], "input_not_ready");
    assert_eq!(data["refusal_requires_reobserve"], false);
    let preflight = &data["preflight"];
    assert_eq!(preflight["verdict"], "refuse");
    assert_eq!(preflight["refusal_code"], "input_not_ready");
    assert_eq!(preflight["observation_epoch"], 1);
    assert!(
        preflight["recovery"]
            .as_str()
            .is_some_and(|recovery| recovery.contains("cleanup")),
        "{preflight}"
    );
    assert_eq!(
        session
            .last_preflight_refusal()
            .await
            .expect("recorded refusal")
            .code,
        PreflightRefusalCode::InputNotReady
    );
    assert_eq!(session.consecutive_failures().await, 0);
    assert!(outcome.timing.preflight_ms.is_some());
    assert_eq!(outcome.timing.dispatch_ms, Some(0));
}

#[tokio::test]
async fn provider_protected_target_refuses_before_preflight() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    adapter.set_protected(true);
    let session = probe_session(&adapter);

    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("a refusal is an outcome");

    assert!(!outcome.result.success);
    assert!(outcome.sensitive_target);
    assert!(
        outcome.result.message.contains("refused") && outcome.result.message.contains("sensitive"),
        "{}",
        outcome.result.message
    );
    assert!(
        adapter.requests().is_empty(),
        "the provider gate refuses before native preflight"
    );
    assert!(adapter.executed().is_empty());
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.rung, Rung::Pixel);
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.retry, RetryDisposition::Safe);
    assert_eq!(evidence.dispatched, Some(false));
    assert!(evidence.escalation.is_none());
    let refusal = evidence.preflight_refusal.expect("structured refusal");
    assert_eq!(refusal.code, PreflightRefusalCode::TargetSensitive);
    assert!(refusal.recovery.contains("confirm"), "{}", refusal.recovery);

    let data = outcome.result.data.as_ref().expect("refusal data");
    assert_eq!(data["refusal_code"], "target_sensitive");
    assert_eq!(data["refusal_requires_reobserve"], true);
    assert_eq!(data["preflight_refusal"]["code"], "target_sensitive");
    let preflight = &data["preflight"];
    assert_eq!(preflight["verdict"], "refuse");
    assert_eq!(preflight["refusal_code"], "target_sensitive");
    assert!(
        preflight["recovery"]
            .as_str()
            .is_some_and(|recovery| recovery.contains("confirm")),
        "{preflight}"
    );
    assert_eq!(preflight["observation_epoch"], 0);
    assert_eq!(outcome.timing, StepTiming::default());
    assert_eq!(
        session
            .last_preflight_refusal()
            .await
            .expect("recorded refusal")
            .code,
        PreflightRefusalCode::TargetSensitive
    );
    assert_eq!(session.consecutive_failures().await, 0);
}

#[tokio::test]
async fn tree_scanned_sensitive_target_refuses_before_preflight() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    adapter.set_tree(vec![UiElement {
        id: "e1".to_string(),
        role: "text_field".to_string(),
        label: Some("Password".to_string()),
        value: None,
        bounds: Some(Rect::new(90, 90, 20, 20)),
        enabled: Tri::Known(true),
        focused: Tri::Unknown,
        actions: None,
        children: Vec::new(),
        children_count: None,
        truncated: false,
        protected: false,
    }]);
    let session = probe_session(&adapter);

    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("a refusal is an outcome");

    assert!(!outcome.result.success);
    assert!(outcome.sensitive_target);
    assert!(!outcome.sensitive_before.is_empty());
    assert!(
        adapter.requests().is_empty(),
        "the sensitive tree gate refuses before native preflight"
    );
    assert!(adapter.executed().is_empty());
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert!(evidence.escalation.is_none());
    assert_eq!(
        evidence.preflight_refusal.expect("refusal").code,
        PreflightRefusalCode::TargetSensitive
    );

    let data = outcome.result.data.as_ref().expect("refusal data");
    assert_eq!(data["refusal_code"], "target_sensitive");
    assert_eq!(data["refusal_requires_reobserve"], true);
    assert_eq!(data["preflight"]["verdict"], "refuse");
    assert_eq!(data["preflight"]["refusal_code"], "target_sensitive");
    assert_eq!(session.consecutive_failures().await, 0);
}

#[tokio::test]
async fn runtime_checkpoint_state_captures_observation_and_pending_input_owner() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    let session = probe_session(&adapter);
    let _ = session
        .preflight_request_for(&click_element("e1"), Rung::AxAction, None, false)
        .await;

    let clean = session
        .runtime_checkpoint_state(Some("run-7".to_string()))
        .await;
    assert_eq!(clean.observation, Some(sample_binding(1)));
    assert_eq!(clean.observation_epoch, 1);
    assert_eq!(clean.input_cleanup, CleanupState::NotNeeded);
    assert!(!clean.held_input_pending);
    assert!(clean.input_owner.is_none());

    adapter.set_input_state(false, CleanupState::Pending);
    let pending = session
        .runtime_checkpoint_state(Some("run-7".to_string()))
        .await;
    assert_eq!(pending.observation, Some(sample_binding(1)));
    assert_eq!(pending.observation_epoch, 1);
    assert_eq!(pending.input_cleanup, CleanupState::Pending);
    assert!(pending.held_input_pending);
    let owner = pending.input_owner.expect("pending input owner");
    assert_eq!(owner.session_id.as_deref(), Some("conv-test"));
    assert_eq!(owner.run_id.as_deref(), Some("run-7"));
    assert_eq!(owner.step_index, Some(session.step().await));
    assert_eq!(owner.step_index, Some(0));
    assert_eq!(owner.process_id, std::process::id());
}

#[tokio::test]
async fn failed_dispatch_leaves_cleanup_pending_and_blocks_followup_input() {
    let adapter = Arc::new(ProbeAdapter::new().with_binding(sample_binding(1)));
    adapter.set_result_evidence(
        ActionEvidence::new(Rung::Pixel, ActionEffect::Unverifiable)
            .with_delivery(DeliveryDisposition::DeliveredUnverified)
            .with_dispatched(true)
            .with_cleanup(CleanupState::Pending),
    );
    let session = probe_session(&adapter);

    let outcome = session
        .execute(click_coord(1, 2))
        .await
        .expect("dispatch returns an outcome");
    assert_eq!(adapter.executed().len(), 1);
    assert_eq!(adapter.cleanup_calls(), 1);
    assert_eq!(adapter.requests().len(), 1);
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Unverifiable);
    assert_eq!(evidence.cleanup, Some(CleanupState::Failed));
    assert_eq!(evidence.delivery, DeliveryDisposition::DeliveredUnverified);
    assert_eq!(evidence.retry, RetryDisposition::Unsafe);
    assert_eq!(evidence.dispatched, Some(true));
    assert!(evidence.escalation.is_none());
    let recovery = evidence.recovery.as_deref().expect("cleanup recovery");
    assert!(recovery.contains("held-input cleanup"), "{recovery}");
    assert_eq!(outcome.verification, StepVerification::Unverifiable);
    assert_eq!(outcome.result.evidence, Some(evidence));

    let second = session
        .execute(click_coord(3, 4))
        .await
        .expect("a refusal is an outcome");
    assert!(!second.result.success);
    assert_eq!(second.result.data.as_ref().expect("data")["refusal_code"], "input_not_ready");
    assert_eq!(
        second.evidence.expect("evidence").preflight_refusal,
        Some(PreflightRefusal::new(
            PreflightRefusalCode::InputNotReady,
            "a previous input cleanup is pending or failed; input is blocked",
        ))
    );
    assert_eq!(adapter.executed().len(), 1, "no second dispatch");
    assert_eq!(
        adapter.requests().len(),
        1,
        "native preflight is not called while input is blocked"
    );
    assert_eq!(adapter.cleanup_calls(), 1, "nothing new was held to clean up");

    let checkpoint = session
        .runtime_checkpoint_state(Some("run-9".to_string()))
        .await;
    assert_eq!(checkpoint.input_cleanup, CleanupState::Failed);
    assert!(checkpoint.held_input_pending);
    assert!(checkpoint.input_owner.is_some());
}

#[tokio::test]
async fn pending_driver_cleanup_that_succeeds_unblocks_next_input() {
    let adapter = Arc::new(ProbeAdapter::new());
    adapter.set_cleanup_succeeds(true);
    adapter.set_result_evidence(
        ActionEvidence::new(Rung::Pixel, ActionEffect::Unverifiable)
            .with_cleanup(CleanupState::Pending),
    );
    let session = probe_session(&adapter);

    let first = session
        .execute(click_coord(1, 2))
        .await
        .expect("first action");
    assert_eq!(adapter.cleanup_calls(), 1);
    assert!(adapter.input_ready());
    let evidence = first.evidence.expect("evidence");
    assert_eq!(evidence.cleanup, Some(CleanupState::Completed));
    assert_eq!(evidence.effect, ActionEffect::Unverifiable);
    assert_eq!(evidence.retry, RetryDisposition::Unknown);
    assert_eq!(evidence.escalation, Some(Escalation::Foreground));
    assert_eq!(adapter.requests().len(), 1);

    let second = session
        .execute(click_coord(3, 4))
        .await
        .expect("second action");
    assert!(second.result.success);
    assert_eq!(adapter.executed().len(), 2);
    assert_eq!(adapter.requests().len(), 2);
    assert_eq!(adapter.cleanup_calls(), 1);
    let evidence = second.evidence.expect("evidence");
    assert_eq!(evidence.cleanup, Some(CleanupState::NotNeeded));
    assert!(evidence.preflight_refusal.is_none());
}
