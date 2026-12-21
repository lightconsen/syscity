//! Headless computer adapter — virtual display for CI/CD and server
//! environments.
//!
//! When no physical display is available, this adapter spins up a virtual
//! framebuffer (Xvfb on Linux) so that desktop automation can still run.
//!
//! The adapter owns no capture/input implementation of its own: it starts the
//! Xvfb display, then drives a shared [`crate::platform_linux::X11ComputerAdapter`]
//! connected to that display with fixed bounds. Geometry, PNG capture, the
//! native XTest input ledger and AT-SPI lookups therefore behave exactly as
//! they do on a physical X11 desktop.
//!
//! ```text
//! Agent → HeadlessComputerAdapter → shared X11ComputerAdapter → Xvfb
//!                                     │
//!                                     ├── RandR fixed bounds / binding
//!                                     ├── native X11 screenshot
//!                                     ├── native XTest input + held ledger
//!                                     └── native AT-SPI tree/actions
//! ```
//!
//! Without Xvfb (or without a usable native backend) every GUI operation
//! fails with a clear unavailable diagnostic instead of falling back to
//! duplicated external CLI commands.

use std::time::Duration;

use tracing::warn;

/// Color depths supported by the native X11 capture path and Xvfb.
pub const SUPPORTED_XVFB_DEPTHS: &[u8] = &[24, 32];

/// Options for the private Xvfb display started by
/// [`HeadlessComputerAdapter::with_xvfb_options`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadlessOptions {
    /// Exact X display number to start (`99` for `":99"`). `None` searches
    /// displays 99 through 199 for a free one.
    pub display: Option<u16>,
    /// Framebuffer width in pixels.
    pub width: u32,
    /// Framebuffer height in pixels.
    pub height: u32,
    /// Framebuffer color depth; must be one of [`SUPPORTED_XVFB_DEPTHS`].
    pub depth: u8,
}

impl Default for HeadlessOptions {
    fn default() -> Self {
        Self {
            display: None,
            width: 1920,
            height: 1080,
            depth: 24,
        }
    }
}

impl HeadlessOptions {
    /// Validate that the options can be passed to Xvfb and the native capture
    /// path without silently falling back to other geometry.
    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err("headless display width and height must be greater than 0".to_string());
        }
        if !SUPPORTED_XVFB_DEPTHS.contains(&self.depth) {
            return Err(format!(
                "unsupported headless display depth {}; supported depths are 24 and 32",
                self.depth
            ));
        }
        Ok(())
    }
}

/// Parse a configured X display name such as `":99"` into its display number.
///
/// Screen suffixes (`":99.0"`), bare numbers and empty strings are rejected so
/// a configuration error cannot silently start Xvfb on a different display.
pub fn parse_display_number(value: &str) -> Option<u16> {
    let digits = value.trim().strip_prefix(':')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u16>().ok()
}

#[cfg(any(target_os = "linux", test))]
use crate::backend::{PlatformBackend, PlatformTool};
#[cfg(any(target_os = "linux", test))]
use crate::platform_linux::preflight::SharedObservationTracker;
use crate::platform_linux::x11_native::LinuxNativeBackend;
use crate::platform_linux::X11ComputerAdapter;
use crate::{
    ActionResult, CleanupState, ComputerAdapter, ComputerError, DesktopAction,
    IsolationObservation, IsolationTarget, ObservationBinding, PreflightRequest, PreflightVerdict,
    Rect, Result, Screenshot, UiElement, WaitCondition,
};
#[cfg(test)]
use crate::{ClickTarget, MouseButton};
#[cfg(target_os = "linux")]
use std::sync::Arc;

// ── Virtual Display abstraction ────────────────────────────────────────────

/// A virtual display that can host GUI applications without a physical monitor.
#[async_trait::async_trait]
pub trait VirtualDisplay: Send + Sync {
    /// The DISPLAY value (e.g. ":99") used by X11 clients.
    fn display(&self) -> &str;

    /// Capture a screenshot from the virtual framebuffer.
    async fn capture(&self, region: Option<Rect>) -> Result<Screenshot>;

    /// Size of the virtual framebuffer in pixels, when the display knows it.
    fn geometry(&self) -> Option<(u32, u32)> {
        None
    }

    /// Gracefully shut down the virtual display.
    async fn shutdown(&mut self) -> Result<()>;
}

// ── Linux Xvfb implementation ──────────────────────────────────────────────

/// Xvfb-backed virtual display.
pub struct XvfbDisplay {
    display_num: u16,
    display: String,
    width: u32,
    height: u32,
    depth: u8,
    child: Option<tokio::process::Child>,
}

