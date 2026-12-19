//! Lean admission and ownership for desktop-mutating work.
//!
//! This is not a general-purpose multi-tenant scheduler. It is the small
//! shared boundary the desktop paths can call before dispatching input:
//!
//! * claims are read/write leases on a handful of resources (desktop, display,
//!   window, app), acquired in a deterministic order;
//! * at most one owner may hold a mutating lease at a time, so two sessions
//!   cannot interleave clicks and typing on one shared desktop;
//! * held keys and pointer buttons are tracked in a small ledger and new input
//!   is blocked while cleanup is pending, failed or unknown;
//! * cleanup may only be confirmed by the owner/backend that pressed the
//!   input.
//!
//! Cross-process serialization remains provided by
//! [`TargetLocks::lock_across_processes`](crate::platform_tools::target_lock::TargetLocks::lock_across_processes);
//! the session takes that lock around the same mutating dispatch. This module
//! is deliberately in-process and lightweight.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use crate::types::{CleanupState, HeldInputState, ObservationBinding, PreflightRefusal};

/// Resource a desktop actor can claim.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DesktopClaim {
    /// The shared pointer/focus surface as a whole.
    Desktop,
    /// One display, keyed by platform identifier.
    Display(String),
    /// One window, keyed by platform identifier.
    Window(String),
    /// One application, keyed by app name or pid.
    App(String),
}

impl DesktopClaim {
    /// Stable resource key used inside the authority map.
    pub fn key(&self) -> String {
        match self {
            Self::Desktop => "desktop".to_string(),
            Self::Display(id) => format!("display:{id}"),
            Self::Window(id) => format!("window:{id}"),
            Self::App(id) => format!("app:{id}"),
        }
    }
}

/// Read or write access to a claimed resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimMode {
    /// Observation or read-only work; concurrent with other readers.
    Read,
    /// Input dispatch or a mutation; exclusive.
    Write,
}

/// One requested claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimRequest {
    pub claim: DesktopClaim,
    pub mode: ClaimMode,
}

impl ClaimRequest {
    pub fn read(claim: DesktopClaim) -> Self {
        Self { claim, mode: ClaimMode::Read }
    }

    pub fn write(claim: DesktopClaim) -> Self {
        Self { claim, mode: ClaimMode::Write }
    }
}

/// Request for a desktop authority lease.
#[derive(Debug, Clone)]
pub struct AuthorityRequest {
    /// Stable identity of the session/task taking the lease.
    pub owner: String,
    /// Resource claims; the desktop gets an implicit write claim when
    /// `mutating` is true.
    pub claims: Vec<ClaimRequest>,
    /// Whether this lease may mutate the desktop.
    pub mutating: bool,
    /// How long to wait before refusing the lease.
    pub timeout: Option<Duration>,
}

impl AuthorityRequest {
    /// A mutating request over the desktop and optional narrower resources.
    pub fn mutating(owner: impl Into<String>, claims: Vec<ClaimRequest>) -> Self {
        Self {
            owner: owner.into(),
            claims,
            mutating: true,
            timeout: Some(Duration::from_secs(2)),
        }
    }

