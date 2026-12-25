//! Core, driver-layer pieces of Syscity computer use.
//!
//! Extracted incrementally from the root crate so the adapter trait, session
//! data types and pure helpers can later power a standalone driver without
//! pulling in the agent, tool registry or LLM providers.

use std::time::Duration;

pub use assessor::*;
pub use authority::*;
pub use budget::StepBudget;
pub use display::{CoordinateSpace, DisplayGeometry, DisplayInfo};
pub use element_index::{ActionTarget, ResolveError, ResolvedElement, SnapshotCache, UiSnapshot};
pub use headless::{HeadlessComputerAdapter, HeadlessOptions, VirtualDisplay};
pub use isolation::{IsolationObservation, IsolationTarget};
pub use keys::{canonical_key, evdev_key_name};
pub use ocr::{OcrText, ReadBackOcr};
pub use page::{PageAction, PageActor, PageTarget};
pub use perception::{PerceptionConfig, PerceptionHub};
pub use platform_common::{has_display_server, has_wayland, has_x11};
pub use platform_linux::preflight::{ObservationTracker, PreflightFacts, TrackerSnapshot};
pub use platform_linux::x11_input::CleanupReport;
pub use remote_control::{RemoteControlAdapter, RemoteControlConfig, RemoteProtocol};
pub use rollback::{RollbackManager, Snapshot};
pub use screen_recorder::{
    resolve_or_download_ffmpeg, RecorderConfig, Rect as RecorderRect, ScreenRecorder, StreamSink,
    StreamingEncoder, VideoFrame,
};
pub use system::SystemMonitor;
pub use types::*;
pub use use_loop::{
    ComputerUseLoop, LoopConfig, LoopDecision, LoopResult, LoopState, ResumePosture, StepRecord,
};
pub use verification::{VerificationConfig, VerificationCriteria, VerificationEngine};

pub mod app_scope;
pub mod approval;
pub mod assessor;
pub mod atspi;
pub mod authority;
pub mod backend;
pub mod budget;
pub mod control;
pub mod describe;
pub mod device;
pub mod display;
pub mod effectiveness;
pub mod element_index;
pub mod failure;
pub mod handoff;
pub mod headless;
pub mod image_budget;
pub mod isolation;
pub mod keys;
pub mod navigation_guard;
pub mod ocr;
pub mod page;
pub mod paths;
pub mod perception;
pub mod platform_common;
pub mod platform_linux;
#[cfg(target_os = "macos")]
pub mod platform_macos;
pub mod platform_screen;
pub mod platform_sets;
pub mod platform_tools;
pub mod platform_windows;
pub mod recording;
pub mod reflection;
pub mod remote;
pub mod remote_control;
pub mod replay_preflight;
pub mod rollback;
pub mod run_budget;
pub mod run_registry;
pub mod run_store;
pub mod screen_recorder;
pub mod screen_state;
pub mod screenshot_encoder;
pub mod sensitive_ui;
pub mod session;
pub mod sidecar;
pub mod system;
pub mod tree_budget;
pub mod tree_render;
pub mod types;
pub mod use_loop;
pub mod verification;
pub mod vision;
pub mod wait;
pub mod watch;
pub mod watch_registry;