impl XvfbDisplay {
    fn framebuffer_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Try to start an Xvfb instance with default options (`1920x1080x24`,
    /// first free display in 99..=199).
    pub async fn start(width: u32, height: u32) -> Result<Self> {
        Self::start_with_options(&HeadlessOptions {
            width,
            height,
            ..HeadlessOptions::default()
        })
        .await
    }

    /// Start Xvfb with the configured display, size and depth.
    ///
    /// An explicit display is used exactly: if it is busy or Xvfb exits during
    /// startup the call fails with that display named instead of silently
    /// moving to another one. With `display: None`, displays 99 through 199
    /// are tried in order.
    pub async fn start_with_options(options: &HeadlessOptions) -> Result<Self> {
        options.validate().map_err(ComputerError::Other)?;
        let candidates: Vec<u16> = match options.display {
            Some(number) => vec![number],
            None => (99..=199).collect(),
        };
        let mut failures = Vec::new();
        for display_num in candidates {
            let display = format!(":{}", display_num);
            match Self::try_start(display_num, options.width, options.height, options.depth).await {
                Ok(mut child) => {
                    // Give Xvfb a moment to initialise, then confirm it is
                    // still alive: an already-used display exits immediately
                    // and selecting it made every capture fail with a dead
                    // display.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            failures.push(format!("{display} exited immediately ({status})"));
                            continue;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            failures.push(format!("{display} status check failed: {error}"));
                            continue;
                        }
                    }
                    return Ok(Self {
                        display_num,
                        display,
                        width: options.width,
                        height: options.height,
                        depth: options.depth,
                        child: Some(child),
                    });
                }
                Err(error) => {
                    failures.push(format!("{display} failed to start: {error}"));
                    continue;
                }
            }
        }
        let scope = match options.display {
            Some(number) => format!("configured display :{number}"),
            None => "any display 99-199".to_string(),
        };
        Err(ComputerError::Other(format!(
            "Could not start Xvfb on {scope}: {}",
            failures.join("; ")
        )))
    }

    async fn try_start(
        display_num: u16,
        width: u32,
        height: u32,
        depth: u8,
    ) -> std::io::Result<tokio::process::Child> {
        tokio::process::Command::new("Xvfb")
            .arg(format!(":{}", display_num))
            .arg("-screen")
            .arg("0")
            .arg(format!("{}x{}x{}", width, height, depth))
            .arg("+extension")
            .arg("RANDR")
            .arg("-ac")
            .arg("-nolisten")
            .arg("tcp")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
    }

    /// Width this Xvfb was started with, in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height this Xvfb was started with, in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Color depth this Xvfb was started with.
    pub fn depth(&self) -> u8 {
        self.depth
    }

    /// Display number this Xvfb was started on.
    pub fn display_number(&self) -> u16 {
        self.display_num
    }
}

#[async_trait::async_trait]
impl VirtualDisplay for XvfbDisplay {
    fn display(&self) -> &str {
        &self.display
    }

    async fn capture(&self, region: Option<Rect>) -> Result<Screenshot> {
        // Capture through the same native X11 backend the shared adapter uses,
        // with the fixed geometry this Xvfb was started with.
        let native =
            LinuxNativeBackend::connect_fixed_display(&self.display, self.width, self.height);
        native
            .capture_screen(region, false)
            .map_err(ComputerError::ScreenshotFailed)
    }

    async fn shutdown(&mut self) -> Result<()> {
        if let Some(mut child) = self.child.take() {
            if let Err(e) = child.start_kill() {
                warn!("Failed to kill Xvfb: {}", e);
            }
            if let Err(e) = child.wait().await {
                warn!("Failed to wait for Xvfb exit: {}", e);
            }
        }
        Ok(())
    }

    fn geometry(&self) -> Option<(u32, u32)> {
        Some(self.framebuffer_size())
    }
}

impl Drop for XvfbDisplay {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
    }
}

/// Tool backend for the headless adapter: there are no external platform
/// tools on a virtual display, so every tool call reports "not found" and the
/// shared adapter's native paths are the only source of GUI behaviour.
#[cfg(any(target_os = "linux", test))]
struct HeadlessPlatformBackend;

#[cfg(any(target_os = "linux", test))]
#[async_trait::async_trait]
impl PlatformBackend for HeadlessPlatformBackend {
    async fn execute(
        &self,
        _tool: PlatformTool,
        _args: serde_json::Value,
    ) -> Option<std::result::Result<crate::backend::ToolResult, String>> {
        None
    }
}

// ── Headless Adapter ───────────────────────────────────────────────────────

/// Headless computer adapter that optionally uses a virtual display.
///
/// When a virtual display is running, GUI actions are handled by a shared
/// [`X11ComputerAdapter`] connected to that display. Without one, only
/// non-GUI actions (wait, process management, file tools) are supported and
/// GUI actions report no display.
pub struct HeadlessComputerAdapter {
    virtual_display: Option<Box<dyn VirtualDisplay>>,
    /// Empty for a bare `new()` adapter (not isolated); names the private
    /// Xvfb framebuffer when `with_xvfb()` started one.
    isolation: IsolationObservation,
    /// Shared native X11 adapter bound to the virtual display, when present.
    shared: Option<X11ComputerAdapter>,
    /// Loud diagnostic when the virtual display or native backend is absent.
    unavailable_reason: Option<String>,
}

