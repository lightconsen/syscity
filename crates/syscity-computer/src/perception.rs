//! Perception hub — the push side of the computer-use loop.
//!
//! The session's historical settle path is a poll: sleep, capture a fresh
//! screenshot, compare with the previous one, repeat until the screen stops
//! changing. Every step pays that cadence even when the screen went quiet
//! immediately. This module turns the same comparison into an event: a capture
//! task publishes [`FrameEvent`]s, and a waiter blocks on the hub until the
//! stream reports a settled screen.
//!
//! The semantics are the polling loop's, preserved deliberately:
//!
//! - a frame "settled" when its change from the reference is below the stable
//!   threshold;
//! - until the action has shown *some* effect (a change at or above the
//!   threshold against the baseline), "settled" is not trusted before the
//!   minimum window — two identical pre-paint frames look exactly like two
//!   identical post-paint frames, and reporting the former as success made a
//!   click whose repaint landed one poll late look dead;
//! - the hub only keeps the latest frame (`watch`, not a queue), so a slow
//!   consumer can never grow memory.
//!
//! `PerceptionHub` is optional: with no hub attached (no capture task, a
//! remote adapter) the session runs the original polling path unchanged.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::screen_state::pixel_diff;
use crate::types::{Rect, Screenshot, UiElement};

/// Default interval between fresh captures when a loop starts a perception hub.
const DEFAULT_CAPTURE_INTERVAL_MS: u64 = 120;
/// Default settle threshold, matching `SettleConfig::stable_threshold`.
const DEFAULT_STABLE_THRESHOLD: f32 = 0.5;
/// Default minimum window, matching `SettleConfig::min_window_ms`.
const DEFAULT_MIN_WINDOW_MS: u64 = 1_200;

/// Configuration for a [`PerceptionHub`].
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PerceptionConfig {
    /// How often the background capture task asks the adapter for a fresh
    /// frame, in milliseconds.
    #[serde(default = "default_capture_interval_ms")]
    pub capture_interval_ms: u64,
    /// Pixel-change percentage below which two frames count as the same.
    #[serde(default = "default_stable_threshold")]
    pub stable_threshold: f32,
    /// The shortest time an action may take to show *any* effect before an
    /// unchanged screen is accepted as the answer. Mirrors `SettleConfig`'s
    /// floor; the session passes its own value to [`PerceptionHub::wait_quiet`].
    #[serde(default = "default_min_window_ms")]
    pub min_window_ms: u64,
}

fn default_capture_interval_ms() -> u64 {
    DEFAULT_CAPTURE_INTERVAL_MS
}

fn default_stable_threshold() -> f32 {
    DEFAULT_STABLE_THRESHOLD
}

fn default_min_window_ms() -> u64 {
    DEFAULT_MIN_WINDOW_MS
}

impl Default for PerceptionConfig {
    fn default() -> Self {
        Self {
            capture_interval_ms: DEFAULT_CAPTURE_INTERVAL_MS,
            stable_threshold: DEFAULT_STABLE_THRESHOLD,
            min_window_ms: DEFAULT_MIN_WINDOW_MS,
        }
    }
}

/// One published frame and what the hub knows about it.
#[derive(Debug, Clone)]
pub struct FrameEvent {
    /// Monotonic sequence number; every published frame gets the next value.
    pub seq: u64,
    /// When the frame was published.
    pub captured_at: Instant,
    /// The frame itself.
    pub screenshot: Screenshot,
    /// Pixel-change percentage from the previous frame, `None` for the first.
    pub diff_pct: Option<f32>,
    /// Whether the change from the previous frame is below the hub threshold.
    pub stable: bool,
    /// Bounding boxes of changed regions from the pixel diff, largest first.
    pub changed_regions: Vec<Rect>,
    /// Whether `changed_regions` was capped and may omit smaller changes.
    pub regions_truncated: bool,
}

/// A UI-tree read tagged with the frame sequence it was taken at.
#[derive(Debug, Clone)]
pub struct UiSnapshot {
    /// The hub sequence when the tree was read.
    pub seq: u64,
    /// When the read happened.
    pub captured_at: Instant,
    /// The accessibility tree.
    pub tree: Vec<UiElement>,
}