/// Unified error type for computer operations.
#[derive(Debug, thiserror::Error)]
pub enum ComputerError {
    #[error("Platform not supported: {0}")]
    UnsupportedPlatform(String),
    #[error("No GUI/display server available")]
    NoDisplay,
    /// The capture worked and the screen holds nothing.
    ///
    /// Distinct from [`ComputerError::ScreenshotFailed`] — the tool ran — and
    /// from [`ComputerError::NoDisplay`] — a display answered. What it said was
    /// one flat colour, which on a remote host is what a machine that is up but
    /// has nobody logged in looks like: the X server is running, the framebuffer
    /// is black, and every action aimed at it lands on nothing. Returning that
    /// frame as a success is how a run confidently clicks an empty screen.
    #[error("The screen is blank: {0}")]
    BlankScreen(String),
    #[error("Accessibility permission not granted")]
    AccessibilityDenied,
    /// A macOS privacy permission was not granted, with the pane named.
    #[error("macOS {} permission is not granted", kind.display_name())]
    PermissionMissing { kind: crate::MacosPermissionKind },
    /// Screen Recording is not granted, so no pixels can be captured.
    #[error("Screen Recording permission is not granted")]
    ScreenRecordingDenied,
    #[error("Background input is not available: {0}")]
    BackgroundInputUnavailable(String),
    #[error("Tool execution failed: {0}")]
    ToolFailed(String),
    #[error("Element not found: {0}")]
    ElementNotFound(String),
    /// More than one element matched, and picking one would be a guess.
    #[error("Ambiguous target: {0}")]
    AmbiguousTarget(String),
    /// The step ran out of its time budget.
    ///
    /// Distinct from [`ComputerError::Timeout`], which is a wait that ended
    /// the way waits do: this is the *caller's* ceiling being reached in the
    /// middle of a step, so the answer is a larger budget rather than a
    /// longer wait.
    #[error("Step budget exhausted: {0}")]
    BudgetExhausted(String),
    /// Nothing matched, and the tree was not read in full.
    ///
    /// Separate from [`ComputerError::ElementNotFound`] on purpose: one says
    /// the element is not there, the other says this read did not see all of
    /// it. Only the second is worth a deeper retry, and telling a caller
    /// "re-aim" when it should "re-read" wastes the turn.
    #[error("{0}")]
    TreeIncomplete(String),
    #[error("{0}")]
    StaleElement(String),
    #[error("Timeout waiting for condition")]
    Timeout,
    #[error("Screenshot failed: {0}")]
    ScreenshotFailed(String),
    #[error("Adapter not initialized")]
    NotInitialized,
    #[error("Process not found: {0}")]
    ProcessNotFound(String),
    #[error("Failed to kill process: {0}")]
    KillFailed(String),
    /// No rung could run, and the rungs that tried left evidence behind.
    ///
    /// The ladder's failure is not one error, it is "these rungs could not do
    /// this, and here is what each of them learned". Flattening it to a string
    /// loses the very facts a caller would retry or re-aim on.
    #[error("{error}")]
    NoRung {
        /// The last error, or a generic explanation when a rung reported none.
        error: String,
        /// What the rungs established before giving up.
        evidence: Box<crate::ActionEvidence>,
    },
    #[error("Other: {0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, ComputerError>;

/// Cross-platform adapter for desktop perception and action.
///
/// Implementors wrap platform-specific `CapabilitySet` tools (xdotool,
/// SendKeys, AXUIElement, UIAutomation, etc.) and expose a uniform
/// interface to the Agent layer.
#[async_trait::async_trait]
pub trait ComputerAdapter: Send + Sync {
    /// Capture a screenshot of the full screen or a sub-region.
    async fn screenshot(&self, region: Option<Rect>) -> Result<Screenshot>;

    /// Capture the screen, bypassing any reuse window the adapter keeps.
    ///
    /// The default is [`screenshot`](Self::screenshot): an adapter that
    /// captures on every call needs nothing more. An adapter that serves a
    /// recent capture from a cache must override this, because the settle loop
    /// compares frames taken tens of milliseconds apart around an action, and
    /// a cache that answers both from one stored frame makes "the screen has
    /// not changed yet" and "the screen has not started changing" look the
    /// same — the second being read as the first is how a click that worked
    /// gets reported as a no-op.
    async fn screenshot_fresh(&self, region: Option<Rect>) -> Result<Screenshot> {
        self.screenshot(region).await
    }

    /// Optional native continuous frame stream for perception.
    ///
    /// Adapters that can push frames (for example Windows DXGI Desktop
    /// Duplication) return a receiver; the perception capture loop uses it
    /// instead of polling `screenshot_fresh`. `None` keeps the polling path.
    fn native_frame_stream(&self) -> Option<tokio::sync::mpsc::Receiver<Screenshot>> {
        None
    }

    /// Read the accessibility UI tree of the active application.
    async fn read_ui_tree(&self, app: Option<&str>) -> Result<Vec<UiElement>>;

    /// Execute a desktop action.
    async fn execute(&self, action: DesktopAction) -> Result<ActionResult>;

    /// The observation binding for the most recent state this adapter saw.
    ///
    /// Defaults to `None`: legacy adapters keep their old behavior and are
    /// treated as not publishing observation metadata rather than as having
    /// proven the observed screen is still current.
    fn observation_binding(&self) -> Option<ObservationBinding> {
        None
    }