impl Default for HeadlessComputerAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadlessComputerAdapter {
    /// Create a new headless adapter **without** a virtual display.
    pub fn new() -> Self {
        Self {
            virtual_display: None,
            isolation: IsolationObservation::local(),
            shared: None,
            unavailable_reason: Some(
                "no virtual display is running (Xvfb was not started)".to_string(),
            ),
        }
    }

    /// Create a new headless adapter **with** an Xvfb virtual display,
    /// honoring `[computer.headless]` (or CLI `--headless-display`) options.
    ///
    /// Only available on Linux. On other platforms this falls back to
    /// `new()`.
    pub async fn with_xvfb_options(options: HeadlessOptions) -> Self {
        #[cfg(target_os = "linux")]
        {
            match XvfbDisplay::start_with_options(&options).await {
                Ok(display) => {
                    let display_name = display.display().to_string();
                    let width = display.width();
                    let height = display.height();
                    let depth = display.depth();
                    let connect_deadline = std::time::Instant::now() + Duration::from_secs(2);
                    let mut shared = X11ComputerAdapter::with_native(
                        Arc::new(HeadlessPlatformBackend),
                        LinuxNativeBackend::connect_fixed_display(&display_name, width, height),
                        SharedObservationTracker::default(),
                    );
                    while !shared.native_is_available()
                        && std::time::Instant::now() < connect_deadline
                    {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        shared = X11ComputerAdapter::with_native(
                            Arc::new(HeadlessPlatformBackend),
                            LinuxNativeBackend::connect_fixed_display(&display_name, width, height),
                            SharedObservationTracker::default(),
                        );
                    }
                    let unavailable_reason = if shared.native_is_available() {
                        None
                    } else {
                        let diagnostics = shared.native_diagnostics();
                        Some(
                            diagnostics
                                .get("error")
                                .and_then(|v| v.as_str())
                                .filter(|e| !e.is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| {
                                    "native X11 backend unavailable for virtual display".to_string()
                                }),
                        )
                    };
                    if let Some(reason) = &unavailable_reason {
                        tracing::warn!(
                            display = %display_name,
                            %reason,
                            "Xvfb started but the native X11 backend is unavailable; headless GUI \
                             actions will fail with this diagnostic"
                        );
                    } else {
                        tracing::info!(
                            display = %display_name,
                            width,
                            height,
                            depth,
                            "Xvfb virtual display started with shared native X11 backend"
                        );
                    }
                    let isolation = IsolationObservation::new(
                        IsolationTarget::HeadlessXvfb,
                        display_name.clone(),
                    );
                    Self {
                        virtual_display: Some(Box::new(display)),
                        isolation,
                        shared: Some(shared),
                        unavailable_reason,
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to start Xvfb: {}", e);
                    Self {
                        virtual_display: None,
                        isolation: IsolationObservation::local(),
                        shared: None,
                        unavailable_reason: Some(format!("could not start Xvfb: {e}")),
                    }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = options;
            Self::new()
        }
    }

    /// Create a new headless adapter **with** an Xvfb virtual display using
    /// the defaults (`1920x1080x24`, first free display in 99..=199).
    pub async fn with_xvfb() -> Self {
        Self::with_xvfb_options(HeadlessOptions::default()).await
    }

    /// Start a headless adapter around an already-created virtual display and
    /// shared X11 adapter. Used by tests to exercise the delegation path
    /// without starting Xvfb.
    pub fn with_shared(
        virtual_display: Box<dyn VirtualDisplay>,
        shared: X11ComputerAdapter,
    ) -> Self {
        let unavailable_reason = if shared.native_is_available() {
            None
        } else {
            let diagnostics = shared.native_diagnostics();
            Some(
                diagnostics
                    .get("error")
                    .and_then(|v| v.as_str())
                    .filter(|e| !e.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| "native X11 backend unavailable".to_string()),
            )
        };
        let isolation = IsolationObservation::new(
            IsolationTarget::HeadlessXvfb,
            virtual_display.display().to_string(),
        );
        Self {
            virtual_display: Some(virtual_display),
            isolation,
            shared: Some(shared),
            unavailable_reason,
        }
    }

    fn display(&self) -> Option<&str> {
        self.virtual_display.as_ref().map(|d| d.display())
    }

    /// Live geometry for the isolation evaluator.
    fn live_geometry(&self) -> crate::display::DisplayGeometry {
        match &self.virtual_display {
            Some(display) => {
                match display.geometry() {
                    Some((width, height)) => crate::display::DisplayGeometry::new(vec![
                        crate::display::DisplayInfo::new(0, 0, width, height)
                            .primary()
                            .named("xvfb"),
                    ]),
                    None => crate::display::DisplayGeometry::default(),
                }
            }
            None => crate::display::DisplayGeometry::default(),
        }
    }

    fn wrap_unavailable(&self, context: &str, error: ComputerError) -> ComputerError {
        let Some(reason) = &self.unavailable_reason else {
            return error;
        };
        match error {
            ComputerError::ToolFailed(message)
                if message.contains("not found") || message.contains("unavailable") =>
            {
                ComputerError::ToolFailed(format!(
                    "headless {context} unavailable: {reason} (native path failed: {message})"
                ))
            }
            ComputerError::NoDisplay
            | ComputerError::UnsupportedPlatform(_)
            | ComputerError::Other(_) => {
                ComputerError::ToolFailed(format!("headless {context} unavailable: {reason}"))
            }
            other => other,
        }
    }

    async fn delegate_x11(&self, action: DesktopAction) -> Result<ActionResult> {
        let Some(shared) = &self.shared else {
            return Err(ComputerError::NoDisplay);
        };
        match shared.execute(action).await {
            Ok(result) => Ok(result),
            Err(error) => Err(self.wrap_unavailable("X11 action", error)),
        }
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for HeadlessComputerAdapter {
    async fn screenshot(&self, region: Option<Rect>) -> Result<Screenshot> {
        let shot = if let Some(shared) = &self.shared {
            match shared.screenshot(region).await {
                Ok(shot) => shot,
                Err(error) => return Err(self.wrap_unavailable("screenshot", error)),
            }
        } else if let Some(display) = &self.virtual_display {
            display.capture(region).await?
        } else {
            return Err(ComputerError::NoDisplay);
        };
        if self.isolation.target().is_isolated() {
            if region.is_none() && shot.width > 0 && shot.height > 0 {
                self.isolation.record_capture(
                    Rect::new(0, 0, shot.width, shot.height),
                    1.0,
                    true,
                    None,
                );
            } else {
                // A sub-region (or unmeasured) capture is not a full-display
                // observation and must not authorize the next action.
                self.isolation.clear();
            }
        }
        Ok(shot)
    }

    fn observation_binding(&self) -> Option<ObservationBinding> {
        if self.isolation.target().is_isolated() && self.isolation.binding().is_some() {
            return self.isolation.binding();
        }
        match &self.shared {
            Some(shared) => shared.observation_binding(),
            None => self.isolation.binding(),
        }
    }

    fn isolation_target(&self) -> IsolationTarget {
        self.isolation.target()
    }

    fn mutation_epoch(&self) -> u64 {
        self.shared
            .as_ref()
            .map(|shared| shared.mutation_epoch())
            .unwrap_or(0)
    }

    fn native_preflight_supported(&self) -> bool {
        // An isolated headless target must still go through the session
        // preflight gate (approval, observation and geometry checks). A bare
        // local headless adapter has no running virtual display to consult,
        // so the session keeps its historical direct path while a direct
        // `preflight` call still reports `provider_unavailable` fail-closed.
        self.shared.is_some() || self.isolation.target().is_isolated()
    }

    async fn preflight(&self, request: &PreflightRequest) -> Result<PreflightVerdict> {
        if let Some(shared) = &self.shared {
            let verdict = shared.preflight(request).await?;
            if verdict.refusal().is_some() {
                return Ok(verdict);
            }
            if self.isolation.target().is_isolated() {
                return Ok(self
                    .isolation
                    .evaluate_preflight(request, Ok(self.live_geometry())));
            }
            return Ok(verdict);
        }
        if !self.isolation.target().is_isolated() {
            if matches!(request.action, DesktopAction::Hover { .. }) {
                return Ok(PreflightVerdict::Proceed);
            }
            let refusal = crate::PreflightRefusal::new(
                crate::platform_linux::preflight::PROVIDER_UNAVAILABLE,
                format!(
                    "{} (headless adapter has no running virtual display or shared native \
                     X11 backend)",
                    crate::PreflightRefusal::recovery_for(
                        crate::platform_linux::preflight::PROVIDER_UNAVAILABLE
                    )
                ),
            );
            if !crate::platform_linux::preflight::native_preflight_enforced() {
                tracing::warn!(
                    code = %refusal.code,
                    recovery = %refusal.recovery,
                    "headless native preflight refusal observed in diagnostics-only mode"
                );
                return Ok(PreflightVerdict::Proceed);
            }
            return Ok(PreflightVerdict::Refused(refusal));
        }
        let live = self.live_geometry();
        Ok(self.isolation.evaluate_preflight(request, Ok(live)))
    }

    fn input_ready(&self) -> bool {
        match &self.shared {
            Some(shared) => shared.input_ready(),
            None => true,
        }
    }

    async fn cleanup_input(&self, binding: Option<&ObservationBinding>) -> Result<CleanupState> {
        // A private Xvfb pointer/keys have no readable state to confirm a
        // release against; only a bare (non-isolated) adapter reports that no
        // cleanup is needed.
        if self.isolation.target().is_isolated() {
            return Ok(CleanupState::Unknown);
        }
        match &self.shared {
            Some(shared) => shared.cleanup_input(binding).await,
            None => Ok(CleanupState::NotNeeded),
        }
    }

    async fn display_geometry(&self) -> Result<crate::display::DisplayGeometry> {
        // The virtual framebuffer's geometry is reported by the shared native
        // X11 backend, with fixed Xvfb bounds. Without it, report unknown
        // rather than the host's own monitors: a confident wrong geometry
        // would move every pixel→point conversion onto the host display.
        if let Some(shared) = &self.shared {
            if let Some(geometry) = shared.native_display_geometry() {
                if !geometry.is_empty() {
                    return Ok(geometry);
                }
            }
        }
        Ok(crate::display::DisplayGeometry::default())
    }

    async fn read_ui_tree(&self, app: Option<&str>) -> Result<Vec<UiElement>> {
        let Some(shared) = &self.shared else {
            return Ok(Vec::new());
        };
        match shared.read_ui_tree(app).await {
            Ok(tree) => Ok(tree),
            Err(error) => Err(self.wrap_unavailable("accessibility tree", error)),
        }
    }

    async fn hit_test(
        &self,
        point: crate::Point,
        target: Option<&crate::element_index::ActionTarget>,
    ) -> crate::HitTestResult {
        match &self.shared {
            Some(shared) => shared.hit_test(point, target).await,
            None => crate::HitTestResult::Unknown,
        }
    }

    async fn active_app(&self) -> Option<String> {
        match &self.shared {
            Some(shared) => shared.active_app().await,
            None => None,
        }
    }

    async fn application_at(&self, point: crate::Point) -> Option<String> {
        match &self.shared {
            Some(shared) => shared.application_at(point).await,
            None => None,
        }
    }

    async fn window_app(&self, title_pattern: &str) -> Option<String> {
        match &self.shared {
            Some(shared) => shared.window_app(title_pattern).await,
            None => None,
        }
    }

    async fn perform_ax_action(
        &self,
        target: &crate::element_index::ActionTarget,
        action: crate::AxAction,
    ) -> Result<ActionResult> {
        match &self.shared {
            Some(shared) => shared.perform_ax_action(target, action).await,
            None => Err(ComputerError::UnsupportedPlatform(
                "headless accessibility actions need a running virtual display".to_string(),
            )),
        }
    }

    async fn execute(&self, action: DesktopAction) -> Result<ActionResult> {
        if self.isolation.target().is_isolated() && action.needs_input_lock() {
            self.isolation.clear();
        }
        match action {
            DesktopAction::Screenshot { region } => {
                let ss = self.screenshot(region).await?;
                Ok(ActionResult::success("screenshot captured")
                    .with_data(serde_json::to_value(&ss).unwrap_or_default()))
            }
            DesktopAction::Click { .. }
            | DesktopAction::DoubleClick { .. }
            | DesktopAction::Scroll { .. }
            | DesktopAction::Drag { .. }
            | DesktopAction::Hover { .. }
            | DesktopAction::PointerMove { .. }
            | DesktopAction::Type { .. }
            | DesktopAction::KeyPress { .. }
            | DesktopAction::ClipboardGet
            | DesktopAction::ClipboardSet { .. } => self.delegate_x11(action).await,
            DesktopAction::ReadUiTree { app } => {
                let tree = self.read_ui_tree(app.as_deref()).await?;
                Ok(ActionResult::success(serde_json::to_string(&tree).unwrap_or_default()))
            }
            DesktopAction::Semantic { target, action } => {
                let resolved = self.resolve_target(&target).await?;
                ComputerAdapter::perform_ax_action(self, &resolved, action).await
            }
            DesktopAction::LaunchApp { name, args, wait_for_ready } => {
                let mut cmd = tokio::process::Command::new(&name);
                cmd.args(&args);
                if let Some(d) = self.display() {
                    cmd.env("DISPLAY", d);
                }
                let child = cmd.spawn().map_err(|e| {
                    ComputerError::ToolFailed(format!("Failed to launch {}: {}", name, e))
                })?;
                drop(child);
                if wait_for_ready {
                    let ready = self
                        .wait_for(
                            WaitCondition::ProcessRunning { name: name.clone() },
                            Duration::from_secs(10),
                        )
                        .await?;
                    if !ready {
                        return Ok(ActionResult::error(format!(
                            "Launched {} but it did not appear within 10s",
                            name
                        )));
                    }
                }
                Ok(ActionResult::success(format!("Launched {}", name)))
            }
            DesktopAction::Wait { milliseconds } => {
                tokio::time::sleep(Duration::from_millis(milliseconds)).await;
                Ok(ActionResult::success(format!("Waited {}ms", milliseconds)))
            }
            DesktopAction::GetSystemStatus => {
                let status = tokio::task::spawn_blocking(|| {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.get_status()
                })
                .await
                .map_err(|e| ComputerError::Other(format!("System monitor failed: {}", e)))?;
                Ok(ActionResult::success("System status retrieved")
                    .with_data(serde_json::to_value(&status).unwrap_or_default()))
            }
            DesktopAction::ListProcesses { filter, limit } => {
                let procs = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.list_processes(filter.as_deref(), limit)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Process list failed: {}", e)))?;
                Ok(ActionResult::success(format!("Found {} processes", procs.len()))
                    .with_data(serde_json::to_value(&procs).unwrap_or_default()))
            }
            DesktopAction::KillProcess { pid, name, force } => {
                let killed_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.kill_process(pid, name.as_deref(), force)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Kill failed: {}", e)))??;
                Ok(ActionResult::success(format!("Killed process {}", killed_pid)))
            }
            DesktopAction::RestartProcess { pid, name, force } => {
                let new_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.restart_process(pid, name.as_deref(), force)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Restart failed: {}", e)))??;
                Ok(ActionResult::success(format!("Process restarted, new PID: {}", new_pid)))
            }
            DesktopAction::SetProcessPriority { pid, name, priority } => {
                let updated_pid = tokio::task::spawn_blocking(move || {
                    let mut monitor = crate::system::SystemMonitor::new();
                    monitor.set_process_priority(pid, name.as_deref(), priority)
                })
                .await
                .map_err(|e| ComputerError::Other(format!("Priority change failed: {}", e)))??;
                Ok(ActionResult::success(format!("Priority set for PID {}", updated_pid)))
            }
            DesktopAction::ListWindows
            | DesktopAction::GetWindowGeometry { .. }
            | DesktopAction::MoveWindow { .. }
            | DesktopAction::ResizeWindow { .. }
            | DesktopAction::MinimizeWindow { .. }
            | DesktopAction::MaximizeWindow { .. }
            | DesktopAction::ActivateWindow { .. }
            | DesktopAction::CloseWindow { .. } => self.delegate_x11(action).await,
        }
    }

    async fn wait_for(&self, condition: WaitCondition, timeout: Duration) -> Result<bool> {
        crate::wait::wait_for_condition(self, &condition, timeout).await
    }
}

#[async_trait::async_trait]
impl crate::wait::WaitHost for HeadlessComputerAdapter {
    async fn window_title_matches(&self, pattern: &str) -> bool {
        if let Some(shared) = &self.shared {
            return crate::platform_common::WaitHost::window_title_matches(shared, pattern).await;
        }
        false
    }

    async fn process_running(&self, name: &str) -> bool {
        let output = tokio::process::Command::new("pgrep")
            .arg(name)
            .output()
            .await;
        matches!(output, Ok(out) if out.status.success())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct FakeDisplay {
        display: String,
        width: u32,
        height: u32,
        geometry: Arc<Mutex<Option<(u32, u32)>>>,
    }

    #[async_trait::async_trait]
    impl VirtualDisplay for FakeDisplay {
        fn display(&self) -> &str {
            &self.display
        }

        async fn capture(&self, region: Option<Rect>) -> Result<Screenshot> {
            let (width, height) = region
                .map(|r| (r.width, r.height))
                .unwrap_or((self.width, self.height));
            Ok(Screenshot::new(String::new(), width, height))
        }

        fn geometry(&self) -> Option<(u32, u32)> {
            *self.geometry.lock().unwrap()
        }

        async fn shutdown(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn xvfb_adapter(
        width: u32,
        height: u32,
        geometry: Option<(u32, u32)>,
    ) -> (HeadlessComputerAdapter, Arc<Mutex<Option<(u32, u32)>>>) {
        let geometry = Arc::new(Mutex::new(geometry));
        let display = FakeDisplay {
            display: ":99".to_string(),
            width,
            height,
            geometry: geometry.clone(),
        };
        let adapter = HeadlessComputerAdapter {
            virtual_display: Some(Box::new(display)),
            isolation: IsolationObservation::new(IsolationTarget::HeadlessXvfb, ":99"),
            shared: None,
            unavailable_reason: None,
        };
        (adapter, geometry)
    }

    fn hover_request(binding: Option<ObservationBinding>) -> PreflightRequest {
        PreflightRequest {
            action: DesktopAction::Hover {
                target: ClickTarget::Coordinate(crate::Point::new(5, 5)),
            },
            target: None,
            binding,
            expected_epoch: 0,
            current_epoch: None,
            delivery: crate::DeliveryMode::Foreground,
            rung: None,
            session_id: None,
            sensitive: false,
        }
    }

    #[test]
    fn test_headless_adapter_without_display() {
        let adapter = HeadlessComputerAdapter::new();
        assert!(adapter.display().is_none());
        assert!(adapter.unavailable_reason.is_some());
    }

    #[test]
    fn headless_display_parser_accepts_only_explicit_display_numbers() {
        assert_eq!(parse_display_number(":99"), Some(99));
        assert_eq!(parse_display_number(" :42 "), Some(42));
        assert_eq!(parse_display_number(":0"), Some(0));
        for invalid in ["", "99", ":99.0", ":abc", ":", ":-1", ":65536"] {
            assert_eq!(parse_display_number(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn headless_options_validate_supported_geometry_and_depth() {
        let options = HeadlessOptions {
            display: Some(42),
            width: 1280,
            height: 720,
            depth: 24,
        };
        assert_eq!(options.validate(), Ok(()));
        assert_eq!(HeadlessOptions { depth: 32, ..options.clone() }.validate(), Ok(()));
        assert!(HeadlessOptions { width: 0, ..options.clone() }
            .validate()
            .is_err());
        assert!(HeadlessOptions { height: 0, ..options.clone() }
            .validate()
            .is_err());
        for depth in [0, 8, 16, 30, 33] {
            assert!(
                HeadlessOptions { depth, ..options.clone() }
                    .validate()
                    .is_err(),
                "depth {depth} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn headless_without_display_reports_no_display_and_unknown_geometry() {
        let adapter = HeadlessComputerAdapter::new();
        assert!(matches!(adapter.screenshot(None).await, Err(ComputerError::NoDisplay)));
        assert!(matches!(
            adapter
                .execute(DesktopAction::Click {
                    target: ClickTarget::Coordinate(crate::Point::new(1, 2)),
                    button: crate::MouseButton::Left,
                })
                .await,
            Err(ComputerError::NoDisplay)
        ));
        assert!(adapter.display_geometry().await.unwrap().is_empty());
        assert!(adapter.observation_binding().is_none());
        assert!(adapter.input_ready());
        assert!(
            adapter
                .execute(DesktopAction::Wait { milliseconds: 1 })
                .await
                .unwrap()
                .success
        );
    }

    #[tokio::test]
    async fn headless_without_display_delegates_window_actions_and_refuses_preflight() {
        let adapter = HeadlessComputerAdapter::new();
        for action in [
            DesktopAction::ListWindows,
            DesktopAction::GetWindowGeometry {
                title_pattern: "Firefox".to_string(),
            },
            DesktopAction::ActivateWindow {
                title_pattern: "Firefox".to_string(),
            },
            DesktopAction::CloseWindow {
                title_pattern: "Firefox".to_string(),
            },
            DesktopAction::MoveWindow {
                title_pattern: "Firefox".to_string(),
                x: 10,
                y: 20,
            },
            DesktopAction::ResizeWindow {
                title_pattern: "Firefox".to_string(),
                width: 640,
                height: 480,
            },
            DesktopAction::MinimizeWindow {
                title_pattern: "Firefox".to_string(),
            },
            DesktopAction::MaximizeWindow {
                title_pattern: "Firefox".to_string(),
            },
        ] {
            assert!(
                matches!(adapter.execute(action).await, Err(ComputerError::NoDisplay)),
                "headless window action must delegate to the shared X11 adapter"
            );
        }
        let request = crate::PreflightRequest::new(DesktopAction::ListWindows, 0);
        let verdict = adapter.preflight(&request).await.unwrap();
        if crate::platform_linux::preflight::native_preflight_enforced() {
            let refusal = verdict.refusal().expect("no display must refuse preflight");
            assert_eq!(refusal.code, crate::platform_linux::preflight::PROVIDER_UNAVAILABLE);
            assert!(refusal.recovery.contains("virtual display"));
        } else {
            assert!(verdict.is_proceed());
        }
        assert!(adapter.window_app("Firefox").await.is_none());
    }

    #[tokio::test]
    async fn headless_shared_unavailable_x11_reports_clear_diagnostic() {
        struct FakeVirtualDisplay;
        #[async_trait::async_trait]
        impl VirtualDisplay for FakeVirtualDisplay {
            fn display(&self) -> &str {
                ":250"
            }
            async fn capture(&self, _region: Option<Rect>) -> Result<Screenshot> {
                Err(ComputerError::NoDisplay)
            }
            async fn shutdown(&mut self) -> Result<()> {
                Ok(())
            }
        }
        let shared = X11ComputerAdapter::with_native(
            Arc::new(HeadlessPlatformBackend),
            LinuxNativeBackend::unavailable("fake X11 unavailable"),
            SharedObservationTracker::default(),
        );
        let adapter = HeadlessComputerAdapter::with_shared(Box::new(FakeVirtualDisplay), shared);
        assert_eq!(adapter.display(), Some(":250"));
        let error = adapter
            .screenshot(None)
            .await
            .expect_err("unavailable screenshot must fail");
        let text = error.to_string();
        assert!(
            text.contains("headless screenshot unavailable")
                && text.contains("fake X11 unavailable"),
            "unexpected diagnostic: {text}"
        );
        assert!(adapter.display_geometry().await.unwrap().is_empty());
        assert!(adapter.observation_binding().is_none());
        let click = adapter
            .execute(DesktopAction::Click {
                target: ClickTarget::Coordinate(crate::Point::new(10, 20)),
                button: crate::MouseButton::Left,
            })
            .await
            .expect("unavailable headless input must fail closed as a structured refusal");
        assert!(!click.success);
        let click_data = click.data.expect("input refusal data");
        assert_eq!(click_data["refusal_code"], "provider_unavailable");
        assert_eq!(click_data["backend"], "x11_native");
        let click_evidence = click.evidence.expect("input refusal evidence");
        assert_eq!(click_evidence.effect, crate::ActionEffect::Refused);
        assert_eq!(click_evidence.delivery, crate::DeliveryDisposition::NotDelivered);
        assert_eq!(click_evidence.retry, crate::RetryDisposition::Safe);
        let activate = adapter
            .execute(DesktopAction::ActivateWindow {
                title_pattern: "Firefox".to_string(),
            })
            .await
            .expect("unavailable headless window mutation must fail closed with a refusal");
        assert!(!activate.success);
        assert_eq!(
            activate.data.expect("window refusal data")["refusal_code"],
            "provider_unavailable"
        );
        let tree_error = adapter
            .read_ui_tree(Some("Firefox"))
            .await
            .expect_err("unavailable shared backend must refuse native AT-SPI");
        let tree_text = tree_error.to_string();
        assert!(
            tree_text.contains("headless accessibility tree unavailable")
                && tree_text.contains("fake X11 unavailable"),
            "unexpected tree diagnostic: {tree_text}"
        );
        let request = crate::PreflightRequest::new(DesktopAction::ListWindows, 0);
        let verdict = adapter.preflight(&request).await.unwrap();
        if crate::platform_linux::preflight::native_preflight_enforced() {
            let refusal = verdict
                .refusal()
                .expect("unavailable shared backend must refuse");
            assert_eq!(refusal.code, crate::platform_linux::preflight::PROVIDER_UNAVAILABLE);
        } else {
            assert!(verdict.is_proceed());
        }
    }

    #[tokio::test]
    async fn a_bare_headless_adapter_is_local_and_unrestricted() {
        let adapter = HeadlessComputerAdapter::new();
        assert_eq!(adapter.isolation_target(), IsolationTarget::Local);
        assert!(adapter.observation_binding().is_none());
        assert_eq!(
            adapter.preflight(&hover_request(None)).await.unwrap(),
            PreflightVerdict::Proceed
        );
        assert_eq!(adapter.cleanup_input(None).await.unwrap(), CleanupState::NotNeeded);
    }

    #[tokio::test]
    async fn an_xvfb_adapter_requires_a_full_capture_and_matching_geometry() {
        let (adapter, geometry) = xvfb_adapter(1280, 800, Some((1280, 800)));
        assert_eq!(adapter.isolation_target(), IsolationTarget::HeadlessXvfb);
        assert!(adapter.observation_binding().is_none());

        let refused = adapter.preflight(&hover_request(None)).await.unwrap();
        assert_eq!(refused.refusal().expect("refusal").code, "isolated_observation_required");

        adapter.screenshot(None).await.unwrap();
        let binding = adapter.observation_binding().expect("binding");
        assert_eq!(binding.backend.as_deref(), Some("headless_xvfb"));
        assert_eq!(binding.display_id.as_deref(), Some(":99"));
        assert_eq!(binding.display_bounds, Some(Rect::new(0, 0, 1280, 800)));
        assert_eq!(binding.display_scale, 1.0);
        assert!(binding.coordinate_space_known);
        assert_eq!(
            adapter
                .preflight(&hover_request(Some(binding.clone())))
                .await
                .unwrap(),
            PreflightVerdict::Proceed
        );
        assert_eq!(adapter.cleanup_input(None).await.unwrap(), CleanupState::Unknown);

        // Live framebuffer geometry changed: the old binding is refused.
        *geometry.lock().unwrap() = Some((1024, 768));
        let refused = adapter
            .preflight(&hover_request(Some(binding)))
            .await
            .unwrap();
        assert_eq!(refused.refusal().expect("refusal").code, "isolated_display_changed");
    }

    #[tokio::test]
    async fn an_xvfb_adapter_with_unknown_geometry_refuses_preflight() {
        let (adapter, _geometry) = xvfb_adapter(1280, 800, None);
        adapter.screenshot(None).await.unwrap();
        let binding = adapter.observation_binding().expect("binding");
        let refused = adapter
            .preflight(&hover_request(Some(binding)))
            .await
            .unwrap();
        assert_eq!(refused.refusal().expect("refusal").code, "isolated_display_unknown");
    }

    #[tokio::test]
    async fn xvfb_subregion_capture_and_effectful_action_clear_the_observation() {
        let (adapter, _geometry) = xvfb_adapter(1280, 800, Some((1280, 800)));

        adapter
            .screenshot(Some(Rect::new(0, 0, 10, 10)))
            .await
            .unwrap();
        assert!(
            adapter.observation_binding().is_none(),
            "a sub-region capture is not a full-display observation"
        );

        adapter.screenshot(None).await.unwrap();
        assert!(adapter.observation_binding().is_some());
        // An effectful action clears the observation before dispatch, even
        // when the action itself then fails.
        let result = adapter
            .execute(DesktopAction::Click {
                target: ClickTarget::ElementId("unsupported".into()),
                button: MouseButton::Left,
            })
            .await;
        assert!(result.is_err());
        assert!(adapter.observation_binding().is_none());
    }
}
