//! Serialize the tools that act on one shared target.
//!
//! Everything that injects input on a machine shares a single pointer and a
//! single focus. Two conversations — or a parent and its delegated child — can
//! therefore be told to act at the same time and interleave: one types into a
//! field while the other clicks somewhere else, and both report success. The
//! only serialization that existed was per conversation, which answers a
//! different question ("is this conversation busy?") from the one that matters
//! ("is this display busy?").
//!
//! The platform tool descriptions say the desktop is shared rather than owned.
//! This is the mechanism behind that sentence.
//!
//! Keyed by *kind* of target rather than by exact target. Two devices attached
//! to one host are then serialized unnecessarily, which costs throughput and
//! never correctness; keying tightly enough to avoid that would mean a pinned
//! serial and an unpinned call on the same device taking different locks, which
//! is the failure this exists to prevent.
//!
//! Android is the exception, because there the coarse key became visible: a
//! desktop with two phones attached serialised them for no reason. Its lock is
//! still one per *kind* of target in the case that matters — [the device
//! key](ANDROID) — and [`android_device`] narrows it to a serial when the
//! caller knows which device it is about to address. A call that cannot name a
//! serial takes the kind lock, which is what a call with no `-s` actually is:
//! adb resolves it to whatever is attached.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// Input to a desktop: one pointer, one focus, wherever it is driven from.
pub const DESKTOP: &str = "desktop-input";
/// Input to an Android device, over adb.
pub const ANDROID: &str = "android-input";

/// The device key for one serial: a phone, not a kind of phone.
///
/// Two phones attached to one host are separate pointers and separate focuses.
/// Keying them together made every call on one wait for a call on the other,
/// which is pure cost — and it is the kind of cost a caller fixes by not
/// taking the lock at all, which is what the lock exists to prevent.
pub fn android_device(serial: &str) -> String {
    format!("android-device:{serial}")
}

/// One virtual display of one phone.
///
/// A display has its own focus, so two displays on one phone are two places to
/// type — the per-device lock made them wait for each other for no reason. The
/// user's own screen (display 0) is *not* keyed this way: it has one focus and
/// one visible owner, and [`android_device`] is what protects it.
pub fn android_display(serial: &str, display: i32) -> String {
    format!("android-display:{serial}:{display}")
}

/// One app on one phone, whatever display it is on.
///
/// Taking this *as well as* a display lock is what stops two tasks driving the
/// same app on two different displays: the displays do not conflict, but the
/// app does — one process, one account, one set of unsaved edits. It is always
/// taken after the display lock and never on its own, so the two can never
/// deadlock.
pub fn android_app(serial: &str, package: &str) -> String {
    format!("android-app:{serial}:{package}")
}

/// Who holds a target lock, recorded for diagnostics and refusal evidence.
///
/// `owner`, `session_generation` and `mutation_epoch` are the canonical
/// holder fields. The optional `session`/`epoch` aliases keep callers that
/// only know a free-form session or epoch source-compatible.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetLeaseMeta {
    pub owner: String,
    pub session_generation: u64,
    pub mutation_epoch: u64,
    pub session: Option<String>,
    pub epoch: Option<u64>,
}

/// Who owns a target lease.
///
/// Recorded next to the cross-process lock and alongside held input so a
/// recovery path can tell which session/run left a button down instead of
/// assuming "nobody" and dispatching a new action on top of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetOwner {
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub step_index: Option<usize>,
    pub process_id: u32,
    #[serde(default)]
    pub acquired_at_ms: u64,
}

impl TargetOwner {
    /// Describe the current process owning `key`.
    pub fn local(session_id: Option<String>) -> Self {
        Self {
            session_id,
            run_id: None,
            step_index: None,
            process_id: std::process::id(),
            acquired_at_ms: now_unix_ms(),
        }
    }

    /// Derive lease metadata from an input owner.
    pub fn from_input(owner: &crate::platform_windows::input::InputOwner) -> Self {
        Self {
            session_id: owner.session_id.clone(),
            run_id: owner.run_id.clone(),
            step_index: owner.step_index,
            process_id: std::process::id(),
            acquired_at_ms: now_unix_ms(),
        }
    }

