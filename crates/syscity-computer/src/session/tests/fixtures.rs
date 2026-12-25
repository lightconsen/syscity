//! Fixtures shared by the session tests: adapters that answer in a known
//! way, and the session builders the tests start from.

use super::*;

pub(super) fn headless_session() -> ComputerSession {
    ComputerSession::new(Arc::new(HeadlessComputerAdapter::new()))
}

/// An adapter that refuses every element-targeted click as stale, the way
/// a real one does after its snapshot has been evicted.
pub(super) struct StaleAdapter;

#[async_trait::async_trait]
impl ComputerAdapter for StaleAdapter {
    async fn screenshot(&self, _region: Option<Rect>) -> crate::Result<Screenshot> {
        Ok(Screenshot::new(String::new(), 100, 100))
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<UiElement>> {
        Ok(Vec::new())
    }

    async fn execute(&self, action: DesktopAction) -> crate::Result<ActionResult> {
        match action {
            DesktopAction::Click { target, .. } | DesktopAction::DoubleClick { target, .. } => {
                Err(ComputerError::StaleElement(format!("{target:?}")))
            }
            _ => Ok(ActionResult::success("ok")),
        }
    }

    async fn wait_for(&self, _condition: WaitCondition, _timeout: Duration) -> crate::Result<bool> {
        Ok(true)
    }

    async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
        Ok(crate::DisplayGeometry::new(vec![
            crate::DisplayInfo::new(0, 0, 100, 100).primary()
        ]))
    }
}

/// An adapter that resolves every element target to one element of a known
/// role, records what reached it, and can pretend the accessibility
/// set-value rung is unsupported.
pub(super) struct LadderAdapter {
    role: String,
    set_value_works: bool,
    /// What the element says about accepting input. `Known(true)` unless a
    /// test is about the disabled pre-check.
    enabled: Tri,
    /// How long every call takes. Zero unless a test is about the budget:
    /// a real desktop call is not instantaneous, and a budget test needs
    /// calls that can outlast it.
    delay: Duration,
    /// How long only a dispatch takes. Lets a budget test reach dispatch and
    /// time out there, rather than exhausting it during perception.
    dispatch_delay: Duration,
    log: tokio::sync::Mutex<Vec<String>>,
}

impl LadderAdapter {
    pub(super) fn new(role: &str, set_value_works: bool) -> Self {
        Self {
            role: role.to_string(),
            set_value_works,
            enabled: Tri::Known(true),
            delay: Duration::ZERO,
            dispatch_delay: Duration::ZERO,
            log: tokio::sync::Mutex::new(Vec::new()),
        }
    }

    /// Make every call take `ms` milliseconds, as a slow desktop would.
    pub(super) fn slow(mut self, ms: u64) -> Self {
        self.delay = Duration::from_millis(ms);
        self
    }

    /// Make only the dispatch call take `ms` milliseconds.
    pub(super) fn slow_dispatch(mut self, ms: u64) -> Self {
        self.dispatch_delay = Duration::from_millis(ms);
        self
    }

    pub(super) async fn pause(&self) {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
    }

    pub(super) async fn pause_dispatch(&self) {
        self.pause().await;
        if !self.dispatch_delay.is_zero() {
            tokio::time::sleep(self.dispatch_delay).await;
        }
    }

    pub(super) fn disabled(mut self) -> Self {
        self.enabled = Tri::Known(false);
        self
    }

    /// The element did not publish its state: not evidence of anything.
    pub(super) fn state_unknown(mut self) -> Self {
        self.enabled = Tri::Unknown;
        self
    }

    pub(super) async fn recorded(&self) -> Vec<String> {
        self.log.lock().await.clone()
    }