/// The hub a session reads frames and tree snapshots through.
///
/// Held behind an `Arc`; the background capture task is the only writer of
/// frames, and waiting code reads through a `watch` subscription so a slow
/// waiter always sees the latest value rather than a backlog.
pub struct PerceptionHub {
    config: PerceptionConfig,
    seq: AtomicU64,
    frame_tx: watch::Sender<Option<FrameEvent>>,
    /// The seq of the most recent frame that differed from its predecessor by
    /// at least `stable_threshold`. `changed_since(after)` compares against it.
    changed_seq: AtomicU64,
    changed_tx: watch::Sender<u64>,
    ui: Mutex<Option<UiSnapshot>>,
    /// The pre-action baseline, set by [`Self::begin_action`] for the next
    /// [`Self::wait_quiet`].
    baseline: Mutex<Option<Screenshot>>,
}

impl std::fmt::Debug for PerceptionHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PerceptionHub")
            .field("config", &self.config)
            .field("seq", &self.current_seq())
            .finish()
    }
}

impl PerceptionHub {
    /// Create a hub with its configuration.
    pub fn new(config: PerceptionConfig) -> Self {
        let (frame_tx, _frame_rx) = watch::channel(None);
        let (changed_tx, _changed_rx) = watch::channel(0);
        Self {
            config,
            seq: AtomicU64::new(0),
            frame_tx,
            changed_seq: AtomicU64::new(0),
            changed_tx,
            ui: Mutex::new(None),
            baseline: Mutex::new(None),
        }
    }

    /// The hub's configuration.
    pub fn config(&self) -> PerceptionConfig {
        self.config
    }

    /// The sequence number of the most recently published frame (0 before any).
    pub fn current_seq(&self) -> u64 {
        self.seq.load(Ordering::SeqCst)
    }

    /// The sequence number of the most recently *changed* frame.
    pub fn last_changed_seq(&self) -> u64 {
        self.changed_seq.load(Ordering::SeqCst)
    }

    /// Subscribe to published frames. The receiver always holds the latest
    /// event; a slow subscriber skips intermediate ones instead of queueing.
    pub fn subscribe_frames(&self) -> watch::Receiver<Option<FrameEvent>> {
        self.frame_tx.subscribe()
    }

    /// The latest published frame, if any.
    pub fn latest_frame(&self) -> Option<FrameEvent> {
        self.frame_tx.borrow().clone()
    }

    /// The latest UI-tree snapshot, if one was recorded.
    pub fn latest_snapshot(&self) -> Option<UiSnapshot> {
        self.ui.lock().ok().and_then(|guard| guard.clone())
    }

    /// Publish a fresh screenshot, computing its change against the previous
    /// one. Returns the event so the caller can see its seq without a second
    /// read.
    pub fn publish_screenshot(&self, screenshot: Screenshot) -> FrameEvent {
        let previous = self.frame_tx.borrow().clone();
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let diff = previous
            .as_ref()
            .map(|prev| pixel_diff(&prev.screenshot, &screenshot));
        let diff_pct = diff
            .as_ref()
            .filter(|diff| !diff.decode_failed)
            .map(|diff| diff.change_percentage);
        let changed_regions = diff
            .as_ref()
            .filter(|diff| !diff.decode_failed)
            .map(|diff| diff.changed_regions.clone())
            .unwrap_or_default();
        let regions_truncated = diff
            .as_ref()
            .filter(|diff| !diff.decode_failed)
            .is_some_and(|diff| diff.regions_truncated);
        let stable = diff_pct.is_none_or(|pct| pct < self.config.stable_threshold);
        let event = FrameEvent {
            seq,
            captured_at: Instant::now(),
            screenshot,
            diff_pct,
            stable,
            changed_regions,
            regions_truncated,
        };
        if diff_pct.is_some_and(|pct| pct >= self.config.stable_threshold) {
            self.changed_seq.store(seq, Ordering::SeqCst);
            // `send_replace` never fails for lack of receivers: subscribers may
            // come and go, and the event is still the hub's current value.
            self.changed_tx.send_replace(seq);
        }
        self.frame_tx.send_replace(Some(event.clone()));
        event
    }

    /// Record a UI-tree read at the hub's current sequence and return that seq.
    ///
    /// Callers that want the read stamped at a specific earlier frame can use
    /// [`Self::record_tree_at`]. Recording keeps only the latest snapshot.
    pub fn record_tree(&self, tree: Vec<UiElement>) -> u64 {
        let seq = self.current_seq();
        self.record_tree_at(seq, tree);
        seq
    }

