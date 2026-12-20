//! The optional-isolated-target boundary.
//!
//! Syscity has three opt-in targets that are not the local desktop: an SSH
//! remote host, an OSWorld VM reached over HTTP, and an Xvfb headless
//! display. They are **isolation mechanisms an operator chooses**, not a
//! sandbox: they put the screen and input somewhere other than this desktop,
//! but they do not make the applications inside them untrusted-safe.
//!
//! What the boundary does guarantee is that an isolated target cannot skip
//! the same governance a local adapter has:
//!
//! * effectful actions (anything [`DesktopAction::needs_input_lock`]) require
//!   approval provenance in the session (`approved_by`), in addition to the
//!   shared `[computer] allow_apps` boundary;
//! * every effectful dispatch runs through admission and `preflight`, and
//!   advances the mutation epoch and records held input;
//! * the adapter must publish a complete observation (display bounds and a
//!   known coordinate space) and confirm the target's live display geometry
//!   has not changed before dispatch;
//! * cleanup of possibly-held input is reported `Unknown` unless the backend
//!   can prove release, so interrupted gestures fail closed.
//!
//! [`ObservationBinding`] is deliberately the carrier: the tracker only
//! publishes bindings that name this adapter's backend and display identity,
//! and refuses a request that does not match the observation it currently
//! holds.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::display::DisplayGeometry;
use crate::types::{
    ObservationBinding, PreflightRefusal, PreflightRequest, PreflightVerdict, Rect,
};

/// Which target an adapter drives.
///
/// `Local` is the ordinary desktop this process runs on. The other variants
/// are the optional isolation mechanisms already implemented in this crate;
/// there is no generic remote-shell or VM platform behind this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationTarget {
    /// The desktop this process runs on.
    #[default]
    Local,
    /// Another machine reached over SSH (`RemoteControlAdapter`).
    SshRemote,
    /// An OSWorld task VM reached over its HTTP desktop protocol.
    OsworldVm,
    /// A private Xvfb framebuffer (`HeadlessComputerAdapter::with_xvfb`).
    HeadlessXvfb,
}

impl IsolationTarget {
    /// Whether this target is separate from the local desktop.
    pub fn is_isolated(self) -> bool {
        !matches!(self, Self::Local)
    }

    /// Human-readable name for logs and refusals.
    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "local desktop",
            Self::SshRemote => "SSH remote host",
            Self::OsworldVm => "OSWorld VM",
            Self::HeadlessXvfb => "headless Xvfb display",
        }
    }

    /// Stable backend token recorded in [`ObservationBinding::backend`].
    pub fn backend_name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::SshRemote => "ssh_remote",
            Self::OsworldVm => "osworld_vm",
            Self::HeadlessXvfb => "headless_xvfb",
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The observation state one isolated adapter publishes to its session.
///
/// Locking is confined to short synchronous reads and writes on a
/// `std::sync::Mutex`; it is never held across an `.await`.
pub struct IsolationObservation {
    target: IsolationTarget,
    display_id: String,
    next_seq: AtomicU64,
    binding: Mutex<Option<ObservationBinding>>,
}

impl IsolationObservation {
    /// Construct an empty tracker. No binding is published until an
    /// observation is recorded.
    pub fn new(target: IsolationTarget, display_id: impl Into<String>) -> Self {
        Self {
            target,
            display_id: display_id.into(),
            next_seq: AtomicU64::new(1),
            binding: Mutex::new(None),
        }
    }

    /// A tracker for the local desktop: records nothing and refuses every
    /// isolated preflight if one is ever asked of it.
    pub fn local() -> Self {
        Self::new(IsolationTarget::Local, "local")
    }

    /// The target this tracker guards.
    pub fn target(&self) -> IsolationTarget {
        self.target
    }