    /// Which target this adapter drives.
    ///
    /// Defaults to [`IsolationTarget::Local`]. Remote SSH, OSWorld VM and
    /// Xvfb headless adapters report their isolated target so the session
    /// enforces approval provenance, `allow_apps`, preflight, mutation epoch
    /// and held-input tracking on every effectful action. This is an
    /// opt-in placement boundary, not a sandbox.
    fn isolation_target(&self) -> IsolationTarget {
        IsolationTarget::Local
    }

    /// Validate, without side effects, that an action may be dispatched.
    ///
    /// Runs immediately before native dispatch. A refusal must happen without
    /// delivering any input. Defaults to `Proceed` so existing adapters stay
    /// compatible; platform adapters override this to check window identity,
    /// focus, geometry, display changes and occlusion against the binding.
    async fn preflight(&self, _request: &PreflightRequest) -> Result<PreflightVerdict> {
        Ok(PreflightVerdict::Proceed)
    }

    /// Whether this adapter currently permits input delivery.
    ///
    /// False while held keys/buttons may still be pressed from an earlier
    /// interrupted gesture. Defaults to true for legacy adapters.
    fn input_ready(&self) -> bool {
        true
    }

    /// Release held input left behind by a cancelled or failed action.
    ///
    /// The default reports `NotNeeded`. An adapter that overrides it must
    /// release only input its originating owner/backend pressed, and report
    /// `Failed`/`Unknown` (never fake `Completed`) when it cannot confirm.
    async fn cleanup_input(&self, _binding: Option<&ObservationBinding>) -> Result<CleanupState> {
        Ok(CleanupState::NotNeeded)
    }

    /// Current mutation epoch of the adapter's observation tracker.
    ///
    /// Preflight requests carry this as `expected_epoch`: a dispatch that may
    /// have changed the desktop increments the epoch, so an action planned
    /// before it is refused as stale. Adapters without a tracker return 0.
    fn mutation_epoch(&self) -> u64 {
        0
    }

    /// Whether the session should consult [`preflight`](Self::preflight)
    /// before dispatching input.
    ///
    /// True by default so native desktop adapters gate input. Remote adapters
    /// that drive another machine have no native observation model unless a
    /// remote helper supplies [`ObservationBinding`]s; they override this to
    /// false and report `provider_unavailable` from `preflight`, keeping the
    /// remote command path rather than consulting a local desktop's geometry.
    fn native_preflight_supported(&self) -> bool {
        true
    }

    /// Wait until a condition becomes true or timeout expires.
    async fn wait_for(&self, condition: WaitCondition, timeout: Duration) -> Result<bool>;

    /// Resolve a click target to concrete coordinates and, when the target
    /// names an element, to the element itself.
    ///
    /// This is what makes an element id usable: the adapter that handed out
    /// the id is the one that can resolve it back. The default implementation
    /// handles bare coordinates and refuses everything else, so an adapter
    /// opts into semantic addressing by overriding it.
    async fn resolve_target(&self, target: &ClickTarget) -> Result<ActionTarget> {
        match target {
            ClickTarget::Coordinate(p) => Ok(ActionTarget::point(p.x, p.y)),
            other => Err(ComputerError::UnsupportedPlatform(format!(
                "element targeting is not supported by this adapter ({other:?})"
            ))),
        }
    }

    /// Perform a native accessibility action on an already-resolved element.
    ///
    /// Returning an error is the contract for "this platform cannot do it":
    /// the action ladder treats that as "the rung was unavailable" and drops
    /// to the next one, rather than as a failed action.
    async fn perform_ax_action(
        &self,
        _target: &ActionTarget,
        _action: AxAction,
    ) -> Result<ActionResult> {
        Err(ComputerError::UnsupportedPlatform(
            "accessibility actions are not supported by this adapter".to_string(),
        ))
    }