    /// A read-only request.
    pub fn reading(owner: impl Into<String>, claims: Vec<ClaimRequest>) -> Self {
        Self {
            owner: owner.into(),
            claims,
            mutating: false,
            timeout: Some(Duration::from_secs(2)),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// Result of trying to take an authority lease.
#[derive(Debug)]
pub enum AuthorityError {
    /// The resource or owner slot is busy; nothing was acquired.
    Busy {
        resource: String,
        owner: Option<String>,
    },
    /// The requester already held the mutating slot.
    MutatingOwnerHeld { current: String },
}

impl AuthorityError {
    /// Convert to the shared preflight vocabulary so callers can return a
    /// refusal without dispatching.
    pub fn as_preflight_refusal(&self) -> PreflightRefusal {
        match self {
            Self::Busy { resource, .. } => PreflightRefusal::new(
                "desktop_busy",
                format!("another desktop action holds {resource}; re-observe and retry"),
            ),
            Self::MutatingOwnerHeld { current } => PreflightRefusal::new(
                "desktop_busy",
                format!("desktop is owned by {current}; wait or re-observe"),
            ),
        }
    }
}

/// Held only to keep the resource lock alive for the lease's lifetime.
#[allow(dead_code)] // the guard's only purpose is its Drop
enum HeldGuard {
    Read(OwnedRwLockReadGuard<()>),
    Write(OwnedRwLockWriteGuard<()>),
}

struct Inner {
    locks: Mutex<HashMap<String, Arc<RwLock<()>>>>,
    owner: Mutex<Option<String>>,
    admission: tokio::sync::Mutex<()>,
    held: Mutex<HashMap<String, HeldInputState>>,
}

impl Inner {
    fn lock_for(&self, key: &str) -> Arc<RwLock<()>> {
        let mut locks = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(locks.entry(key.to_string()).or_default())
    }

    fn current_owner(&self) -> Option<String> {
        self.owner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// In-process admission, ownership and held-input ledger for desktop work.
#[derive(Clone)]
pub struct DesktopAuthority {
    inner: Arc<Inner>,
}

impl Default for DesktopAuthority {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopAuthority {
    /// A standalone authority (useful in tests and embedded drivers).
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                locks: Mutex::new(HashMap::new()),
                owner: Mutex::new(None),
                admission: tokio::sync::Mutex::new(()),
                held: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Process-wide authority shared by sessions and tools.
    pub fn global() -> &'static DesktopAuthority {
        static AUTHORITY: OnceLock<DesktopAuthority> = OnceLock::new();
        AUTHORITY.get_or_init(DesktopAuthority::new)
    }

    /// Take a lease, waiting up to the request timeout.
    pub async fn acquire(
        &self,
        request: AuthorityRequest,
    ) -> Result<AuthorityLease, AuthorityError> {
        let timeout = request.timeout.unwrap_or(Duration::from_secs(2));
        match tokio::time::timeout(timeout, self.acquire_inner(request)).await {
            Ok(result) => result,
            Err(_) => Err(AuthorityError::Busy {
                resource: "desktop".to_string(),
                owner: self.current_owner(),
            }),
        }
    }

    async fn acquire_inner(
        &self,
        request: AuthorityRequest,
    ) -> Result<AuthorityLease, AuthorityError> {
        // Admission is serialized so checking the mutating owner and taking
        // resource locks cannot race with another writer.
        let admission = self.inner.admission.lock().await;

        if request.mutating {
            if let Some(current) = self.current_owner() {
                return Err(AuthorityError::MutatingOwnerHeld { current });
            }
        }

        // Collapse duplicate resource claims to the strongest mode and sort by
        // key so two callers always acquire in the same order.
        let mut needed: BTreeMap<String, ClaimMode> = BTreeMap::new();
        for request_claim in &request.claims {
            let key = request_claim.claim.key();
            let mode = needed
                .get(&key)
                .copied()
                .map(|existing| match (existing, request_claim.mode) {
                    (ClaimMode::Write, _) | (_, ClaimMode::Write) => ClaimMode::Write,
                    _ => ClaimMode::Read,
                })
                .unwrap_or(request_claim.mode);
            needed.insert(key, mode);
        }
        if request.mutating {
            needed.insert(DesktopClaim::Desktop.key(), ClaimMode::Write);
        }

        let mut guards = Vec::with_capacity(needed.len());
        let mut keys = Vec::with_capacity(needed.len());
        for (key, mode) in needed {
            let lock = self.inner.lock_for(&key);
            match mode {
                ClaimMode::Write => guards.push(HeldGuard::Write(lock.write_owned().await)),
                ClaimMode::Read => guards.push(HeldGuard::Read(lock.read_owned().await)),
            }
            keys.push(key);
        }

        if request.mutating {
            *self
                .inner
                .owner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(request.owner.clone());
        }
        drop(admission);

        Ok(AuthorityLease {
            inner: Arc::clone(&self.inner),
            owner: request.owner,
            mutating: request.mutating,
            claims: keys,
            _guards: guards,
        })
    }

    /// Current mutating owner, if any.
    pub fn current_owner(&self) -> Option<String> {
        self.inner.current_owner()
    }

    /// Whether no held-input ledger entry blocks new input.
    pub fn input_ready(&self) -> bool {
        self.inner
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .all(|state| state.permits_input())
    }

    /// Record held input for an owner/backend before dispatching a gesture
    /// that might not finish cleanly.
    pub fn record_held(
        &self,
        owner: &str,
        backend: Option<&str>,
        binding: Option<ObservationBinding>,
        key: Option<String>,
        button: Option<String>,
    ) {
        let mut held = self
            .inner
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = held.entry(owner.to_string()).or_default();
        entry.observation = binding;
        entry.record_held(Some(owner.to_string()), backend.map(ToString::to_string), key, button);
    }

    /// The held-input state for an owner, if any.
    pub fn held_for(&self, owner: &str) -> Option<HeldInputState> {
        self.inner
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(owner)
            .cloned()
    }

    /// Whether this owner may release cleanup.
    pub fn owner_can_cleanup(&self, owner: &str, backend: Option<&str>) -> bool {
        let held = self
            .inner
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        held.get(owner).is_some_and(|state| {
            state.cleanup == CleanupState::Pending && state.backend.as_deref() == backend
        })
    }

    /// Confirm or fail cleanup. Only the recording owner/backend can change
    /// the ledger; a failed or unknown cleanup keeps input blocked.
    pub fn finish_cleanup(
        &self,
        owner: &str,
        backend: Option<&str>,
        outcome: CleanupState,
    ) -> bool {
        let mut held = self
            .inner
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(state) = held.get_mut(owner) else {
            return false;
        };
        if state.backend.as_deref() != backend {
            return false;
        }
        match outcome {
            CleanupState::Completed | CleanupState::NotNeeded => {
                held.remove(owner);
                true
            }
            CleanupState::Pending | CleanupState::Failed | CleanupState::Unknown => {
                state.mark_blocked(outcome);
                true
            }
        }
    }
}

/// A held authority lease. Dropping it releases the resource claims and the
/// mutating-owner slot.
pub struct AuthorityLease {
    inner: Arc<Inner>,
    owner: String,
    mutating: bool,
    claims: Vec<String>,
    _guards: Vec<HeldGuard>,
}

impl AuthorityLease {
    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn mutating(&self) -> bool {
        self.mutating
    }

    pub fn claims(&self) -> &[String] {
        &self.claims
    }
}

impl Drop for AuthorityLease {
    fn drop(&mut self) {
        if self.mutating {
            let mut owner = self
                .inner
                .owner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if owner.as_deref() == Some(self.owner.as_str()) {
                *owner = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn two_mutating_owners_do_not_overlap() {
        let authority = DesktopAuthority::new();
        let first = authority
            .acquire(AuthorityRequest::mutating(
                "session-a",
                vec![ClaimRequest::write(DesktopClaim::Window("w1".into()))],
            ))
            .await
            .unwrap();

        let second = authority
            .acquire(
                AuthorityRequest::mutating(
                    "session-b",
                    vec![ClaimRequest::write(DesktopClaim::Window("w1".into()))],
                )
                .with_timeout(Duration::from_millis(50)),
            )
            .await;
        assert!(matches!(second, Err(AuthorityError::MutatingOwnerHeld { .. })));
        assert_eq!(authority.current_owner().as_deref(), Some("session-a"));

        drop(first);
        let third = authority
            .acquire(AuthorityRequest::mutating(
                "session-b",
                vec![ClaimRequest::write(DesktopClaim::Window("w1".into()))],
            ))
            .await;
        assert!(third.is_ok());
    }

    #[tokio::test]
    async fn readers_share_but_a_writer_waits() {
        let authority = DesktopAuthority::new();
        let read_a = authority
            .acquire(AuthorityRequest::reading(
                "reader-a",
                vec![ClaimRequest::read(DesktopClaim::App("mail".into()))],
            ))
            .await
            .unwrap();
        let read_b = authority
            .acquire(AuthorityRequest::reading(
                "reader-b",
                vec![ClaimRequest::read(DesktopClaim::App("mail".into()))],
            ))
            .await
            .unwrap();
        assert!(authority.current_owner().is_none());

        let writer = authority
            .acquire(
                AuthorityRequest::mutating(
                    "writer",
                    vec![ClaimRequest::write(DesktopClaim::App("mail".into()))],
                )
                .with_timeout(Duration::from_millis(40)),
            )
            .await;
        assert!(writer.is_err(), "writer entered while readers were active");
        drop(read_a);
        drop(read_b);

        let writer = authority
            .acquire(AuthorityRequest::mutating(
                "writer",
                vec![ClaimRequest::write(DesktopClaim::App("mail".into()))],
            ))
            .await;
        assert!(writer.is_ok());
    }

    #[tokio::test]
    async fn different_resources_can_be_held_by_different_mutating_owners() {
        let authority = DesktopAuthority::new();
        // Mutating requests always imply the desktop write claim, so test the
        // read path for a second resource while another resource is written.
        let _write = authority
            .acquire(AuthorityRequest::mutating(
                "writer",
                vec![ClaimRequest::write(DesktopClaim::Window("w1".into()))],
            ))
            .await
            .unwrap();
        let other = authority
            .acquire(
                AuthorityRequest::reading(
                    "reader",
                    vec![ClaimRequest::read(DesktopClaim::Window("w2".into()))],
                )
                .with_timeout(Duration::from_millis(50)),
            )
            .await;
        assert!(other.is_ok(), "an unrelated window waited on the desktop write");
    }

    #[tokio::test]
    async fn held_input_blocks_until_the_originating_owner_confirms_cleanup() {
        let authority = DesktopAuthority::new();
        assert!(authority.input_ready());
        authority.record_held("owner-a", Some("x11_native"), None, None, Some("left".into()));
        assert!(!authority.input_ready());
        assert!(!authority.finish_cleanup("owner-b", Some("x11_native"), CleanupState::Completed));
        assert!(!authority.finish_cleanup("owner-a", Some("wgc"), CleanupState::Completed));
        assert!(!authority.input_ready(), "wrong owner/backend cleared cleanup");

        assert!(authority.finish_cleanup("owner-a", Some("x11_native"), CleanupState::Failed));
        assert!(!authority.input_ready(), "failed cleanup unblocked input");

        assert!(authority.finish_cleanup("owner-a", Some("x11_native"), CleanupState::Completed));
        assert!(authority.input_ready());

        // A ledger entry with no recorded backend cannot be cleared by a caller
        // that claims one, or by a different backend.
        authority.record_held("owner-c", None, None, None, None);
        assert!(!authority.finish_cleanup("owner-c", Some("x11_native"), CleanupState::Completed));
        assert!(authority.owner_can_cleanup("owner-c", None));
        assert!(authority.finish_cleanup("owner-c", None, CleanupState::Completed));
        assert!(authority.input_ready());
    }

    #[tokio::test]
    async fn overlapping_lease_attempts_are_serialized() {
        let authority = Arc::new(DesktopAuthority::new());
        let started = Arc::new(AtomicBool::new(false));
        let first_authority = authority.clone();
        let first_started = started.clone();
        let first = tokio::spawn(async move {
            let _lease = first_authority
                .acquire(AuthorityRequest::mutating("a", vec![]))
                .await
                .unwrap();
            first_started.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(80)).await;
        });
        while !started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        let second = authority
            .acquire(
                AuthorityRequest::mutating("b", vec![]).with_timeout(Duration::from_millis(20)),
            )
            .await;
        assert!(second.is_err(), "two mutating owners held the desktop at once");
        first.await.unwrap();
    }
}