    /// Whether two owners name the same session/run/step (process is not part
    /// of the identity because a restarted process still resumes the same run).
    pub fn same_logical_owner(&self, other: &Self) -> bool {
        self.session_id == other.session_id
            && self.run_id == other.run_id
            && self.step_index == other.step_index
    }

    pub fn with_run(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    pub fn with_step(mut self, step_index: usize) -> Self {
        self.step_index = Some(step_index);
        self
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Sidecar file that records the current owner next to the lock file.
pub fn owner_path(key: &str) -> PathBuf {
    crate::platform_tools::file_lock::lock_path(key).with_extension("owner")
}

/// Read the owner metadata left next to a target lock, when present.
///
/// Absence is normal (a crashed process never cleaned it up, or the lock is
/// local-only) and means "unknown", not "free".
pub fn read_owner_metadata(key: &str) -> Option<TargetOwner> {
    let bytes = std::fs::read(owner_path(key)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// One target's lock, held until dropped.
///
/// Two layers, because they answer two different questions. The
/// [in-process](Self::lock) handle serialises the tasks of *this* process; the
/// [process lock](Self::lock_across_processes) is a file lock that serialises
/// this process against the gateway, the CLI, and any delegated child driving
/// the same display. The cross-process layer is the one that is real outside a
/// single binary, and it is what every caller should take.
pub struct TargetLease {
    /// The in-process half. Dropped first on release — the outer lock is the
    /// file lock, so its `Drop` runs before this field's and the file stays
    /// held while the local queue drains.
    _local: Option<OwnedMutexGuard<()>>,
    /// The cross-process half, when the platform could provide one.
    _file: Option<crate::platform_tools::file_lock::FileLock>,
    /// The key, for diagnostics.
    key: String,
    /// Holder identity for diagnostics; `None` for callers that have no
    /// session/observation context.
    meta: Option<TargetLeaseMeta>,
    /// Session/run/step that holds the target.
    owner: TargetOwner,
    /// Sidecar metadata file written when the file lock was taken.
    metadata_path: Option<PathBuf>,
}

impl TargetLease {
    /// The target this lease is on.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Record who holds the lock and under which generation/epoch.
    pub fn with_meta(
        mut self,
        owner: impl Into<String>,
        session_generation: u64,
        mutation_epoch: u64,
    ) -> Self {
        let owner = owner.into();
        self.meta = Some(TargetLeaseMeta {
            owner: owner.clone(),
            session_generation,
            mutation_epoch,
            session: None,
            epoch: Some(mutation_epoch),
        });
        self.owner = TargetOwner {
            session_id: Some(owner),
            run_id: None,
            step_index: None,
            process_id: std::process::id(),
            acquired_at_ms: now_unix_ms(),
        };
        if let Some(path) = &self.metadata_path {
            if let Err(error) = write_owner_metadata(path, &self.owner) {
                tracing::warn!(
                    "failed to update target owner metadata {}: {}",
                    path.display(),
                    error
                );
            }
        }
        self
    }

    /// The recorded holder, when the caller supplied one.
    pub fn meta(&self) -> Option<&TargetLeaseMeta> {
        self.meta.as_ref()
    }

    /// Owner that took the lease, when known.
    pub fn owner(&self) -> Option<&str> {
        self.meta.as_ref().map(|meta| meta.owner.as_str())
    }

    /// Session that took the lease, when known.
    pub fn session(&self) -> Option<&str> {
        self.meta.as_ref().and_then(|meta| meta.session.as_deref())
    }

    /// Mutation epoch this lease was taken for, when known.
    pub fn epoch(&self) -> Option<u64> {
        self.meta.as_ref().and_then(|meta| meta.epoch)
    }

    /// Structured session/run/step owner recorded for this lease.
    pub fn target_owner(&self) -> &TargetOwner {
        &self.owner
    }

    /// Whether the cross-process half was taken.
    ///
    /// False means the file lock could not be created — a read-only data
    /// directory, a filesystem without advisory locks. The caller still holds
    /// the in-process lock; it is the *other* processes that are unprotected,
    /// which is why the caller is told rather than left to assume.
    pub fn is_process_wide(&self) -> bool {
        self._file.is_some()
    }
}

impl Drop for TargetLease {
    fn drop(&mut self) {
        // Remove the sidecar before the file lock drops so a new holder never
        // reads our metadata as its own. The file lock itself stays held while
        // this runs because fields drop after this body.
        if let Some(path) = &self.metadata_path {
            if let Err(error) = std::fs::remove_file(path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        "failed to remove target owner metadata {}: {}",
                        path.display(),
                        error
                    );
                }
            }
        }
    }
}

/// One app's lock, and how many writes have finished on it.
#[derive(Default)]
struct AppGate {
    /// Held as an `Arc` so a caller's owned guard can be taken from a clone of
    /// it, without borrowing the gate the map owns.
    lock: Arc<AsyncMutex<()>>,
    completed: Arc<AtomicU64>,
}

/// Exclusive use of one app, plus whether it arrived too late to be useful.
///
/// A caller finds out which app it is about to write to by reading the screen,
/// and only then takes that app's lock — so the read is necessarily older than
/// the lock. When another write to the same app finished in between, possibly
/// on another display, [`stale`](Self::stale) says so and the caller re-reads
/// rather than acting on a screen that has moved.
pub struct AppLease {
    guard: Option<OwnedMutexGuard<()>>,
    completed: Option<Arc<AtomicU64>>,
    pub stale: bool,
}

impl AppLease {
    /// A lease nobody needed: no app was named.
    pub fn none() -> Self {
        Self {
            guard: None,
            completed: None,
            stale: false,
        }
    }

    pub fn is_held(&self) -> bool {
        self.guard.is_some()
    }
}

impl Drop for AppLease {
    fn drop(&mut self) {
        // Counted here, on release, not on acquisition: a caller that acquired,
        // wrote and released once must not read its own write as somebody
        // else's and consider its own read stale.
        if let Some(completed) = &self.completed {
            completed.fetch_add(1, Ordering::SeqCst);
        }
        // Then the guard falls, releasing the app for the next writer.
    }
}

/// The app leases and their completion counts.
#[derive(Default)]
pub struct AppGates {
    gates: Mutex<HashMap<String, Arc<AppGate>>>,
}

impl AppGates {
    pub fn global() -> &'static AppGates {
        static GATES: OnceLock<AppGates> = OnceLock::new();
        GATES.get_or_init(AppGates::default)
    }

    fn gate(&self, key: &str) -> Arc<AppGate> {
        let mut gates = self
            .gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(gates.entry(key.to_string()).or_default())
    }

    /// How many writes to this app have finished so far.
    ///
    /// Take this *before* reading the screen, and hand it to
    /// [`lease`](Self::lease) afterwards.
    pub fn completed(&self, key: &str) -> u64 {
        self.gate(key).completed.load(Ordering::SeqCst)
    }

    /// Wait for exclusive use of one app.
    ///
    /// `seen_completed` is what [`completed`](Self::completed) said before the
    /// screen was read; the lease reports whether that read is still current.
    pub async fn lease(&self, key: &str, seen_completed: u64) -> AppLease {
        let gate = self.gate(key);
        let guard = gate.lock.clone().lock_owned().await;
        AppLease {
            stale: gate.completed.load(Ordering::SeqCst) != seen_completed,
            completed: Some(Arc::clone(&gate.completed)),
            guard: Some(guard),
        }
    }
}

/// Process-wide locks, one per target.
#[derive(Default)]
pub struct TargetLocks {
    locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    /// Leases that must stay held past the call that took them because
    /// cleanup failed and input is still unavailable.
    ///
    /// Shared process-wide so any cleanup path — the adapter's
    /// `cleanup_input`, the desktop-control tool — can take the retained
    /// lease while cleaning up, instead of a second path blocking on the lock
    /// it needs to release.
    retained: Mutex<HashMap<String, TargetLease>>,
}

impl TargetLocks {
    /// The locks for this process.
    ///
    /// Process-wide because the target is: the adapters and tools that share a
    /// display are reached from different registries and different agents.
    pub fn global() -> &'static TargetLocks {
        static LOCKS: OnceLock<TargetLocks> = OnceLock::new();
        LOCKS.get_or_init(TargetLocks::default)
    }

    /// Wait for exclusive use of a named target.
    ///
    /// The key is a `String` because one of the targets names a device: two
    /// phones on one host are two places to type, not one.
    pub async fn lock_named(&self, key: &str) -> OwnedMutexGuard<()> {
        self.handle(key).lock_owned().await
    }

    /// The lock object for `key`, created on first use.
    ///
    /// Public so a caller that has to take two locks can take them in one
    /// place and in one order ([`lock_named`](Self::lock_named) on each).
    pub fn handle(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(locks.entry(key.to_string()).or_default())
    }

    /// Wait for exclusive use of a target, holding it until the guard drops.
    pub async fn lock(&self, key: &'static str) -> OwnedMutexGuard<()> {
        // The map's guard is gone by here: only the target's own lock is held
        // across the await, and only by the caller that asked for it.
        self.lock_named(key).await
    }

    /// Wait for exclusive use of a named target, across processes.
    ///
    /// This is the lock a caller that drives a display should take: the
    /// in-process handle, then the file lock that the other processes on this
    /// host contend for too. The two layers are always acquired in the same
    /// order — local first, file second — so two waiters cannot deadlock by
    /// taking them in opposite orders.
    ///
    /// A file lock that cannot be created is **not** fatal: the in-process
    /// lock still holds, and the failure is reported through
    /// [`TargetLease::is_process_wide`] rather than silently swallowed. What
    /// must not happen is proceeding as if the file lock were held.
    pub async fn lock_across_processes(&self, key: &str) -> TargetLease {
        self.lock_across_processes_impl(
            key,
            Some(TargetLeaseMeta::default()),
            TargetOwner::local(None),
        )
        .await
    }

    /// Like [`lock_across_processes`](Self::lock_across_processes), recording
    /// who holds the target lease and at which mutation epoch.
    pub async fn lock_across_processes_with_meta(
        &self,
        key: &str,
        meta: TargetLeaseMeta,
    ) -> TargetLease {
        let owner = TargetOwner {
            session_id: meta
                .session
                .clone()
                .or_else(|| (!meta.owner.is_empty()).then(|| meta.owner.clone())),
            run_id: None,
            step_index: None,
            process_id: std::process::id(),
            acquired_at_ms: now_unix_ms(),
        };
        self.lock_across_processes_impl(key, Some(meta), owner)
            .await
    }

    /// Acquire a cross-process target lock and record who owns it.
    ///
    /// Metadata is written only after the file lock is held, and removed on
    /// drop while the lock is still held, so another waiter can never observe
    /// a previous holder's owner as its own.
    pub async fn lock_across_processes_owned(&self, key: &str, owner: TargetOwner) -> TargetLease {
        let meta = TargetLeaseMeta {
            owner: owner
                .session_id
                .clone()
                .or_else(|| owner.run_id.clone())
                .unwrap_or_default(),
            session_generation: 0,
            mutation_epoch: 0,
            session: owner.session_id.clone(),
            epoch: None,
        };
        self.lock_across_processes_impl(key, Some(meta), owner)
            .await
    }

    async fn lock_across_processes_impl(
        &self,
        key: &str,
        meta: Option<TargetLeaseMeta>,
        owner: TargetOwner,
    ) -> TargetLease {
        let local = self.lock_named(key).await;
        let file = match crate::platform_tools::file_lock::FileLock::acquire(
            crate::platform_tools::file_lock::lock_path(key),
            crate::platform_tools::file_lock::DEFAULT_TIMEOUT,
        ) {
            Ok(file) => Some(file),
            Err(e) => {
                // The action still runs serialised against this process; that
                // is strictly better than refusing, and the caller can say so.
                tracing::warn!(
                    "cross-process lock for '{}' unavailable, serialising within this process \
                     only: {}",
                    key,
                    e
                );
                None
            }
        };
        let metadata_path = if file.is_some() {
            let path = owner_path(key);
            match write_owner_metadata(&path, &owner) {
                Ok(()) => Some(path),
                Err(error) => {
                    tracing::warn!(
                        "failed to record target owner metadata {}: {}",
                        path.display(),
                        error
                    );
                    None
                }
            }
        } else {
            None
        };
        TargetLease {
            _local: Some(local),
            _file: file,
            key: key.to_string(),
            meta,
            owner,
            metadata_path,
        }
    }

    /// Keep `lease` held for `key` after the current call returns because
    /// input cleanup failed.
    ///
    /// Returns any lease already retained for the key; the new one wins so a
    /// later failure replaces an older lease rather than silently dropping
    /// either guard while the lock state is uncertain.
    pub fn retain_lease(&self, lease: TargetLease) -> Option<TargetLease> {
        let key = lease.key().to_string();
        self.retained
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, lease)
    }