    /// Which element would receive an event at a screen point.
    ///
    /// The pixel rung aims at a point, and a point is not an element: a
    /// dialog, a notification, or another window can be drawn over it. The
    /// platform's own hit test answers "what is at this point", so a click
    /// that would land somewhere else can be refused with the occluder named
    /// instead of dispatched and reported as a success the wrong window got.
    ///
    /// `target` is what the caller meant to click, when it knows; a platform
    /// that can only report the element under the point uses it to decide
    /// whether the two are the same. The default reports `Unknown`: an
    /// adapter that has no hit test must not pretend the point is clear.
    async fn hit_test(&self, _point: Point, _target: Option<&ActionTarget>) -> HitTestResult {
        HitTestResult::Unknown
    }

    /// The application that currently receives input — the one an action
    /// naming no app would land in.
    ///
    /// This is the receiving half of [`hit_test`](Self::hit_test), and it is
    /// what lets a coordinate click or a bare key press be placed inside an
    /// allow-list instead of being refused for naming nothing. The answer must
    /// be the platform's own notion of "in front" (the frontmost application,
    /// the focused window's owning process), not an inference from window
    /// order: a window can be on top without holding focus.
    ///
    /// `None` is "could not say" — no permission, no window server, a platform
    /// without the query. A caller that needs the answer to decide an
    /// allow-list must treat it as "not established", never as "nothing is
    /// in front".
    async fn active_app(&self) -> Option<String> {
        None
    }

    /// The application that would receive an event at `point`.
    ///
    /// The positional counterpart of [`active_app`](Self::active_app): a click
    /// is not delivered to "the frontmost app", it is delivered to whatever is
    /// drawn at that point. The difference matters for a background window and
    /// for a window of an allowed app that has another app's window on top of
    /// the point the action would land on.
    ///
    /// The default is `None` — "cannot say", which a caller deciding an
    /// allow-list must not read as clearance.
    async fn application_at(&self, _point: Point) -> Option<String> {
        None
    }

    /// The application that owns the top-level window matching `title_pattern`.
    ///
    /// Used by the per-app allowlist so a window action's title is checked
    /// against the window's actual owning app from native observation rather
    /// than being treated as an unresolved claim. `None` means the platform
    /// could not establish an owning app and the boundary must fail closed.
    async fn window_app(&self, _title_pattern: &str) -> Option<String> {
        None
    }

    /// Whether this adapter supplies process/executable/window identity for
    /// allowlist checks. When true, missing identity is refused rather than
    /// silently falling back to a caller-supplied app name.
    fn supports_app_identity(&self) -> bool {
        false
    }

    /// Process/executable/window identity of the foreground app, when the
    /// platform can establish it. Used by allowlist checks so a claimed app
    /// name cannot stand in for an unlisted executable or foreign PID.
    fn active_app_identity(&self) -> Option<crate::app_scope::AppTargetIdentity> {
        None
    }

    /// Process/executable/window identity of the receiver at `point`.
    fn application_identity_at(
        &self,
        _point: Point,
    ) -> Option<crate::app_scope::AppTargetIdentity> {
        None
    }

    /// Process/executable/window identity of an element target, when known.
    fn target_identity(
        &self,
        _target: Option<&ActionTarget>,
    ) -> Option<crate::app_scope::AppTargetIdentity> {
        None
    }

    /// Whether the adapter's own accessibility layer marks the target
    /// password/protected. This is the second, provider-side refusal that
    /// must hold even when tree heuristics miss the control.
    fn target_protected(&self, _target: Option<&ActionTarget>) -> bool {
        false
    }

    /// Whether this adapter can deliver input without taking the foreground.
    ///
    /// Accessibility actions and page actions are not input-layer delivery:
    /// they act on an element and are background by nature on every platform.
    /// This answers the narrower question — can a *click or keystroke* reach
    /// the app while another window holds the focus?
    fn supports_background_input(&self) -> bool {
        false
    }

    /// Perform the action without taking the foreground or moving the
    /// pointer.
    ///
    /// `target` is the element the session resolved for the action, when it
    /// has one; an action that names no element cannot usually be delivered in
    /// the background, because there is nothing to aim at but a screen point.
    ///
    /// The default refuses. An adapter that cannot do this must say so: the
    /// alternative is silently doing it in the foreground, which is exactly
    /// what a background-delivery session asked it not to do.
    async fn perform_background(
        &self,
        _action: &DesktopAction,
        _target: Option<&ActionTarget>,
    ) -> Result<ActionResult> {
        Err(ComputerError::BackgroundInputUnavailable(format!(
            "{} has no way to deliver input to an app that is not in front",
            std::env::consts::OS
        )))
    }