    /// The stable identifier of the screen this tracker observes.
    pub fn display_id(&self) -> &str {
        &self.display_id
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<ObservationBinding>> {
        self.binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The observation currently published, if any.
    pub fn binding(&self) -> Option<ObservationBinding> {
        self.lock().clone()
    }

    /// Record a full-screen capture as the current observation.
    ///
    /// `bounds` is the captured screen region in the same point space the
    /// session coordinates use; `scale` is pixels per point (1.0 for remote
    /// and virtual desktops that capture and act in one pixel space).
    /// `coordinate_space_known` must be true only when the adapter knows that
    /// mapping. A sub-region capture must not be recorded as a full-display
    /// observation — clear the tracker instead.
    pub fn record_capture(
        &self,
        bounds: Rect,
        scale: f64,
        coordinate_space_known: bool,
        snapshot_id: Option<u64>,
    ) {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        let binding = ObservationBinding {
            snapshot_id,
            observation_seq: seq,
            backend: Some(self.target.backend_name().to_string()),
            display_id: Some(self.display_id.clone()),
            display_bounds: Some(bounds),
            display_scale: scale,
            coordinate_space_known,
            captured_at_ms: now_ms(),
            ..ObservationBinding::default()
        };
        *self.lock() = Some(binding);
    }

    /// Record an accessibility-tree read by its snapshot id.
    ///
    /// A tree read refreshes the observation sequence and attaches the
    /// snapshot id, while preserving any display bounds and coordinate-space
    /// knowledge already established by a capture. A tree alone does not
    /// establish display geometry, so an observation with only a tree stays
    /// incomplete for preflight.
    pub fn record_tree(&self, snapshot_id: Option<u64>) {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.lock();
        let binding = guard.get_or_insert_with(ObservationBinding::default);
        binding.snapshot_id = snapshot_id;
        binding.observation_seq = seq;
        binding.backend = Some(self.target.backend_name().to_string());
        binding.display_id = Some(self.display_id.clone());
        binding.captured_at_ms = now_ms();
    }

    /// Invalidate the current observation. Called when a capture becomes
    /// stale (a sub-region capture) or an effectful action is about to change
    /// the screen.
    pub fn clear(&self) {
        *self.lock() = None;
    }

    /// Decide whether an effectful dispatch may proceed.
    ///
    /// The request's binding must name this target's backend and display, be
    /// the observation currently held (not a cleared or replaced one), carry
    /// display bounds and a known coordinate space, and match the live
    /// display geometry. Any missing or unverifiable step is a refusal — the
    /// check never falls back to "probably fine".
    pub fn evaluate_preflight(
        &self,
        request: &PreflightRequest,
        live_geometry: crate::Result<DisplayGeometry>,
    ) -> PreflightVerdict {
        let refused = |code: &str, recovery: String| {
            PreflightVerdict::Refused(PreflightRefusal::new(code, recovery))
        };
        if !self.target.is_isolated() {
            return refused(
                "isolation_boundary_missing",
                "this adapter is not an isolated target; no isolated preflight applies".to_string(),
            );
        }
        let Some(binding) = request.binding.as_ref() else {
            return refused(
                "isolated_observation_required",
                format!(
                    "{} has no observed screen; capture a full screenshot before acting",
                    self.target.label()
                ),
            );
        };
        if !binding.is_known() || binding.observation_seq == 0 {
            return refused(
                "isolated_observation_required",
                format!(
                    "{} returned an incomplete observation; re-observe before acting",
                    self.target.label()
                ),
            );
        }
        if binding.backend.as_deref() != Some(self.target.backend_name()) {
            return refused(
                "isolated_backend_mismatch",
                format!(
                    "{}: the observation came from a different backend; re-observe through \
                     this target",
                    self.target.label()
                ),
            );
        }
        if binding.display_id.as_deref() != Some(self.display_id.as_str()) {
            return refused(
                "isolated_display_mismatch",
                format!(
                    "{}: the observation names a different display; re-observe through this \
                     target",
                    self.target.label()
                ),
            );
        }
        let Some(bounds) = binding.display_bounds else {
            return refused(
                "isolated_observation_incomplete",
                format!(
                    "{}: the observation has no display bounds; capture a full screenshot \
                     before acting",
                    self.target.label()
                ),
            );
        };
        if !binding.coordinate_space_known
            || !binding.display_scale.is_finite()
            || binding.display_scale <= 0.0
        {
            return refused(
                "isolated_coordinate_space_unknown",
                format!(
                    "{}: the pixel-to-point mapping for this observation is unknown; capture \
                     a full screenshot before acting",
                    self.target.label()
                ),
            );
        }
        match self.binding() {
            None => {
                return refused(
                    "isolated_observation_required",
                    format!(
                        "{} has no current observation; re-observe before acting",
                        self.target.label()
                    ),
                )
            }
            Some(current)
                if current.observation_seq != binding.observation_seq
                    || current.snapshot_id != binding.snapshot_id
                    || current.display_bounds != binding.display_bounds =>
            {
                return refused(
                    "isolated_observation_stale",
                    format!(
                        "{}: the observation is stale or was replaced; re-observe before \
                         acting",
                        self.target.label()
                    ),
                )
            }
            Some(_) => {}
        }
        let geometry = match live_geometry {
            Ok(geometry) => geometry,
            Err(e) => {
                return refused(
                    "isolated_display_unavailable",
                    format!(
                        "{} could not confirm its display geometry before dispatch: {e}",
                        self.target.label()
                    ),
                )
            }
        };
        match geometry_matches_bounds(&geometry, bounds) {
            Some(true) => PreflightVerdict::Proceed,
            Some(false) => refused(
                "isolated_display_changed",
                format!(
                    "{}: the display geometry changed since the observation; capture a fresh \
                     screenshot before acting",
                    self.target.label()
                ),
            ),
            None => refused(
                "isolated_display_unknown",
                format!(
                    "{}: the display geometry is unavailable; capture a fresh screenshot \
                     before acting",
                    self.target.label()
                ),
            ),
        }
    }
}

/// Whether a live geometry still contains the observed display bounds.
///
/// `None` means the geometry is empty ("unknown"), which must not be read as
/// a match. `Some(true)` when the bounds equal the union of all displays or
/// any single reported display (a full capture of one monitor on a
/// multi-monitor host).
fn geometry_matches_bounds(geometry: &DisplayGeometry, bounds: Rect) -> Option<bool> {
    if geometry.is_empty() {
        return None;
    }
    let union_matches = geometry.union() == Some(bounds);
    let display_matches = geometry.displays.iter().any(|d| d.rect() == bounds);
    Some(union_matches || display_matches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::{DisplayGeometry, DisplayInfo};
    use crate::types::{DesktopAction, PreflightRequest, Rect};

    fn geometry(width: u32, height: u32) -> DisplayGeometry {
        DisplayGeometry::new(vec![DisplayInfo::new(0, 0, width, height).primary()])
    }

    fn request(binding: Option<ObservationBinding>) -> PreflightRequest {
        PreflightRequest {
            action: DesktopAction::ListWindows,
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

    fn code(verdict: PreflightVerdict) -> String {
        verdict
            .refusal()
            .map(|r| r.code.clone())
            .unwrap_or_else(|| "proceed".to_string())
    }

    #[test]
    fn local_target_is_not_isolated() {
        assert!(!IsolationTarget::Local.is_isolated());
        assert!(IsolationTarget::SshRemote.is_isolated());
        assert!(IsolationTarget::OsworldVm.is_isolated());
        assert!(IsolationTarget::HeadlessXvfb.is_isolated());
    }

    #[test]
    fn a_capture_establishes_a_matching_binding() {
        let tracker = IsolationObservation::new(IsolationTarget::OsworldVm, "http://vm:5000");
        assert!(tracker.binding().is_none());
        tracker.record_capture(Rect::new(0, 0, 1280, 800), 1.0, true, None);
        let binding = tracker.binding().expect("binding");
        assert_eq!(binding.backend.as_deref(), Some("osworld_vm"));
        assert_eq!(binding.display_id.as_deref(), Some("http://vm:5000"));
        assert_eq!(binding.display_bounds, Some(Rect::new(0, 0, 1280, 800)));
        assert_eq!(
            tracker.evaluate_preflight(&request(Some(binding)), Ok(geometry(1280, 800))),
            PreflightVerdict::Proceed
        );
    }

    #[test]
    fn missing_or_incomplete_observations_are_refused() {
        let tracker = IsolationObservation::new(IsolationTarget::SshRemote, "ssh://u@h:22");
        assert_eq!(
            code(tracker.evaluate_preflight(&request(None), Ok(geometry(100, 100)))),
            "isolated_observation_required"
        );
        tracker.record_tree(Some(4));
        let tree_only = tracker.binding().expect("tree binding");
        assert_eq!(
            code(tracker.evaluate_preflight(&request(Some(tree_only)), Ok(geometry(100, 100)))),
            "isolated_observation_incomplete"
        );
    }

    #[test]
    fn a_mismatched_backend_or_display_is_refused() {
        let tracker = IsolationObservation::new(IsolationTarget::SshRemote, "ssh://u@h:22");
        tracker.record_capture(Rect::new(0, 0, 100, 100), 1.0, true, None);
        let mut binding = tracker.binding().expect("binding");
        binding.backend = Some("osworld_vm".to_string());
        assert_eq!(
            code(tracker.evaluate_preflight(&request(Some(binding)), Ok(geometry(100, 100)))),
            "isolated_backend_mismatch"
        );
        let mut binding = tracker.binding().expect("binding");
        binding.display_id = Some("ssh://other:22".to_string());
        assert_eq!(
            code(tracker.evaluate_preflight(&request(Some(binding)), Ok(geometry(100, 100)))),
            "isolated_display_mismatch"
        );
    }

    #[test]
    fn cleared_or_stale_observations_are_refused() {
        let tracker = IsolationObservation::new(IsolationTarget::HeadlessXvfb, ":99");
        tracker.record_capture(Rect::new(0, 0, 100, 100), 1.0, true, None);
        let old = tracker.binding().expect("binding");
        tracker.record_capture(Rect::new(0, 0, 100, 100), 1.0, true, None);
        assert_eq!(
            code(tracker.evaluate_preflight(&request(Some(old)), Ok(geometry(100, 100)))),
            "isolated_observation_stale"
        );
        let current = tracker.binding().expect("binding");
        tracker.clear();
        assert_eq!(
            code(tracker.evaluate_preflight(&request(Some(current)), Ok(geometry(100, 100)))),
            "isolated_observation_required"
        );
    }

    #[test]
    fn a_changed_or_unknown_geometry_is_refused() {
        let tracker = IsolationObservation::new(IsolationTarget::OsworldVm, "http://vm:5000");
        tracker.record_capture(Rect::new(0, 0, 1280, 800), 1.0, true, None);
        let binding = tracker.binding().expect("binding");
        assert_eq!(
            code(
                tracker
                    .evaluate_preflight(&request(Some(binding.clone())), Ok(geometry(1024, 768)))
            ),
            "isolated_display_changed"
        );
        assert_eq!(
            code(tracker.evaluate_preflight(
                &request(Some(binding.clone())),
                Ok(DisplayGeometry::default())
            )),
            "isolated_display_unknown"
        );
        assert_eq!(
            code(tracker.evaluate_preflight(
                &request(Some(binding)),
                Err(crate::ComputerError::Other("offline".to_string()))
            )),
            "isolated_display_unavailable"
        );
    }

    #[test]
    fn a_multi_monitor_geometry_matches_one_monitor_capture() {
        let geometry = DisplayGeometry::new(vec![
            DisplayInfo::new(0, 0, 1280, 800).primary(),
            DisplayInfo::new(1280, 0, 1280, 800),
        ]);
        assert_eq!(geometry_matches_bounds(&geometry, Rect::new(0, 0, 1280, 800)), Some(true));
        assert_eq!(geometry_matches_bounds(&geometry, Rect::new(0, 0, 2560, 800)), Some(true));
        assert_eq!(geometry_matches_bounds(&geometry, Rect::new(0, 0, 1024, 768)), Some(false));
        assert_eq!(
            geometry_matches_bounds(&DisplayGeometry::default(), Rect::new(0, 0, 1, 1)),
            None
        );
    }
}