    /// Take back a retained lease so the caller can release it after a
    /// verified cleanup, or keep working under it while clearing the held
    /// input.
    pub fn take_retained_lease(&self, key: &str) -> Option<TargetLease> {
        self.retained
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(key)
    }

    /// Whether a lease for `key` is still retained because cleanup has not
    /// been verified.
    pub fn has_retained_lease(&self, key: &str) -> bool {
        self.retained
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(key)
    }
}

fn write_owner_metadata(path: &PathBuf, owner: &TargetOwner) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(owner)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    std::fs::write(path, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// One holder at a time for a given target.
    #[tokio::test]
    async fn the_same_target_is_held_exclusively() {
        let locks = Arc::new(TargetLocks::default());
        let concurrent = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let mut tasks = Vec::new();
        for _ in 0..4 {
            let locks = Arc::clone(&locks);
            let concurrent = Arc::clone(&concurrent);
            let peak = Arc::clone(&peak);
            tasks.push(tokio::spawn(async move {
                let _guard = locks.lock(DESKTOP).await;
                let now = concurrent.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                concurrent.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }

        assert_eq!(peak.load(Ordering::SeqCst), 1, "two holders of one target overlapped");
    }

    /// Different targets do not wait on each other.
    #[tokio::test]
    async fn different_targets_do_not_block_each_other() {
        let locks = Arc::new(TargetLocks::default());

        let _desktop = locks.lock(DESKTOP).await;
        let android = tokio::time::timeout(Duration::from_millis(200), locks.lock(ANDROID)).await;
        assert!(android.is_ok(), "the android lock waited on the desktop lock");
    }

    /// Two phones are two targets.
    #[tokio::test]
    async fn different_serials_do_not_block_each_other() {
        let locks = TargetLocks::default();
        let _one = locks.lock_named(&android_device("emulator-5554")).await;
        let other = tokio::time::timeout(
            Duration::from_millis(200),
            locks.lock_named(&android_device("emulator-5556")),
        )
        .await;
        assert!(other.is_ok(), "a second phone waited on the first");
    }

    /// The same serial, addressed twice, is the same phone.
    #[tokio::test]
    async fn one_serial_is_one_target() {
        let locks = Arc::new(TargetLocks::default());
        let _held = locks.lock_named(&android_device("emulator-5554")).await;
        let second = tokio::time::timeout(
            Duration::from_millis(200),
            locks.lock_named(&android_device("emulator-5554")),
        )
        .await;
        assert!(second.is_err(), "the same phone was locked twice at once");
    }

    /// The guard is what releases it.
    #[tokio::test]
    async fn dropping_the_guard_releases_the_target() {
        let locks = TargetLocks::default();
        {
            let _guard = locks.lock(DESKTOP).await;
        }
        let again = tokio::time::timeout(Duration::from_millis(200), locks.lock(DESKTOP)).await;
        assert!(again.is_ok(), "the target stayed locked after its guard dropped");
    }

    /// Two displays of one phone are two focuses; the same app on both is still
    /// one app.
    #[tokio::test]
    async fn one_app_on_two_displays_is_one_app() {
        let gates = AppGates::default();
        let key = android_app("emulator-5554", "com.example.chat");
        let _held = gates.lease(&key, 0).await;
        let second = tokio::time::timeout(Duration::from_millis(200), gates.lease(&key, 0)).await;
        assert!(second.is_err(), "two writers got into the same app at once");
    }

    /// And two different apps on those displays do not wait for each other.
    #[tokio::test]
    async fn different_apps_on_one_phone_do_not_block_each_other() {
        let gates = AppGates::default();
        let _one = gates
            .lease(&android_app("emulator-5554", "com.example.chat"), 0)
            .await;
        let other = tokio::time::timeout(
            Duration::from_millis(200),
            gates.lease(&android_app("emulator-5554", "com.example.mail"), 0),
        )
        .await;
        assert!(other.is_ok(), "a second app waited on the first");
    }

    /// The same app on two phones is two apps.
    #[tokio::test]
    async fn the_same_app_on_two_phones_is_two_leases() {
        let gates = AppGates::default();
        let _one = gates
            .lease(&android_app("emulator-5554", "com.example.chat"), 0)
            .await;
        let other = tokio::time::timeout(
            Duration::from_millis(200),
            gates.lease(&android_app("emulator-5556", "com.example.chat"), 0),
        )
        .await;
        assert!(other.is_ok(), "a second phone waited on the first");
    }

    /// A lease taken after somebody else wrote to the app says the read that
    /// preceded it is out of date.
    ///
    /// This is the whole reason the completion count exists: the package name
    /// that keys the lease comes from a read taken *before* the lock, so the
    /// read can describe a screen somebody else has already changed.
    #[tokio::test]
    async fn a_lease_after_another_write_reports_a_stale_read() {
        let gates = Arc::new(AppGates::default());
        let key = android_app("emulator-5554", "com.example.chat");

        // Read the count, as a caller does before its screen read.
        let seen = gates.completed(&key);

        // Somebody else writes and finishes first.
        drop(gates.lease(&key, 0).await);

        let late = gates.lease(&key, seen).await;
        assert!(late.stale, "the read was older than a completed write but was not reported");
    }

    /// The writer that got in first has nothing to complain about.
    #[tokio::test]
    async fn an_uncontended_lease_is_not_stale() {
        let gates = AppGates::default();
        let key = android_app("emulator-5554", "com.example.chat");
        let seen = gates.completed(&key);
        assert!(!gates.lease(&key, seen).await.stale);
    }

    /// A lease counting its own release as a foreign write would mark every
    /// second call stale, and the caller would re-read after nothing happened.
    #[tokio::test]
    async fn a_caller_does_not_make_its_own_read_stale() {
        let gates = AppGates::default();
        let key = android_app("emulator-5554", "com.example.chat");
        let seen = gates.completed(&key);
        drop(gates.lease(&key, seen).await);
        let next_seen = gates.completed(&key);
        assert_eq!(next_seen, seen + 1, "the release was not counted");
        assert!(!gates.lease(&key, next_seen).await.stale);
    }

    /// The cross-process lock is taken as part of the same call, so a caller
    /// that takes a target gets both halves without having to know there are
    /// two.
    #[tokio::test]
    async fn a_cross_process_lease_holds_both_layers() {
        let locks = TargetLocks::default();
        let key = "test-cross-process-desktop";
        let lease = locks.lock_across_processes(key).await;
        assert_eq!(lease.key(), key);
        assert!(lease.is_process_wide(), "the file half was not taken");

        // The in-process half is held: a second local waiter must block even
        // though the file half would also refuse it.
        let second = tokio::time::timeout(Duration::from_millis(100), locks.lock_named(key)).await;
        assert!(second.is_err(), "the local lock was not held by the lease");
    }

    /// The file half is a *kernel* lock, not a process-local one: a second
    /// `FileLock` on the same path is refused while the lease is alive,
    /// whether it comes from this process or another. `FileLock`'s own tests
    /// prove the between-opens behaviour; this proves the lease actually
    /// holds it.
    #[tokio::test]
    async fn a_cross_process_lease_contends_with_another_file_holder() {
        let locks = TargetLocks::default();
        let key = "test-cross-process-contention";
        let lease = locks.lock_across_processes(key).await;
        assert!(lease.is_process_wide());

        let path = crate::platform_tools::file_lock::lock_path(key);
        let contended = crate::platform_tools::file_lock::FileLock::try_acquire(&path);
        assert!(
            matches!(contended, Err(crate::platform_tools::file_lock::LockError::TimedOut { .. })),
            "a second file holder got in while the lease was alive"
        );

        drop(lease);
        let after = crate::platform_tools::file_lock::FileLock::try_acquire(&path);
        assert!(after.is_ok(), "the file lock outlived the lease: {after:?}");
    }

    /// A lease retained after a failed cleanup keeps the lock held, can be
    /// taken back by the cleanup path, and releases the lock once dropped
    /// after verified cleanup.
    #[tokio::test]
    async fn a_retained_lease_keeps_the_lock_until_cleanup_takes_it() {
        let locks = TargetLocks::default();
        let key = "test-retained-desktop-leases";
        let lease = locks.lock_across_processes(key).await;
        let replaced = locks.retain_lease(lease);
        assert!(replaced.is_none(), "an unexpected previous retained lease");
        assert!(locks.has_retained_lease(key));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), locks.lock_named(key))
                .await
                .is_err(),
            "a retained lease did not keep the local lock held"
        );

        let taken = locks.take_retained_lease(key);
        assert!(taken.is_some(), "the retained lease could not be taken back");
        assert!(!locks.has_retained_lease(key));
        drop(taken);
        let reacquired = tokio::time::timeout(Duration::from_millis(500), locks.lock_named(key))
            .await
            .expect("the lock stayed held after the retained lease was dropped");
        drop(reacquired);
    }

    /// The cross-process lease records who owns the target while it is held
    /// and removes that sidecar before releasing the file lock.
    #[tokio::test]
    async fn owner_metadata_is_visible_while_held_and_removed_on_drop() {
        let key = format!("test-target-owner-sidecar-{}", std::process::id());
        let path = owner_path(&key);
        if path.exists() {
            std::fs::remove_file(&path).expect("remove stale owner sidecar");
        }

        let owner = TargetOwner::local(Some("session-a".to_string()))
            .with_run("run-7")
            .with_step(4);
        let locks = TargetLocks::default();
        assert_eq!(read_owner_metadata(&key), None);

        let lease = locks.lock_across_processes_owned(&key, owner.clone()).await;
        assert_eq!(lease.target_owner(), &owner);
        assert!(lease.is_process_wide(), "the file lock half was not taken");
        assert!(path.exists(), "owner sidecar was not written");
        assert_eq!(read_owner_metadata(&key), Some(owner.clone()));
        assert_eq!(owner.process_id, std::process::id());
        assert!(owner.acquired_at_ms > 0);

        drop(lease);
        assert!(!path.exists(), "owner sidecar outlived the lease");
        assert_eq!(read_owner_metadata(&key), None);
    }

    #[test]
    fn owner_builders_and_logical_identity_ignore_process_and_timestamp() {
        let base = TargetOwner::local(Some("s-1".to_string()))
            .with_run("r-1")
            .with_step(2);
        assert_eq!(base.session_id.as_deref(), Some("s-1"));
        assert_eq!(base.run_id.as_deref(), Some("r-1"));
        assert_eq!(base.step_index, Some(2));

        let mut restarted = base.clone();
        restarted.process_id = base.process_id.wrapping_add(1);
        restarted.acquired_at_ms = base.acquired_at_ms.saturating_add(1);
        assert!(
            base.same_logical_owner(&restarted),
            "a restarted process resuming the same run is the same logical owner"
        );

        let mut other_session = base.clone();
        other_session.session_id = Some("s-2".to_string());
        assert!(!base.same_logical_owner(&other_session));

        let mut other_run = base.clone();
        other_run.run_id = Some("r-2".to_string());
        assert!(!base.same_logical_owner(&other_run));

        let mut other_step = base.clone();
        other_step.step_index = Some(3);
        assert!(!base.same_logical_owner(&other_step));

        let input = crate::platform_windows::input::InputOwner::new(
            Some("s-9".to_string()),
            Some("r-9".to_string()),
            Some(5),
        );
        let derived = TargetOwner::from_input(&input);
        assert_eq!(derived.session_id.as_deref(), Some("s-9"));
        assert_eq!(derived.run_id.as_deref(), Some("r-9"));
        assert_eq!(derived.step_index, Some(5));
        assert_eq!(derived.process_id, std::process::id());
    }
}
