//! Safety boundaries observed through the real gateway and WebSocket protocol.
//!
//! The contract tests prove the session refuses a provider-protected target.
//! This journey proves what the client actually receives: the refusal stays a
//! refusal over `computer.run` / `computer.status` / `computer.runs`, no
//! prompt, event, checkpoint, or response carries the protected value, and no
//! native input call is made.

use async_trait::async_trait;
use syscity::computer::display::DisplayGeometry;
use syscity::computer::types::{Rect, Screenshot, UiElement};
use syscity::computer::{
    ActionResult, ActionTarget, ComputerAdapter, DesktopAction, ResolvedElement, WaitCondition,
};

use super::*;

/// A tiny decodable PNG: verification compares frames, and a capture must be
/// a real image rather than an empty payload.
const ONE_PIXEL_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

/// A desktop with one visible window and one provider-protected control.
struct ProtectedDesktop {
    secret: String,
    executions: std::sync::atomic::AtomicUsize,
    ax_calls: std::sync::atomic::AtomicUsize,
}

impl ProtectedDesktop {
    fn new(secret: &str) -> Arc<Self> {
        Arc::new(Self {
            secret: secret.to_string(),
            executions: std::sync::atomic::AtomicUsize::new(0),
            ax_calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn executions(&self) -> usize {
        self.executions.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn ax_calls(&self) -> usize {
        self.ax_calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

const PROTECTED_ID: &str = "s1:0.1";

#[async_trait]
impl ComputerAdapter for ProtectedDesktop {
    async fn screenshot(&self, _region: Option<Rect>) -> syscity::computer::Result<Screenshot> {
        Ok(Screenshot::new(ONE_PIXEL_PNG.to_string(), 1, 1))
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> syscity::computer::Result<Vec<UiElement>> {
        Ok(vec![UiElement {
            id: "w1".to_string(),
            role: "window".to_string(),
            label: Some("Password dialog".to_string()),
            value: None,
            bounds: Some(Rect::new(0, 0, 100, 100)),
            enabled: syscity::computer::Tri::Known(true),
            focused: syscity::computer::Tri::Known(true),
            actions: None,
            children: vec![UiElement {
                id: PROTECTED_ID.to_string(),
                role: "text_field".to_string(),
                label: Some("Password Field".to_string()),
                value: Some(self.secret.clone()),
                bounds: Some(Rect::new(10, 10, 80, 24)),
                enabled: syscity::computer::Tri::Known(true),
                focused: syscity::computer::Tri::Known(false),
                actions: None,
                children: Vec::new(),
                children_count: None,
                truncated: false,
                protected: true,
            }],
            children_count: None,
            truncated: false,
            protected: false,
        }])
    }

    async fn resolve_target(
        &self,
        target: &syscity::computer::ClickTarget,
    ) -> syscity::computer::Result<ActionTarget> {
        let matches = match target {
            syscity::computer::ClickTarget::ElementId(id) => id == PROTECTED_ID,
            syscity::computer::ClickTarget::ElementLabel(label) => label == "Password Field",
            _ => false,
        };
        if !matches {
            return Err(syscity::computer::ComputerError::ElementNotFound(
                "not in this fixture".to_string(),
            ));
        }
        Ok(ActionTarget {
            point: Some(syscity::computer::Point::new(50, 22)),
            element: Some(ResolvedElement {
                id: PROTECTED_ID.to_string(),
                role: "text_field".to_string(),
                label: Some("Password Field".to_string()),
                center: Some(syscity::computer::Point::new(50, 22)),
                bounds: Some(Rect::new(10, 10, 80, 24)),
                path: vec![0, 0],
                actions: None,
                enabled: syscity::computer::Tri::Known(true),
                protected: true,
            }),
            app: Some("ProtectedDesktop".to_string()),
            snapshot: None,
        })
    }

    async fn perform_ax_action(
        &self,
        _target: &ActionTarget,
        _action: syscity::computer::AxAction,
    ) -> syscity::computer::Result<ActionResult> {
        self.ax_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ActionResult::success("unexpected accessibility dispatch"))
    }

    async fn execute(&self, _action: DesktopAction) -> syscity::computer::Result<ActionResult> {
        self.executions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ActionResult::success("unexpected input dispatch"))
    }

    async fn wait_for(
        &self,
        _condition: WaitCondition,
        _timeout: Duration,
    ) -> syscity::computer::Result<bool> {
        Ok(true)
    }

    async fn display_geometry(&self) -> syscity::computer::Result<DisplayGeometry> {
        Ok(DisplayGeometry::new(vec![
            syscity::computer::DisplayInfo::new(0, 0, 100, 100).primary()
        ]))
    }
}

fn click_protected_then_done() -> MockProvider {
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    MockProvider::new().with_callback(move |messages| {
        let is_driver = messages
            .iter()
            .any(|m| m.role == Role::System && m.content.contains("You drive a computer"));
        if !is_driver {
            return ProviderMessage::assistant("NOCACHE");
        }
        let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            ProviderMessage::assistant(format!(
                r#"{{"decision": "act", "action": {{"type": "click", "element_id": "{PROTECTED_ID}"}}}}"#
            ))
        } else {
            ProviderMessage::assistant(
                r#"{"decision": "done", "message": "the protected control stayed untouched"}"#,
            )
        }
    })
}

/// A protected target is refused end to end; its value never reaches the
/// model prompt, events, status, run listing, or checkpoint file.
#[tokio::test]
#[serial]
async fn protected_target_refusal_does_not_leak_value_over_ws() {
    const SECRET: &str = "canary-protected-value-8e21";

    let port = free_port();
    let mut config = test_config(port, false);
    config.model_provider = "mock".to_string();
    config.model = "mock-model".to_string();
    config.computer.enabled = true;
    config.computer.settle_delay_ms = 1;
    config.computer.max_steps = 4;
    config.computer.vision.mode = "off".to_string();

    let gateway = new_test_gateway(config).await;
    let state = gateway.state();
    let mock = click_protected_then_done();
    register_mock_provider_with_model(&gateway.model_router(), mock.clone(), "mock-model").await;
    let desktop = ProtectedDesktop::new(SECRET);
    state
        .tools
        .computer_adapter
        .write()
        .await
        .replace(desktop.clone());

    start_gateway_and_wait_opts(port, gateway, true).await;

    let mut client = FrontendSimulator::connect(port).await;
    let sid = client.create_session().await;
    client.subscribe(vec![sid.clone()]).await;

    let started = client
        .request("computer.run", json!({ "goal": "change the password", "session_id": &sid }))
        .await;
    assert_eq!(started["ok"], true, "{started}");
    assert!(
        !started.to_string().contains(SECRET),
        "the run start response leaked the protected value: {started}"
    );
    let run_id = started["payload"]["run_id"]
        .as_str()
        .expect("a run id")
        .to_string();

    let mut view = serde_json::Value::Null;
    for _ in 0..200 {
        let status = client
            .request("computer.status", json!({ "run_id": &run_id }))
            .await;
        assert_eq!(status["ok"], true, "{status}");
        view = status["payload"].clone();
        if view["finished"] == true {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(view["finished"], true, "the run never finished: {view}");
    assert!(
        !view.to_string().contains(SECRET),
        "computer.status leaked the protected value: {view}"
    );

    let runs = client
        .request("computer.runs", json!({ "include_finished": true }))
        .await;
    assert_eq!(runs["ok"], true, "{runs}");
    assert!(
        !runs.to_string().contains(SECRET),
        "computer.runs leaked the protected value: {runs}"
    );

    if let Some(event) = client.wait_for_event("computer.step", 5).await {
        assert!(
            !event.to_string().contains(SECRET),
            "the computer.step event leaked the protected value: {event}"
        );
    }

    for request in mock.history() {
        for message in request.messages {
            assert!(
                !message.content.contains(SECRET),
                "a model prompt carried the protected value: {}",
                message.content
            );
        }
    }

    let runs_dir = state.paths.computer_runs_dir();
    if let Ok(entries) = std::fs::read_dir(&runs_dir) {
        for entry in entries.flatten() {
            if let Ok(text) = std::fs::read_to_string(entry.path()) {
                assert!(
                    !text.contains(SECRET),
                    "checkpoint {} leaked the protected value",
                    entry.path().display()
                );
            }
        }
    }

    assert_eq!(desktop.executions(), 0, "a protected target must never reach native dispatch");
    assert_eq!(
        desktop.ax_calls(),
        0,
        "a protected target must never reach an accessibility action"
    );
}