    /// Record a UI-tree read taken at `seq`.
    pub fn record_tree_at(&self, seq: u64, tree: Vec<UiElement>) {
        if let Ok(mut guard) = self.ui.lock() {
            *guard = Some(UiSnapshot {
                seq,
                captured_at: Instant::now(),
                tree,
            });
        }
    }

    /// Start one action: remember `baseline` and return the sequence the next
    /// [`Self::wait_quiet`] should ignore frames up to.
    pub fn begin_action(&self, baseline: Option<&Screenshot>) -> u64 {
        if let Ok(mut guard) = self.baseline.lock() {
            *guard = baseline.cloned();
        }
        self.current_seq()
    }

    /// Whether a changed frame (a real change, not just a new capture) was
    /// published after `after_seq`.
    pub fn changed_after(&self, after_seq: u64) -> bool {
        self.last_changed_seq() > after_seq
    }

    /// Resolve when a frame that *changed* the screen (diff at or above the
    /// threshold) is published after `after_seq`. Returns the changed seq.
    ///
    /// A steady stream of identical frames resolves nothing — only a real
    /// visual change does, so a waiter is not woken by the capture cadence.
    pub async fn changed_since(&self, after_seq: u64) -> u64 {
        let mut rx = self.changed_tx.subscribe();
        loop {
            let current = *rx.borrow_and_update();
            if current > after_seq {
                return current;
            }
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Wait for the screen to stop changing after the action started at
    /// `after_seq`, returning the settled frame.
    ///
    /// Mirrors the polling `settle_and_capture` exactly:
    ///
    /// - a frame is compared with the baseline until some change at or above
    ///   `stable_threshold` has been seen, then with the previous frame;
    /// - an unchanged agreement is accepted only once the action has shown a
    ///   change or `min_window` has elapsed since this call started;
    /// - a deadline ends the wait, returning the last frame seen (the same
    ///   answer as the polling loop breaking out of its rounds).
    ///
    /// Returns `None` only when no frame arrived before the wait had to stop.
    pub async fn wait_quiet(
        &self,
        after_seq: u64,
        stable_threshold: f32,
        min_window: Duration,
        deadline: Option<Instant>,
    ) -> Option<Screenshot> {
        let baseline = self.baseline.lock().ok().and_then(|guard| guard.clone());
        let mut previous = baseline.clone();
        // With no baseline there is nothing to be "not changed from", so the
        // floor would only cost time without answering anything.
        let mut observed_change = baseline.is_none();
        let started = Instant::now();
        let floor = min_window;

        let mut rx = self.subscribe_frames();
        let mut last_processed = after_seq;
        let mut settled: Option<Screenshot> = None;

        loop {
            let next = {
                let current = rx.borrow_and_update().clone();
                match current {
                    Some(event) if event.seq > last_processed => Some(event),
                    _ => None,
                }
            };
            let Some(event) = next else {
                // Nothing new: wait for the next capture or the deadline.
                match deadline {
                    Some(dl) => {
                        let changed = rx.changed();
                        let sleep = tokio::time::sleep_until(dl);
                        tokio::pin!(changed);
                        tokio::pin!(sleep);
                        tokio::select! {
                            res = &mut changed => {
                                if res.is_err() {
                                    return settled;
                                }
                            }
                            _ = &mut sleep => return settled,
                        }
                    }
                    None => {
                        if rx.changed().await.is_err() {
                            return settled;
                        }
                    }
                }
                continue;
            };
            last_processed = event.seq;

            let reference = if observed_change {
                previous.as_ref()
            } else {
                baseline.as_ref().or(previous.as_ref())
            };
            let change = reference
                .filter(|r| !r.base64.is_empty() && !event.screenshot.base64.is_empty())
                .map(|r| pixel_diff(r, &event.screenshot).change_percentage);
            let stable = change.is_some_and(|pct| pct < stable_threshold);
            if change.is_some_and(|pct| pct >= stable_threshold) {
                observed_change = true;
            }

            settled = Some(event.screenshot.clone());
            previous = Some(event.screenshot);

            if stable && (observed_change || started.elapsed() >= floor) {
                return settled;
            }
            if deadline.is_some_and(|dl| Instant::now() >= dl) {
                return settled;
            }
        }
    }
}

/// Run the background capture task for a hub: ask the adapter for a fresh
/// frame on every tick until `stop` flips to `true`.
///
/// Returns a handle the caller should abort on exit; the loop wraps it in a
/// small guard. Capture errors are logged at debug and not fatal — a transient
/// failure leaves the hub at its previous frame for the next tick.
pub async fn capture_loop(
    adapter: Arc<dyn crate::ComputerAdapter>,
    hub: Arc<PerceptionHub>,
    mut stop: watch::Receiver<bool>,
) {
    if let Some(mut stream) = adapter.native_frame_stream() {
        let mut stopped = false;
        loop {
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        stopped = true;
                        break;
                    }
                }
                frame = stream.recv() => {
                    match frame {
                        Some(shot) => {
                            hub.publish_screenshot(shot);
                        }
                        None => break,
                    }
                }
            }
        }
        if stopped {
            return;
        }
        // The native stream ended (display lost/backend stopped): fall back
        // to polling instead of leaving perception with no frame source.
        tracing::debug!("native frame stream ended; falling back to screenshot polling");
    }
    let interval = Duration::from_millis(hub.config().capture_interval_ms.max(1));
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(interval) => {
                match adapter.screenshot_fresh(None).await {
                    Ok(shot) => {
                        hub.publish_screenshot(shot);
                    }
                    Err(e) => {
                        tracing::debug!("perception capture failed: {e}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(tag: &str) -> Screenshot {
        Screenshot::test_frame(tag)
    }

    /// Two screenshots compare equal when their base64 is identical; a
    /// distinct tag is a distinct frame.
    #[tokio::test]
    async fn sequence_is_monotonic_and_latest_is_kept() {
        let hub = Arc::new(PerceptionHub::new(PerceptionConfig::default()));
        assert_eq!(hub.current_seq(), 0);
        let rx = hub.subscribe_frames();
        let e1 = hub.publish_screenshot(shot("a"));
        let e2 = hub.publish_screenshot(shot("a"));
        assert_eq!((e1.seq, e2.seq), (1, 2));
        assert_eq!(hub.current_seq(), 2);
        // The watch holds only the latest value; a subscriber that never
        // polled sees frame 2, not a backlog of [1, 2].
        let latest = rx.borrow().clone().expect("a frame");
        assert_eq!(latest.seq, 2);
        assert!(e2.stable, "same bytes → no change");
    }

    #[tokio::test]
    async fn wait_quiet_returns_a_changed_screen_promptly() {
        let hub = Arc::new(PerceptionHub::new(PerceptionConfig {
            capture_interval_ms: 10,
            stable_threshold: 0.5,
            min_window_ms: 200,
        }));
        let baseline = shot("before");
        hub.publish_screenshot(baseline.clone());
        let after = hub.begin_action(Some(&baseline));

        let publisher = {
            let hub = hub.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                hub.publish_screenshot(shot("after-a"));
                tokio::time::sleep(Duration::from_millis(20)).await;
                hub.publish_screenshot(shot("after-a"));
            })
        };
        let started = Instant::now();
        let settled = hub
            .wait_quiet(after, 0.5, Duration::from_millis(200), None)
            .await
            .expect("a frame");
        publisher.await.expect("publisher");
        assert_eq!(settled.base64, shot("after-a").base64);
        assert!(
            started.elapsed() < Duration::from_millis(190),
            "a visible change settles before the floor: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn wait_quiet_holds_an_unchanged_screen_to_the_floor_then_returns() {
        let hub = Arc::new(PerceptionHub::new(PerceptionConfig {
            capture_interval_ms: 10,
            stable_threshold: 0.5,
            min_window_ms: 80,
        }));
        let baseline = shot("same");
        hub.publish_screenshot(baseline.clone());
        let after = hub.begin_action(Some(&baseline));
        let publisher = {
            let hub = hub.clone();
            tokio::spawn(async move {
                for _ in 0..10 {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    hub.publish_screenshot(shot("same"));
                }
            })
        };
        let started = Instant::now();
        let settled = hub
            .wait_quiet(after, 0.5, Duration::from_millis(80), None)
            .await
            .expect("a frame");
        publisher.abort();
        assert_eq!(settled.base64, shot("same").base64);
        assert!(
            started.elapsed() >= Duration::from_millis(70),
            "an unchanged screen waits out the floor: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn wait_quiet_stops_at_the_deadline_with_the_last_frame() {
        let hub = Arc::new(PerceptionHub::new(PerceptionConfig::default()));
        let baseline = shot("before");
        hub.publish_screenshot(baseline.clone());
        let after = hub.begin_action(Some(&baseline));
        let deadline = Instant::now() + Duration::from_millis(30);
        let settled = hub
            .wait_quiet(after, 0.5, Duration::from_secs(60), Some(deadline))
            .await;
        // No frame arrived; the wait returned at the deadline rather than
        // running the full 60s floor.
        assert!(settled.is_none());
        assert!(Instant::now() >= deadline);
    }

    #[tokio::test]
    async fn changed_since_resolves_only_on_a_changed_frame() {
        let hub = Arc::new(PerceptionHub::new(PerceptionConfig {
            capture_interval_ms: 10,
            stable_threshold: 0.5,
            min_window_ms: 100,
        }));
        hub.publish_screenshot(shot("base"));
        let after = hub.current_seq();
        let waiter = {
            let hub = hub.clone();
            tokio::spawn(async move { hub.changed_since(after).await })
        };
        // A steady identical frame is not a change.
        hub.publish_screenshot(shot("base"));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "an unchanged frame must not wake changed_since");
        hub.publish_screenshot(shot("different"));
        let seq = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("woke")
            .expect("task");
        assert_eq!(seq, hub.current_seq());
        assert!(hub.changed_after(after));
    }

    #[tokio::test]
    async fn tree_snapshots_keep_the_latest_read_at_its_seq() {
        let hub = Arc::new(PerceptionHub::new(PerceptionConfig::default()));
        hub.record_tree(vec![]);
        assert_eq!(hub.latest_snapshot().expect("snapshot").seq, 0);
        let e = hub.publish_screenshot(shot("a"));
        let seq = hub.record_tree(vec![]);
        assert_eq!(seq, e.seq);
        assert_eq!(hub.latest_snapshot().expect("snapshot").seq, seq);
    }
    struct StreamAdapter {
        frames: std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<Screenshot>>>,
    }

    #[async_trait::async_trait]
    impl crate::ComputerAdapter for StreamAdapter {
        async fn screenshot(&self, _region: Option<Rect>) -> crate::Result<Screenshot> {
            Err(crate::ComputerError::ScreenshotFailed("polling should not be used".to_string()))
        }

        async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<crate::UiElement>> {
            Ok(Vec::new())
        }

        async fn execute(
            &self,
            _action: crate::DesktopAction,
        ) -> crate::Result<crate::ActionResult> {
            Err(crate::ComputerError::UnsupportedPlatform("test".to_string()))
        }

        async fn wait_for(
            &self,
            _condition: crate::WaitCondition,
            _timeout: Duration,
        ) -> crate::Result<bool> {
            Ok(false)
        }

        fn native_frame_stream(&self) -> Option<tokio::sync::mpsc::Receiver<Screenshot>> {
            self.frames.lock().unwrap_or_else(|e| e.into_inner()).take()
        }
    }

    #[tokio::test]
    async fn capture_loop_consumes_native_frame_stream_without_polling() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let adapter: Arc<dyn crate::ComputerAdapter> = Arc::new(StreamAdapter {
            frames: std::sync::Mutex::new(Some(rx)),
        });
        let hub = Arc::new(PerceptionHub::new(PerceptionConfig::default()));
        let (stop_tx, stop_rx) = watch::channel(false);
        let loop_handle = {
            let hub = hub.clone();
            let adapter = adapter.clone();
            tokio::spawn(async move { capture_loop(adapter, hub, stop_rx).await })
        };
        tx.send(shot("native-a")).await.expect("send frame");
        tx.send(shot("native-b")).await.expect("send frame");
        let deadline = Instant::now() + Duration::from_secs(2);
        while hub.current_seq() < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(hub.current_seq(), 2);
        stop_tx.send(true).expect("signal stop");
        tokio::time::timeout(Duration::from_secs(2), loop_handle)
            .await
            .expect("capture loop stops")
            .expect("capture loop task");
    }
}