    /// Whether [`preflight`](Self::preflight) already performs the point
    /// hit-test for a pixel rung, so the session need not query it twice.
    fn preflight_handles_occlusion(&self) -> bool {
        false
    }

    /// Geometry of the displays this adapter drives, in screen points.
    ///
    /// Screenshot pixels and click coordinates are not the same space — a
    /// Retina capture is twice the point size — so a caller that wants to act
    /// on a pixel it saw must know the conversion. The default probes the
    /// local machine; adapters that drive a *different* machine (remote
    /// control) must override this to report unknown rather than convert with
    /// the wrong geometry.
    async fn display_geometry(&self) -> Result<crate::display::DisplayGeometry> {
        Ok(crate::display::detect().await)
    }

    /// Convenience: click at a logical coordinate.
    async fn click_at(&self, point: Point, button: MouseButton) -> Result<ActionResult> {
        self.execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(point),
            button,
        })
        .await
    }

    /// Convenience: type text.
    async fn type_text(&self, text: &str) -> Result<ActionResult> {
        self.execute(DesktopAction::Type {
            text: text.to_string(),
            target: None,
            replace: false,
            interval_ms: None,
        })
        .await
    }

    /// Convenience: press a key combination.
    async fn key_press(&self, keys: Vec<String>) -> Result<ActionResult> {
        self.execute(DesktopAction::KeyPress { keys }).await
    }

    /// Convenience: get clipboard content.
    async fn clipboard_get(&self) -> Result<String> {
        let result = self.execute(DesktopAction::ClipboardGet).await?;
        if result.success {
            Ok(result.message)
        } else {
            Err(ComputerError::ToolFailed(result.message))
        }
    }

    /// Convenience: set clipboard content.
    async fn clipboard_set(&self, text: &str) -> Result<ActionResult> {
        self.execute(DesktopAction::ClipboardSet { text: text.to_string() })
            .await
    }

    /// Convenience: restart a process by PID or name.
    async fn restart_process(
        &self,
        pid: Option<u32>,
        name: Option<&str>,
        force: bool,
    ) -> Result<ActionResult> {
        self.execute(DesktopAction::RestartProcess {
            pid,
            name: name.map(String::from),
            force,
        })
        .await
    }

    /// Convenience: set process priority.
    async fn set_process_priority(
        &self,
        pid: Option<u32>,
        name: Option<&str>,
        priority: i32,
    ) -> Result<ActionResult> {
        self.execute(DesktopAction::SetProcessPriority {
            pid,
            name: name.map(String::from),
            priority,
        })
        .await
    }

    /// The operating system this adapter acts on, in the words the system
    /// prompt uses for a host (`linux`, `macos`, `windows`).
    ///
    /// It is not always the same as the machine the gateway runs on: a remote
    /// adapter drives a different computer, and a model told it is on macOS
    /// while the desktop is Linux names macOS applications — it asks for
    /// `Terminal` and the Linux box has no such program. Returning `None`
    /// means "this adapter does not know", and callers then say nothing rather
    /// than guessing wrong.
    fn target_os(&self) -> Option<&'static str> {
        None
    }

    /// Active IME composition state for the focused window.
    ///
    /// `None` means the platform has no IME readback (or the native path is
    /// disabled); an adapter that returns `Some` reports the composition
    /// string even when empty so callers can distinguish "no composition"
    /// from "cannot read".
    fn ime_composition(&self) -> Option<crate::types::ImeComposition> {
        None
    }

    /// Held-input cleanup state, for checkpointing and recovery.
    ///
    /// Platforms that track held input override this; the default follows
    /// the readiness flag so a checkpoint never claims input is clean while
    /// the adapter says it cannot accept more.
    fn cleanup_state(&self) -> CleanupState {
        if self.input_ready() {
            CleanupState::NotNeeded
        } else {
            CleanupState::Unknown
        }
    }
}

impl From<serde_json::Error> for ComputerError {
    fn from(error: serde_json::Error) -> Self {
        ComputerError::Other(error.to_string())
    }
}