    pub(super) async fn record(&self, entry: impl Into<String>) {
        self.log.lock().await.push(entry.into());
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for LadderAdapter {
    async fn screenshot(&self, _region: Option<Rect>) -> crate::Result<Screenshot> {
        self.pause().await;
        Ok(Screenshot::new(String::new(), 100, 100))
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<UiElement>> {
        self.pause().await;
        Ok(Vec::new())
    }

    async fn resolve_target(&self, target: &ClickTarget) -> crate::Result<ActionTarget> {
        let mut resolved = ActionTarget {
            point: Some(crate::Point::new(10, 20)),
            element: Some(crate::element_index::ResolvedElement {
                id: "e1".to_string(),
                role: self.role.clone(),
                label: Some("Field".to_string()),
                center: Some(crate::Point::new(10, 20)),
                bounds: Some(crate::Rect::new(10, 20, 20, 10)),
                path: vec![0, 0],
                actions: None,
                enabled: self.enabled,
                protected: false,
            }),
            app: Some("Test".to_string()),
            snapshot: None,
        };
        if let ClickTarget::Coordinate(point) = target {
            resolved.point = Some(*point);
        }
        Ok(resolved)
    }

    async fn perform_ax_action(
        &self,
        _target: &ActionTarget,
        action: crate::AxAction,
    ) -> crate::Result<ActionResult> {
        self.pause_dispatch().await;
        let confirmed = || crate::ActionEvidence::new(Rung::AxAction, ActionEffect::Confirmed);
        match action {
            crate::AxAction::SetValue { value } => {
                self.record(format!("set_value:{value}")).await;
                if self.set_value_works {
                    Ok(ActionResult::success("value set").with_evidence(confirmed()))
                } else {
                    Err(ComputerError::UnsupportedPlatform(
                        "this control has no settable value".to_string(),
                    ))
                }
            }
            crate::AxAction::Press => {
                self.record("press").await;
                Ok(ActionResult::success("pressed").with_evidence(confirmed()))
            }
            crate::AxAction::Focus => {
                self.record("focus").await;
                Ok(ActionResult::success("focused").with_evidence(confirmed()))
            }
            other => {
                self.record(format!("semantic:{}", other.as_str())).await;
                Ok(ActionResult::success(other.as_str()).with_evidence(confirmed()))
            }
        }
    }

    async fn execute(&self, action: DesktopAction) -> crate::Result<ActionResult> {
        self.pause_dispatch().await;
        match action {
            DesktopAction::Click { target, .. } => {
                self.record(format!("click:{target:?}")).await;
                Ok(ActionResult::success("clicked"))
            }
            DesktopAction::Type { text, replace, interval_ms, .. } => {
                let entry = if !replace && interval_ms.is_none() {
                    format!("type:{text}")
                } else {
                    format!("type:{text}:replace={replace}:interval={interval_ms:?}")
                };
                self.record(entry).await;
                Ok(ActionResult::success("typed"))
            }
            DesktopAction::KeyPress { keys } => {
                self.record(format!("key:{}", keys.join("+"))).await;
                Ok(ActionResult::success("pressed"))
            }
            // A wait really spends its time, so a test can see that the
            // step capped it.
            DesktopAction::Wait { milliseconds } => {
                self.record(format!("wait:{milliseconds}")).await;
                tokio::time::sleep(Duration::from_millis(milliseconds)).await;
                Ok(ActionResult::success("waited"))
            }
            // Recorded so a test can see the automatic park after a hover
            // as a real instruction to the adapter, not a session flag.
            DesktopAction::PointerMove { to } => {
                self.record(format!("pointer_move:{},{}", to.x, to.y)).await;
                Ok(ActionResult::success(format!("moved to ({}, {})", to.x, to.y)))
            }
            _ => Ok(ActionResult::success("ok")),
        }
    }

    async fn wait_for(&self, _condition: WaitCondition, _timeout: Duration) -> crate::Result<bool> {
        Ok(true)
    }

    async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
        Ok(crate::DisplayGeometry::new(vec![
            crate::DisplayInfo::new(0, 0, 100, 100).primary()
        ]))
    }
}

/// A session whose settling does no waiting, for adapters that have no ladder
/// fixture of their own.
pub(super) fn fast_session<A: ComputerAdapter + 'static>(adapter: Arc<A>) -> ComputerSession {
    ComputerSession::new(adapter)
        .with_desktop_authority(crate::authority::DesktopAuthority::new())
        .with_config(SessionConfig {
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

/// A session whose settling does no waiting, so ladder tests stay fast.
pub(super) fn ladder_session(adapter: &Arc<LadderAdapter>) -> ComputerSession {
    ComputerSession::new(adapter.clone()).with_config(SessionConfig {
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

/// The step the read-back tests type through: a `type` with no target, so
/// the tree-less branch has to fall back to the counting rule. Tests that
/// want a target build their own.
#[cfg(feature = "vision")]
pub(super) fn type_step() -> DesktopAction {
    DesktopAction::Type {
        text: String::new(),
        target: None,
        replace: false,
        interval_ms: None,
    }
}

pub(super) fn field(role: &str, value: &str) -> UiElement {
    UiElement {
        id: String::new(),
        role: role.to_string(),
        label: None,
        value: Some(value.to_string()),
        bounds: Some(Rect::new(0, 0, 100, 20)),
        enabled: crate::Tri::Known(true),
        focused: crate::Tri::Unknown,
        actions: None,
        children: Vec::new(),
        children_count: None,
        truncated: false,
        protected: false,
    }
}

pub(super) fn click_element(id: &str) -> DesktopAction {
    DesktopAction::Click {
        target: ClickTarget::ElementId(id.to_string()),
        button: MouseButton::Left,
    }
}

/// An adapter whose element has no accessibility path (so the ax rung is
/// unavailable) and that records which delivery path ran.
pub(super) struct BackgroundAdapter {
    supports: bool,
    log: tokio::sync::Mutex<Vec<String>>,
}

impl BackgroundAdapter {
    pub(super) fn new(supports: bool) -> Arc<Self> {
        Arc::new(Self {
            supports,
            log: tokio::sync::Mutex::new(Vec::new()),
        })
    }

    pub(super) async fn recorded(&self) -> Vec<String> {
        self.log.lock().await.clone()
    }

    pub(super) async fn record(&self, entry: impl Into<String>) {
        self.log.lock().await.push(entry.into());
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for BackgroundAdapter {
    async fn screenshot(&self, _region: Option<Rect>) -> crate::Result<Screenshot> {
        Ok(Screenshot::new(String::new(), 100, 100))
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<UiElement>> {
        Ok(Vec::new())
    }

    async fn resolve_target(&self, target: &ClickTarget) -> crate::Result<ActionTarget> {
        let mut resolved = ActionTarget {
            point: Some(crate::Point::new(10, 20)),
            element: Some(crate::element_index::ResolvedElement {
                id: "e1".to_string(),
                role: "AXButton".to_string(),
                label: Some("Save".to_string()),
                center: Some(crate::Point::new(10, 20)),
                bounds: Some(crate::Rect::new(10, 20, 20, 10)),
                // No path: the accessibility rung cannot run, which is
                // the case background delivery has to answer for.
                path: Vec::new(),
                actions: None,
                enabled: crate::Tri::Known(true),
                protected: false,
            }),
            app: Some("Test".to_string()),
            snapshot: None,
        };
        if let ClickTarget::Coordinate(point) = target {
            resolved.point = Some(*point);
        }
        Ok(resolved)
    }

    async fn execute(&self, action: DesktopAction) -> crate::Result<ActionResult> {
        self.record(format!("foreground:{action:?}")).await;
        Ok(ActionResult::success("done in the foreground"))
    }

    fn supports_background_input(&self) -> bool {
        self.supports
    }

    async fn perform_background(
        &self,
        action: &DesktopAction,
        target: Option<&ActionTarget>,
    ) -> crate::Result<ActionResult> {
        if !self.supports {
            return Err(ComputerError::BackgroundInputUnavailable(
                "nothing can reach this app without the foreground".to_string(),
            ));
        }
        let app = target.and_then(|t| t.app.clone()).unwrap_or_default();
        self.record(format!("background:{app}:{action:?}")).await;
        Ok(ActionResult::success("done in the background")
            .with_evidence(ActionEvidence::new(Rung::Pixel, ActionEffect::Confirmed)))
    }

    async fn wait_for(&self, _condition: WaitCondition, _timeout: Duration) -> crate::Result<bool> {
        Ok(true)
    }
}

pub(super) fn background_session(adapter: &Arc<BackgroundAdapter>) -> ComputerSession {
    ComputerSession::new(adapter.clone()).with_config(SessionConfig {
        settle: SettleConfig {
            initial_delay_ms: 0,
            poll_interval_ms: 0,
            max_rounds: 1,
            stable_threshold: 0.5,
            min_window_ms: 0,
        },
        delivery: DeliveryMode::Background,
        ..SessionConfig::default()
    })
}

/// An adapter whose screen stays on the baseline for a while and only
/// then repaints, the way WebKitGTK does when a native popup is opened.
///
/// Every capture before `paint_after` returns the baseline frame; from
/// then on it returns a visibly different one.
pub(super) struct LatePaintingAdapter {
    screens: std::sync::Mutex<Vec<(std::time::Instant, Screenshot)>>,
    paint_after: Duration,
    started: std::time::Instant,
}

impl LatePaintingAdapter {
    pub(super) fn new(paint_after: Duration) -> Self {
        Self {
            screens: std::sync::Mutex::new(Vec::new()),
            paint_after,
            started: std::time::Instant::now(),
        }
    }

    /// Frames in the order they were handed out, for asserting the loop
    /// kept looking rather than stopping at the first agreement.
    pub(super) fn captures(&self) -> usize {
        self.screens.lock().expect("lock").len()
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for LatePaintingAdapter {
    async fn screenshot(&self, _region: Option<Rect>) -> crate::Result<Screenshot> {
        // Distinct base64 per frame, so `pixel_diff` sees the change a
        // real repaint would produce.
        let painted = self.started.elapsed() >= self.paint_after;
        let frame = if painted {
            "after-the-paint"
        } else {
            "before-the-paint"
        };
        let shot = Screenshot::test_frame(frame);
        self.screens
            .lock()
            .expect("lock")
            .push((std::time::Instant::now(), shot.clone()));
        Ok(shot)
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<UiElement>> {
        Ok(Vec::new())
    }

    async fn execute(&self, _action: DesktopAction) -> crate::Result<ActionResult> {
        Ok(ActionResult::success("clicked"))
    }

    async fn wait_for(&self, _condition: WaitCondition, _timeout: Duration) -> crate::Result<bool> {
        Ok(true)
    }

    async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
        Ok(crate::DisplayGeometry::new(vec![
            crate::DisplayInfo::new(0, 0, 100, 100).primary()
        ]))
    }
}

/// A desktop whose only change is somewhere the click never aimed.
///
/// The baseline frame is blank; every frame after it has one repainted
/// block at `block`. That is a clock ticking in the corner, a notification
/// fading, a neighbouring window redrawing — the screen really did change,
/// and none of it is evidence the click landed.
#[cfg(feature = "vision")]
pub(super) struct CornerPaintingAdapter {
    captures: std::sync::Mutex<usize>,
    block: Rect,
}

#[cfg(feature = "vision")]
impl CornerPaintingAdapter {
    pub(super) fn new(block: Rect) -> Self {
        Self {
            captures: std::sync::Mutex::new(0),
            block,
        }
    }

    /// A 200x200 frame, blank on the first capture and painted afterwards.
    pub(super) fn frame(&self) -> Screenshot {
        use base64::Engine as _;
        let mut count = self.captures.lock().expect("lock");
        let painted = *count > 0;
        *count += 1;
        let mut img = image::RgbImage::new(200, 200);
        if painted {
            for y in self.block.y as u32..(self.block.y as u32 + self.block.height) {
                for x in self.block.x as u32..(self.block.x as u32 + self.block.width) {
                    img.put_pixel(x, y, image::Rgb([255, 255, 255]));
                }
            }
        }
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .expect("a PNG");
        Screenshot::new(
            base64::engine::general_purpose::STANDARD.encode(buf.into_inner()),
            200,
            200,
        )
    }
}

#[cfg(feature = "vision")]
#[async_trait::async_trait]
impl ComputerAdapter for CornerPaintingAdapter {
    async fn screenshot(&self, _region: Option<Rect>) -> crate::Result<Screenshot> {
        Ok(self.frame())
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<UiElement>> {
        Ok(Vec::new())
    }

    async fn execute(&self, _action: DesktopAction) -> crate::Result<ActionResult> {
        Ok(ActionResult::success("clicked"))
    }

    async fn wait_for(&self, _condition: WaitCondition, _timeout: Duration) -> crate::Result<bool> {
        Ok(true)
    }

    async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
        Ok(crate::DisplayGeometry::new(vec![
            crate::DisplayInfo::new(0, 0, 200, 200).primary()
        ]))
    }
}

#[cfg(feature = "vision")]
pub(super) fn corner_session(adapter: &Arc<CornerPaintingAdapter>) -> ComputerSession {
    ComputerSession::new(adapter.clone()).with_config(SessionConfig {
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
