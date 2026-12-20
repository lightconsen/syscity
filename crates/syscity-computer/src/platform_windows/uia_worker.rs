//! Framing, request lifecycle and client for the native UIA worker.
//!
//! The native UIA client runs out-of-process from the gateway. The gateway
//! keeps the only authorisation of what may be read: every request carries a
//! [`LookTarget`] (exact PID + HWND + process generation) or an opaque
//! `look_id` + path produced by the worker, never a raw runtime id.
//!
//! This module owns the pure protocol state so it can be tested on any host:
//!
//! - **Framing** — 4-byte big-endian length prefix, bounded to
//!   [`MAX_FRAME_BYTES`], incremental decoding of partial/coalesced frames.
//! - **Generation** — every read/call carries the worker generation. A
//!   restart bumps it and invalidates every pending request; late responses
//!   from an older generation are rejected.
//! - **Requests** — request ids are monotonically increasing; pending
//!   requests are capped ([`MAX_PENDING_REQUESTS`]) and each carries a
//!   deadline. Expired deadlines emit a cancel and reject a late reply.
//! - **Cancellation** — explicit cancel marks the request terminated; a late
//!   result is refused rather than delivered.
//! - **Client** — [`WorkerClient`] implements [`UiaBackend`] over an
//!   injectable [`WorkerTransport`], turning timeouts into `Cancel` + a
//!   `Timeout` error and restart generation mismatches into
//!   `WorkerGeneration` errors.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::platform_windows::uia::{
    LookTarget, RawLook, TreeLimits, UiaBackend, UiaBackendError, UiaCall, UiaCallResponse,
};

/// Largest single JSON worker frame accepted (32 MiB).
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// Maximum number of in-flight worker requests.
pub const MAX_PENDING_REQUESTS: usize = 64;
/// Default per-request deadline in milliseconds.
pub const DEFAULT_WORKER_TIMEOUT_MS: u64 = 5_000;
/// Maximum number of terminated request ids remembered for late replies.
const MAX_TERMINATED_IDS: usize = 1024;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Length-prefixed framing error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    TooLarge { declared: usize, max: usize },
    Incomplete { declared: usize, available: usize },
    Invalid(String),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { declared, max } => {
                write!(f, "worker frame of {declared} bytes exceeds limit {max}")
            }
            Self::Incomplete { declared, available } => {
                write!(f, "worker frame declared {declared} bytes, only {available} available")
            }
            Self::Invalid(detail) => write!(f, "invalid worker frame: {detail}"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Encode one payload as a length-prefixed frame.
pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            declared: payload.len(),
            max: MAX_FRAME_BYTES,
        });
    }
    let length = u32::try_from(payload.len())
        .map_err(|_| FrameError::Invalid("payload length exceeds u32".to_string()))?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decode exactly one complete frame from `bytes`.
pub fn decode_frame(bytes: &[u8]) -> Result<Vec<u8>, FrameError> {
    if bytes.len() < 4 {
        return Err(FrameError::Incomplete {
            declared: 0,
            available: bytes.len(),
        });
    }
    let declared = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if declared > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge { declared, max: MAX_FRAME_BYTES });
    }
    let available = bytes.len() - 4;
    if available < declared {
        return Err(FrameError::Incomplete { declared, available });
    }
    Ok(bytes[4..4 + declared].to_vec())
}

/// Incremental frame decoder for a byte stream.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buffer: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Feed bytes and return every complete payload now available. A declared
    /// length over the cap is rejected immediately, before buffering it.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, FrameError> {
        if bytes.len() > MAX_FRAME_BYTES + 4 {
            // Do not copy an unbounded chunk before checking its header.
            let header = [bytes[0], bytes[1], bytes[2], bytes[3]];
            let declared = u32::from_be_bytes(header) as usize;
            if declared > MAX_FRAME_BYTES {
                return Err(FrameError::TooLarge { declared, max: MAX_FRAME_BYTES });
            }
        }
        self.buffer.extend_from_slice(bytes);
        let mut frames = Vec::new();
        loop {
            if self.buffer.len() < 4 {
                break;
            }
            let declared = u32::from_be_bytes([
                self.buffer[0],
                self.buffer[1],
                self.buffer[2],
                self.buffer[3],
            ]) as usize;
            if declared > MAX_FRAME_BYTES {
                return Err(FrameError::TooLarge { declared, max: MAX_FRAME_BYTES });
            }
            if self.buffer.len() < 4 + declared {
                break;
            }
            let payload = self.buffer[4..4 + declared].to_vec();
            self.buffer.drain(..4 + declared);
            frames.push(payload);
        }
        Ok(frames)
    }
}

/// JSON/frame codec error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerCodecError {
    Frame(FrameError),
    Json(String),
}

impl fmt::Display for WorkerCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Frame(error) => write!(f, "{error}"),
            Self::Json(detail) => write!(f, "worker JSON error: {detail}"),
        }
    }
}

impl std::error::Error for WorkerCodecError {}

impl From<FrameError> for WorkerCodecError {
    fn from(error: FrameError) -> Self {
        Self::Frame(error)
    }
}

/// Encode a message as JSON inside a length-prefixed frame.
pub fn encode_message<T: Serialize>(message: &T) -> Result<Vec<u8>, WorkerCodecError> {
    let payload =
        serde_json::to_vec(message).map_err(|error| WorkerCodecError::Json(error.to_string()))?;
    encode_frame(&payload).map_err(WorkerCodecError::from)
}

/// Decode a message from one frame's payload (without the 4-byte prefix).
pub fn decode_message<T: DeserializeOwned>(payload: &[u8]) -> Result<T, WorkerCodecError> {
    serde_json::from_slice(payload).map_err(|error| WorkerCodecError::Json(error.to_string()))
}

/// Request sent to the UIA worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerRequest {
    ReadTree {
        request_id: u64,
        generation: u64,
        target: LookTarget,
        limits: TreeLimits,
    },
    Call {
        request_id: u64,
        generation: u64,
        call: UiaCall,
    },
    Cancel {
        request_id: u64,
    },
    Ping {
        request_id: u64,
        generation: u64,
    },
}

impl WorkerRequest {
    pub fn request_id(&self) -> u64 {
        match self {
            Self::ReadTree { request_id, .. }
            | Self::Call { request_id, .. }
            | Self::Cancel { request_id }
            | Self::Ping { request_id, .. } => *request_id,
        }
    }

    pub fn generation(&self) -> Option<u64> {
        match self {
            Self::ReadTree { generation, .. }
            | Self::Call { generation, .. }
            | Self::Ping { generation, .. } => Some(*generation),
            Self::Cancel { .. } => None,
        }
    }
}

/// Response from the UIA worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerResponse {
    Look {
        request_id: u64,
        generation: u64,
        look: RawLook,
    },
    CallResult {
        request_id: u64,
        generation: u64,
        response: UiaCallResponse,
    },
    Cancelled {
        request_id: u64,
    },
    Error {
        request_id: u64,
        generation: u64,
        detail: String,
    },
    Pong {
        request_id: u64,
        generation: u64,
    },
}

impl WorkerResponse {
    pub fn request_id(&self) -> u64 {
        match self {
            Self::Look { request_id, .. }
            | Self::CallResult { request_id, .. }
            | Self::Cancelled { request_id }
            | Self::Error { request_id, .. }
            | Self::Pong { request_id, .. } => *request_id,
        }
    }

    pub fn generation(&self) -> Option<u64> {
        match self {
            Self::Look { generation, .. }
            | Self::CallResult { generation, .. }
            | Self::Error { generation, .. }
            | Self::Pong { generation, .. } => Some(*generation),
            Self::Cancelled { .. } => None,
        }
    }
}

/// Request kind tracked while pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingKind {
    ReadTree,
    Call,
    Ping,
}

/// A request accepted into the pending table.
#[derive(Debug, Clone, PartialEq)]
pub struct StartedRequest {
    pub request: WorkerRequest,
    pub request_id: u64,
    pub generation: u64,
    pub deadline_ms: u64,
}

/// Protocol state-machine error while starting a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerProtocolError {
    TooManyPending { max: usize },
}

impl fmt::Display for WorkerProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyPending { max } => {
                write!(f, "too many pending UIA worker requests (max {max})")
            }
        }
    }
}

impl std::error::Error for WorkerProtocolError {}

/// Why a request id is no longer pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Termination {
    Cancelled,
    Expired,
    Restarted,
}

/// A validated worker response.
#[derive(Debug, Clone, PartialEq)]
pub enum AcceptedResponse {
    Look {
        request_id: u64,
        generation: u64,
        look: RawLook,
    },
    CallResult {
        request_id: u64,
        generation: u64,
        response: UiaCallResponse,
    },
    WorkerError {
        request_id: u64,
        detail: String,
    },
    Cancelled {
        request_id: u64,
    },
    Pong {
        request_id: u64,
        generation: u64,
    },
}

impl AcceptedResponse {
    pub fn request_id(&self) -> u64 {
        match self {
            Self::Look { request_id, .. }
            | Self::CallResult { request_id, .. }
            | Self::WorkerError { request_id, .. }
            | Self::Cancelled { request_id }
            | Self::Pong { request_id, .. } => *request_id,
        }
    }
}

/// Error accepting a worker response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerResponseError {
    StaleGeneration {
        expected: u64,
        actual: u64,
    },
    StaleRequestGeneration {
        request_id: u64,
        expected: u64,
        actual: u64,
    },
    UnknownRequest(u64),
    Cancelled(u64),
    DeadlineExceeded {
        request_id: u64,
        deadline_ms: u64,
        now_ms: u64,
    },
    KindMismatch {
        request_id: u64,
        expected: PendingKind,
        response: &'static str,
    },
    InvalidResponse(String),
}

impl fmt::Display for WorkerResponseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleGeneration { expected, actual } => {
                write!(f, "worker response generation mismatch (expected {expected}, got {actual})")
            }
            Self::StaleRequestGeneration { request_id, expected, actual } => write!(
                f,
                "request {request_id} generation mismatch (expected {expected}, got {actual})"
            ),
            Self::UnknownRequest(request_id) => {
                write!(f, "response for unknown request {request_id}")
            }
            Self::Cancelled(request_id) => write!(f, "request {request_id} was cancelled"),
            Self::DeadlineExceeded {
                request_id,
                deadline_ms,
                now_ms,
            } => write!(f, "request {request_id} deadline {deadline_ms} passed at {now_ms}"),
            Self::KindMismatch { request_id, expected, response } => write!(
                f,
                "response {response} does not match pending {expected:?} for request {request_id}"
            ),
            Self::InvalidResponse(detail) => write!(f, "invalid worker response: {detail}"),
        }
    }
}

impl std::error::Error for WorkerResponseError {}

#[derive(Debug, Clone)]
struct PendingRequest {
    kind: PendingKind,
    generation: u64,
    deadline_ms: u64,
}

/// Outcome of a worker restart.
#[derive(Debug, Clone, PartialEq)]
pub struct RestartOutcome {
    pub generation: u64,
    pub cancels: Vec<WorkerRequest>,
}

/// Pure request lifecycle state for the UIA worker.
#[derive(Debug, Clone)]
pub struct WorkerProtocol {
    generation: u64,
    next_request_id: u64,
    pending: HashMap<u64, PendingRequest>,
    terminated: HashMap<u64, Termination>,
    max_pending: usize,
    timeout_ms: u64,
}

impl Default for WorkerProtocol {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerProtocol {
    pub fn new() -> Self {
        Self::with_limits(MAX_PENDING_REQUESTS, DEFAULT_WORKER_TIMEOUT_MS)
    }

    pub fn with_limits(max_pending: usize, timeout_ms: u64) -> Self {
        Self {
            generation: 1,
            next_request_id: 1,
            pending: HashMap::new(),
            terminated: HashMap::new(),
            max_pending: max_pending.max(1),
            timeout_ms: timeout_ms.max(1),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn pending_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.pending.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub fn request_deadline(&self, request_id: u64) -> Option<u64> {
        self.pending
            .get(&request_id)
            .map(|pending| pending.deadline_ms)
    }

    pub fn is_pending(&self, request_id: u64) -> bool {
        self.pending.contains_key(&request_id)
    }

    pub fn termination(&self, request_id: u64) -> Option<&'static str> {
        self.terminated
            .get(&request_id)
            .map(|termination| match termination {
                Termination::Cancelled => "cancelled",
                Termination::Expired => "expired",
                Termination::Restarted => "restarted",
            })
    }

    fn allocate(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        id
    }

    fn remember_terminated(&mut self, request_id: u64, termination: Termination) {
        if self.terminated.len() >= MAX_TERMINATED_IDS {
            self.terminated.clear();
        }
        self.terminated.insert(request_id, termination);
    }

    fn check_capacity(&self) -> Result<(), WorkerProtocolError> {
        if self.pending.len() >= self.max_pending {
            return Err(WorkerProtocolError::TooManyPending { max: self.max_pending });
        }
        Ok(())
    }

    pub fn begin_read_tree(
        &mut self,
        target: LookTarget,
        limits: TreeLimits,
        now_ms: u64,
    ) -> Result<StartedRequest, WorkerProtocolError> {
        self.check_capacity()?;
        let request_id = self.allocate();
        let generation = self.generation;
        let deadline_ms = now_ms.saturating_add(self.timeout_ms);
        self.pending.insert(
            request_id,
            PendingRequest {
                kind: PendingKind::ReadTree,
                generation,
                deadline_ms,
            },
        );
        Ok(StartedRequest {
            request: WorkerRequest::ReadTree {
                request_id,
                generation,
                target,
                limits,
            },
            request_id,
            generation,
            deadline_ms,
        })
    }

    pub fn begin_call(
        &mut self,
        call: UiaCall,
        now_ms: u64,
    ) -> Result<StartedRequest, WorkerProtocolError> {
        self.check_capacity()?;
        let request_id = self.allocate();
        let generation = self.generation;
        let deadline_ms = now_ms.saturating_add(self.timeout_ms);
        self.pending.insert(
            request_id,
            PendingRequest {
                kind: PendingKind::Call,
                generation,
                deadline_ms,
            },
        );
        Ok(StartedRequest {
            request: WorkerRequest::Call { request_id, generation, call },
            request_id,
            generation,
            deadline_ms,
        })
    }

    pub fn begin_ping(&mut self, now_ms: u64) -> Result<StartedRequest, WorkerProtocolError> {
        self.check_capacity()?;
        let request_id = self.allocate();
        let generation = self.generation;
        let deadline_ms = now_ms.saturating_add(self.timeout_ms);
        self.pending.insert(
            request_id,
            PendingRequest {
                kind: PendingKind::Ping,
                generation,
                deadline_ms,
            },
        );
        Ok(StartedRequest {
            request: WorkerRequest::Ping { request_id, generation },
            request_id,
            generation,
            deadline_ms,
        })
    }

    /// Cancel a pending request. Returns the cancel notification to send, if
    /// it was pending.
    pub fn cancel(&mut self, request_id: u64) -> Option<WorkerRequest> {
        let was_pending = self.pending.remove(&request_id).is_some();
        self.remember_terminated(request_id, Termination::Cancelled);
        if was_pending {
            Some(WorkerRequest::Cancel { request_id })
        } else {
            None
        }
    }

    /// Expire every pending request whose deadline is at or before `now_ms`.
    /// Returns deterministic cancel notifications to forward to the worker.
    pub fn expire(&mut self, now_ms: u64) -> Vec<WorkerRequest> {
        let mut expired: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, pending)| now_ms >= pending.deadline_ms)
            .map(|(request_id, _)| *request_id)
            .collect();
        expired.sort_unstable();
        let mut cancels = Vec::with_capacity(expired.len());
        for request_id in expired {
            self.pending.remove(&request_id);
            self.remember_terminated(request_id, Termination::Expired);
            cancels.push(WorkerRequest::Cancel { request_id });
        }
        cancels
    }

    /// A timeout reported by the transport for a request that is still
    /// pending: cancel it and remember it expired.
    pub fn mark_timed_out(&mut self, request_id: u64) -> Option<WorkerRequest> {
        let was_pending = self.pending.remove(&request_id).is_some();
        self.remember_terminated(request_id, Termination::Expired);
        if was_pending {
            Some(WorkerRequest::Cancel { request_id })
        } else {
            None
        }
    }

    /// Restart the worker: advance the generation and invalidate every
    /// pending request, returning cancels for the old requests.
    pub fn restart(&mut self) -> RestartOutcome {
        let mut ids = self.pending_ids();
        self.generation = self.generation.saturating_add(1);
        let mut cancels = Vec::with_capacity(ids.len());
        for request_id in ids.drain(..) {
            self.pending.remove(&request_id);
            self.remember_terminated(request_id, Termination::Restarted);
            cancels.push(WorkerRequest::Cancel { request_id });
        }
        RestartOutcome {
            generation: self.generation,
            cancels,
        }
    }

    /// Validate and consume a worker response.
    pub fn accept_response(
        &mut self,
        response: WorkerResponse,
        now_ms: u64,
    ) -> Result<AcceptedResponse, WorkerResponseError> {
        let request_id = response.request_id();
        if let Some(generation) = response.generation() {
            if generation != self.generation {
                return Err(WorkerResponseError::StaleGeneration {
                    expected: self.generation,
                    actual: generation,
                });
            }
        }

        if let Some(pending) = self.pending.get(&request_id).cloned() {
            if let Some(generation) = response.generation() {
                if generation != pending.generation {
                    return Err(WorkerResponseError::StaleRequestGeneration {
                        request_id,
                        expected: pending.generation,
                        actual: generation,
                    });
                }
            }
            if now_ms >= pending.deadline_ms {
                self.pending.remove(&request_id);
                self.remember_terminated(request_id, Termination::Expired);
                return Err(WorkerResponseError::DeadlineExceeded {
                    request_id,
                    deadline_ms: pending.deadline_ms,
                    now_ms,
                });
            }
            return match response {
                WorkerResponse::Look { generation, look, .. } => {
                    if pending.kind != PendingKind::ReadTree {
                        return Err(WorkerResponseError::KindMismatch {
                            request_id,
                            expected: pending.kind,
                            response: "look",
                        });
                    }
                    self.pending.remove(&request_id);
                    Ok(AcceptedResponse::Look { request_id, generation, look })
                }
                WorkerResponse::CallResult { generation, response, .. } => {
                    if pending.kind != PendingKind::Call {
                        return Err(WorkerResponseError::KindMismatch {
                            request_id,
                            expected: pending.kind,
                            response: "call_result",
                        });
                    }
                    self.pending.remove(&request_id);
                    Ok(AcceptedResponse::CallResult {
                        request_id,
                        generation,
                        response,
                    })
                }
                WorkerResponse::Pong { generation, .. } => {
                    if pending.kind != PendingKind::Ping {
                        return Err(WorkerResponseError::KindMismatch {
                            request_id,
                            expected: pending.kind,
                            response: "pong",
                        });
                    }
                    self.pending.remove(&request_id);
                    Ok(AcceptedResponse::Pong { request_id, generation })
                }
                WorkerResponse::Error { detail, .. } => {
                    self.pending.remove(&request_id);
                    Ok(AcceptedResponse::WorkerError { request_id, detail })
                }
                WorkerResponse::Cancelled { .. } => {
                    self.pending.remove(&request_id);
                    self.remember_terminated(request_id, Termination::Cancelled);
                    Ok(AcceptedResponse::Cancelled { request_id })
                }
            };
        }

        if let Some(termination) = self.terminated.get(&request_id).copied() {
            return match termination {
                Termination::Expired => Err(WorkerResponseError::DeadlineExceeded {
                    request_id,
                    deadline_ms: 0,
                    now_ms,
                }),
                Termination::Cancelled | Termination::Restarted => {
                    if matches!(response, WorkerResponse::Cancelled { .. }) {
                        Ok(AcceptedResponse::Cancelled { request_id })
                    } else {
                        Err(WorkerResponseError::Cancelled(request_id))
                    }
                }
            };
        }
        Err(WorkerResponseError::UnknownRequest(request_id))
    }
}

/// Transport used by [`WorkerClient`]. In production this exchanges framed
/// JSON with the out-of-process UIA worker; tests script it.
pub trait WorkerTransport: Send + Sync {
    /// Send one request frame and wait up to `timeout_ms` for its response.
    /// `Ok(None)` means the wait elapsed before a frame arrived.
    fn round_trip(
        &self,
        request: &WorkerRequest,
        timeout_ms: u64,
    ) -> Result<Option<WorkerResponse>, UiaBackendError>;

    /// Best-effort fire-and-forget notification (usually `Cancel`).
    fn notify(&self, _request: &WorkerRequest) -> Result<(), UiaBackendError> {
        Ok(())
    }
}

type Clock = Box<dyn Fn() -> u64 + Send + Sync>;

/// Client side of the UIA worker; implements [`UiaBackend`].
pub struct WorkerClient {
    protocol: Mutex<WorkerProtocol>,
    transport: Arc<dyn WorkerTransport>,
    clock: Clock,
}

impl WorkerClient {
    pub fn new(transport: Arc<dyn WorkerTransport>) -> Self {
        Self::with_clock(transport, Box::new(now_unix_ms))
    }

    pub fn with_clock(transport: Arc<dyn WorkerTransport>, clock: Clock) -> Self {
        Self {
            protocol: Mutex::new(WorkerProtocol::new()),
            transport,
            clock,
        }
    }

    pub fn with_protocol(
        transport: Arc<dyn WorkerTransport>,
        protocol: WorkerProtocol,
        clock: Clock,
    ) -> Self {
        Self {
            protocol: Mutex::new(protocol),
            transport,
            clock,
        }
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    fn lock_protocol(&self) -> Result<std::sync::MutexGuard<'_, WorkerProtocol>, UiaBackendError> {
        self.protocol
            .lock()
            .map_err(|_| UiaBackendError::Protocol("protocol lock poisoned".to_string()))
    }

    pub fn generation(&self) -> Result<u64, UiaBackendError> {
        let protocol = self.lock_protocol()?;
        Ok(protocol.generation())
    }

    pub fn pending_count(&self) -> Result<usize, UiaBackendError> {
        let protocol = self.lock_protocol()?;
        Ok(protocol.pending_count())
    }

    fn notify_one(&self, request: &WorkerRequest) {
        if let Err(error) = self.transport.notify(request) {
            tracing::warn!(
                "[computer] UIA worker notification failed for request {}: {error}",
                request.request_id()
            );
        }
    }

    fn notify_many(&self, requests: Vec<WorkerRequest>) {
        for request in requests {
            self.notify_one(&request);
        }
    }

    /// Expire pending requests whose deadlines have passed, emitting cancels.
    /// Returns the expired request ids.
    pub fn expire_pending(&self) -> Result<Vec<u64>, UiaBackendError> {
        let now = self.now();
        let cancels = {
            let mut protocol = self.lock_protocol()?;
            protocol.expire(now)
        };
        let ids: Vec<u64> = cancels.iter().map(WorkerRequest::request_id).collect();
        self.notify_many(cancels);
        Ok(ids)
    }

    /// Restart the worker: bump the generation and cancel every pending
    /// request. Returns the new generation.
    pub fn restart(&self) -> Result<u64, UiaBackendError> {
        let outcome = {
            let mut protocol = self.lock_protocol()?;
            protocol.restart()
        };
        self.notify_many(outcome.cancels);
        Ok(outcome.generation)
    }

    /// Cancel one request and notify the worker if it was pending.
    pub fn cancel(&self, request_id: u64) -> Result<(), UiaBackendError> {
        let cancel = {
            let mut protocol = self.lock_protocol()?;
            protocol.cancel(request_id)
        };
        if let Some(cancel) = cancel {
            self.notify_one(&cancel);
        }
        Ok(())
    }

    fn finish_round_trip(
        &self,
        request_id: u64,
        round: Result<Option<WorkerResponse>, UiaBackendError>,
    ) -> Result<AcceptedResponse, UiaBackendError> {
        let now = self.now();
        match round {
            Ok(Some(response)) => {
                let accepted = {
                    let mut protocol = self.lock_protocol()?;
                    protocol.accept_response(response, now)
                };
                match accepted {
                    Ok(accepted) => Ok(accepted),
                    Err(error) => {
                        // A response that could not be accepted (wrong
                        // generation, protocol mismatch, ...) leaves the
                        // request unresolved; terminate it so it cannot
                        // linger pending forever.
                        let cancel = {
                            let mut protocol = self.lock_protocol()?;
                            protocol.cancel(request_id)
                        };
                        if let Some(cancel) = cancel {
                            self.notify_one(&cancel);
                        }
                        Err(match error {
                            WorkerResponseError::StaleGeneration { expected, actual } => {
                                UiaBackendError::WorkerGeneration { expected, actual }
                            }
                            WorkerResponseError::StaleRequestGeneration {
                                expected, actual, ..
                            } => UiaBackendError::WorkerGeneration { expected, actual },
                            WorkerResponseError::UnknownRequest(id) => {
                                UiaBackendError::Protocol(format!(
                                    "response for unknown request {id}"
                                ))
                            }
                            WorkerResponseError::Cancelled(_) => UiaBackendError::Cancelled,
                            WorkerResponseError::DeadlineExceeded { .. } => {
                                UiaBackendError::Timeout
                            }
                            WorkerResponseError::KindMismatch {
                                request_id: id,
                                expected,
                                response,
                            } => UiaBackendError::Protocol(format!(
                                "kind mismatch for request {id}: expected {expected:?}, got {response}"
                            )),
                            WorkerResponseError::InvalidResponse(detail) => {
                                UiaBackendError::Protocol(detail)
                            }
                        })
                    }
                }
            }
            Ok(None) => {
                let cancel = {
                    let mut protocol = self.lock_protocol()?;
                    protocol.mark_timed_out(request_id)
                };
                if let Some(cancel) = cancel {
                    self.notify_one(&cancel);
                }
                Err(UiaBackendError::Timeout)
            }
            Err(error) => {
                let cancel = {
                    let mut protocol = self.lock_protocol()?;
                    protocol.cancel(request_id)
                };
                if let Some(cancel) = cancel {
                    self.notify_one(&cancel);
                }
                Err(error)
            }
        }
    }

    /// Ping the worker; verifies a bounded round trip without touching UI.
    pub fn ping(&self) -> Result<(), UiaBackendError> {
        let now = self.now();
        let (started, expired) = {
            let mut protocol = self.lock_protocol()?;
            let expired = protocol.expire(now);
            let started = protocol.begin_ping(now).map_err(map_protocol_error)?;
            (started, expired)
        };
        self.notify_many(expired);
        let timeout = started.deadline_ms.saturating_sub(now).max(1);
        let round = self.transport.round_trip(&started.request, timeout);
        match self.finish_round_trip(started.request_id, round)? {
            AcceptedResponse::Pong { .. } => Ok(()),
            AcceptedResponse::WorkerError { detail, .. } => Err(UiaBackendError::Provider(detail)),
            AcceptedResponse::Cancelled { .. } => Err(UiaBackendError::Cancelled),
            other => Err(UiaBackendError::Protocol(format!("unexpected ping response: {other:?}"))),
        }
    }

    fn start_request(
        &self,
        generation: u64,
        begin: impl FnOnce(&mut WorkerProtocol, u64) -> Result<StartedRequest, WorkerProtocolError>,
    ) -> Result<StartedRequest, UiaBackendError> {
        let now = self.now();
        let (started, expired) = {
            let mut protocol = self.lock_protocol()?;
            if protocol.generation() != generation {
                return Err(UiaBackendError::WorkerGeneration {
                    expected: generation,
                    actual: protocol.generation(),
                });
            }
            let expired = protocol.expire(now);
            let started = begin(&mut protocol, now).map_err(map_protocol_error)?;
            (started, expired)
        };
        self.notify_many(expired);
        Ok(started)
    }

    fn run_request(
        &self,
        started: StartedRequest,
        now: u64,
    ) -> Result<AcceptedResponse, UiaBackendError> {
        let timeout = started.deadline_ms.saturating_sub(now).max(1);
        let round = self.transport.round_trip(&started.request, timeout);
        self.finish_round_trip(started.request_id, round)
    }
}

fn map_protocol_error(error: WorkerProtocolError) -> UiaBackendError {
    match error {
        WorkerProtocolError::TooManyPending { max } => {
            UiaBackendError::Unavailable(format!("too many pending requests (max {max})"))
        }
    }
}

impl UiaBackend for WorkerClient {
    fn read_look(
        &self,
        target: &LookTarget,
        limits: TreeLimits,
        generation: u64,
    ) -> Result<RawLook, UiaBackendError> {
        let now = self.now();
        let target = target.clone();
        let started = self.start_request(generation, |protocol, now| {
            protocol.begin_read_tree(target, limits, now)
        })?;
        match self.run_request(started, now)? {
            AcceptedResponse::Look {
                generation: response_generation,
                look,
                ..
            } => {
                if look.worker_generation != response_generation {
                    return Err(UiaBackendError::Protocol(format!(
                        "look generation {} does not match response generation {}",
                        look.worker_generation, response_generation
                    )));
                }
                Ok(look)
            }
            AcceptedResponse::WorkerError { detail, .. } => Err(UiaBackendError::Provider(detail)),
            AcceptedResponse::Cancelled { .. } => Err(UiaBackendError::Cancelled),
            other => Err(UiaBackendError::Protocol(format!("unexpected look response: {other:?}"))),
        }
    }

    fn call(&self, generation: u64, call: &UiaCall) -> Result<UiaCallResponse, UiaBackendError> {
        let now = self.now();
        let call = call.clone();
        let started =
            self.start_request(generation, |protocol, now| protocol.begin_call(call, now))?;
        match self.run_request(started, now)? {
            AcceptedResponse::CallResult { response, .. } => Ok(response),
            AcceptedResponse::WorkerError { detail, .. } => Err(UiaBackendError::Provider(detail)),
            AcceptedResponse::Cancelled { .. } => Err(UiaBackendError::Cancelled),
            other => Err(UiaBackendError::Protocol(format!("unexpected call response: {other:?}"))),
        }
    }

    fn backend_name(&self) -> &'static str {
        "uia-worker"
    }
}

/// One live out-of-process UIA worker, addressed by framed JSON bytes.
pub trait WorkerProcess: Send + Sync {
    /// Write one complete frame (4-byte length prefix plus JSON payload).
    fn send_frame(&self, frame: &[u8]) -> Result<(), String>;

    /// Wait up to `timeout` for one response payload (prefix already stripped).
    /// `Ok(None)` means the wait elapsed before a frame arrived.
    fn recv_frame(&self, timeout: Duration) -> Result<Option<Vec<u8>>, String>;

    /// Whether the worker process is still running.
    fn is_alive(&self) -> bool;

    /// Kill and reap the worker process. Must be idempotent.
    fn terminate(&self);
}

/// Starts fresh UIA worker processes on demand.
pub trait WorkerProcessLauncher: Send + Sync {
    fn launch(&self) -> Result<Arc<dyn WorkerProcess>, String>;

    /// Short description used in error messages.
    fn describe(&self) -> String;
}

/// Launches the `syscity-uia-worker` executable via stdin/stdout pipes.
pub struct CommandWorkerLauncher {
    program: PathBuf,
    args: Vec<OsString>,
}

impl CommandWorkerLauncher {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
        }
    }

    pub fn with_args(mut self, args: Vec<OsString>) -> Self {
        self.args = args;
        self
    }
}

impl WorkerProcessLauncher for CommandWorkerLauncher {
    fn launch(&self) -> Result<Arc<dyn WorkerProcess>, String> {
        let process = ChildWorkerProcess::spawn(&self.program, &self.args, &self.describe())?;
        Ok(Arc::new(process))
    }

    fn describe(&self) -> String {
        format!("UIA worker executable {}", self.program.display())
    }
}

/// Locate the `syscity-uia-worker` executable.
///
/// An explicit override wins. Otherwise the worker is looked for next to the
/// running executable, and, when that executable lives in Cargo's `deps`
/// directory (integration tests), in its parent target directory. When no
/// candidate exists the primary sibling path is returned so the spawn error
/// names where the worker was expected.
pub fn resolve_worker_program(
    override_program: Option<&Path>,
    current_exe: Option<&Path>,
) -> PathBuf {
    const WORKER_NAME: &str = "syscity-uia-worker.exe";
    if let Some(program) = override_program {
        return program.to_path_buf();
    }
    let Some(exe_dir) = current_exe.and_then(Path::parent) else {
        return PathBuf::from(WORKER_NAME);
    };
    let primary = exe_dir.join(WORKER_NAME);
    if primary.exists() {
        return primary;
    }
    if exe_dir.file_name().is_some_and(|name| name == "deps") {
        if let Some(target_dir) = exe_dir.parent() {
            let sibling = target_dir.join(WORKER_NAME);
            if sibling.exists() {
                return sibling;
            }
        }
    }
    primary
}

/// A spawned `syscity-uia-worker` child with a background stdout reader.
struct ChildWorkerProcess {
    child: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    responses: Mutex<mpsc::Receiver<Result<Vec<u8>, String>>>,
    terminated: AtomicBool,
}

impl ChildWorkerProcess {
    fn spawn(program: &Path, args: &[OsString], describe: &str) -> Result<Self, String> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("failed to start {describe}: {error}"))?;
        let Some(stdin) = child.stdin.take() else {
            terminate_child(&mut child);
            return Err(format!("{describe} did not expose a stdin pipe"));
        };
        let Some(mut stdout) = child.stdout.take() else {
            terminate_child(&mut child);
            return Err(format!("{describe} did not expose a stdout pipe"));
        };
        let (sender, receiver) = mpsc::channel();
        let reader = thread::Builder::new()
            .name("uia-worker-stdout".to_string())
            .spawn(move || {
                let mut decoder = FrameDecoder::new();
                let mut buffer = [0u8; 8192];
                loop {
                    match stdout.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => match decoder.push(&buffer[..read]) {
                            Ok(frames) => {
                                for payload in frames {
                                    if sender.send(Ok(payload)).is_err() {
                                        return;
                                    }
                                }
                            }
                            Err(error) => {
                                tracing::warn!(
                                    "[computer] UIA worker emitted an invalid frame: {error}"
                                );
                                if sender
                                    .send(Err(format!(
                                        "UIA worker emitted an invalid frame: {error}"
                                    )))
                                    .is_err()
                                {
                                    tracing::debug!(
                                        "[computer] dropped UIA worker frame error: receiver gone"
                                    );
                                }
                                return;
                            }
                        },
                        Err(error) => {
                            tracing::warn!("[computer] failed reading UIA worker stdout: {error}");
                            if sender
                                .send(Err(format!("failed reading UIA worker stdout: {error}")))
                                .is_err()
                            {
                                tracing::debug!(
                                    "[computer] dropped UIA worker read error: receiver gone"
                                );
                            }
                            return;
                        }
                    }
                }
            })
            .map_err(|error| {
                terminate_child(&mut child);
                format!("failed to start UIA worker stdout reader: {error}")
            })?;
        // The reader exits on EOF once the child closes stdout; detach it.
        drop(reader);
        Ok(Self {
            child: Mutex::new(child),
            stdin: Mutex::new(Some(stdin)),
            responses: Mutex::new(receiver),
            terminated: AtomicBool::new(false),
        })
    }
}

impl WorkerProcess for ChildWorkerProcess {
    fn send_frame(&self, frame: &[u8]) -> Result<(), String> {
        let mut guard = match self.stdin.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::warn!("[computer] UIA worker stdin lock poisoned");
                poisoned.into_inner()
            }
        };
        let Some(stdin) = guard.as_mut() else {
            return Err("UIA worker stdin is closed".to_string());
        };
        stdin
            .write_all(frame)
            .and_then(|()| stdin.flush())
            .map_err(|error| format!("failed writing to UIA worker stdin: {error}"))
    }

    fn recv_frame(&self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        let receiver = match self.responses.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::warn!("[computer] UIA worker response lock poisoned");
                poisoned.into_inner()
            }
        };
        match receiver.recv_timeout(timeout) {
            Ok(item) => item.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("UIA worker process closed stdout".to_string())
            }
        }
    }

    fn is_alive(&self) -> bool {
        if self.terminated.load(Ordering::SeqCst) {
            return false;
        }
        let mut guard = match self.child.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::warn!("[computer] UIA worker child lock poisoned");
                poisoned.into_inner()
            }
        };
        match guard.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => false,
            Err(error) => {
                tracing::warn!("[computer] failed to inspect UIA worker process: {error}");
                false
            }
        }
    }

    fn terminate(&self) {
        if self.terminated.swap(true, Ordering::SeqCst) {
            return;
        }
        match self.stdin.lock() {
            Ok(mut stdin) => {
                drop(stdin.take());
            }
            Err(poisoned) => {
                tracing::warn!("[computer] UIA worker stdin lock poisoned during shutdown");
                drop(poisoned.into_inner().take());
            }
        }
        let mut guard = match self.child.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::warn!("[computer] UIA worker child lock poisoned during shutdown");
                poisoned.into_inner()
            }
        };
        terminate_child(&mut guard);
    }
}

/// Best-effort kill and reap for a worker child; failures are logged, never
/// silently dropped.
fn terminate_child(child: &mut Child) {
    match child.try_wait() {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(error) => {
            tracing::warn!("[computer] failed to inspect UIA worker process: {error}");
        }
    }
    if let Err(error) = child.kill() {
        tracing::warn!("[computer] failed to kill UIA worker process: {error}");
    }
    if let Err(error) = child.wait() {
        tracing::warn!("[computer] failed to reap UIA worker process: {error}");
    }
}

/// Out-of-process UIA transport. One worker process is kept alive across
/// requests and replaced after a timeout, crash, or protocol violation.
pub struct ProcessUiaTransport {
    launcher: Arc<dyn WorkerProcessLauncher>,
    timeout_ms: u64,
    round_trip_lock: Mutex<()>,
    slot: Mutex<Option<Arc<dyn WorkerProcess>>>,
}

impl ProcessUiaTransport {
    pub fn with_command(program: impl Into<PathBuf>, timeout_ms: u64) -> Self {
        let launcher: Arc<dyn WorkerProcessLauncher> =
            Arc::new(CommandWorkerLauncher::new(program));
        Self::with_launcher(launcher, timeout_ms)
    }

    pub fn with_launcher(launcher: Arc<dyn WorkerProcessLauncher>, timeout_ms: u64) -> Self {
        Self {
            launcher,
            timeout_ms,
            round_trip_lock: Mutex::new(()),
            slot: Mutex::new(None),
        }
    }

    pub fn has_worker(&self) -> bool {
        let slot = match self.slot.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::warn!("[computer] UIA transport slot lock poisoned");
                poisoned.into_inner()
            }
        };
        slot.as_ref().is_some_and(|process| process.is_alive())
    }

    /// Terminate any live worker; the next round trip launches a fresh one.
    pub fn shutdown(&self) {
        self.discard_worker();
    }

    fn discard_worker(&self) {
        let process = {
            let mut slot = match self.slot.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    tracing::warn!("[computer] UIA transport slot lock poisoned");
                    poisoned.into_inner()
                }
            };
            slot.take()
        };
        if let Some(process) = process {
            process.terminate();
        }
    }

    /// Return a live worker, launching a replacement when the old one exited.
    fn ensure_worker(&self) -> Result<Arc<dyn WorkerProcess>, UiaBackendError> {
        let mut slot = match self.slot.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::warn!("[computer] UIA transport slot lock poisoned");
                poisoned.into_inner()
            }
        };
        if let Some(existing) = slot.as_ref() {
            if existing.is_alive() {
                return Ok(Arc::clone(existing));
            }
            tracing::warn!("[computer] UIA worker process exited; restarting it");
            if let Some(dead) = slot.take() {
                dead.terminate();
            }
        }
        let launched = self.launcher.launch().map_err(|detail| {
            UiaBackendError::Unavailable(format!("{}: {detail}", self.launcher.describe()))
        })?;
        *slot = Some(Arc::clone(&launched));
        Ok(launched)
    }
}

impl WorkerTransport for ProcessUiaTransport {
    fn round_trip(
        &self,
        request: &WorkerRequest,
        timeout_ms: u64,
    ) -> Result<Option<WorkerResponse>, UiaBackendError> {
        let _serial = self.round_trip_lock.lock().map_err(|_| {
            UiaBackendError::Protocol("UIA transport round-trip lock poisoned".to_string())
        })?;
        let timeout = Duration::from_millis(timeout_ms.max(1).min(self.timeout_ms.max(1)));
        let process = self.ensure_worker()?;
        let frame = encode_message(request)
            .map_err(|error| UiaBackendError::Protocol(format!("encode request: {error}")))?;
        if let Err(detail) = process.send_frame(&frame) {
            self.discard_worker();
            return Err(UiaBackendError::Unavailable(detail));
        }
        let deadline = Instant::now() + timeout;
        let now = Instant::now();
        if now >= deadline {
            self.discard_worker();
            return Err(UiaBackendError::Timeout);
        }
        let remaining = deadline.saturating_duration_since(now);
        match process.recv_frame(remaining) {
            Ok(Some(payload)) => {
                let decoded: Result<WorkerResponse, _> = decode_message(&payload);
                let response = match decoded {
                    Ok(response) => response,
                    Err(error) => {
                        self.discard_worker();
                        return Err(UiaBackendError::Protocol(format!(
                            "decode worker response: {error}"
                        )));
                    }
                };
                if response.request_id() != request.request_id() {
                    self.discard_worker();
                    return Err(UiaBackendError::Protocol(format!(
                        "response request {} does not match request {}",
                        response.request_id(),
                        request.request_id()
                    )));
                }
                Ok(Some(response))
            }
            Ok(None) => {
                self.discard_worker();
                Err(UiaBackendError::Timeout)
            }
            Err(detail) => {
                self.discard_worker();
                Err(UiaBackendError::Unavailable(detail))
            }
        }
    }

    fn notify(&self, request: &WorkerRequest) -> Result<(), UiaBackendError> {
        if !matches!(request, WorkerRequest::Cancel { .. }) {
            return Ok(());
        }
        let process = {
            let slot = match self.slot.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    tracing::warn!("[computer] UIA transport slot lock poisoned");
                    poisoned.into_inner()
                }
            };
            match slot.as_ref() {
                Some(process) if process.is_alive() => Arc::clone(process),
                _ => return Ok(()),
            }
        };
        let frame = encode_message(request)
            .map_err(|error| UiaBackendError::Protocol(format!("encode cancel: {error}")))?;
        process
            .send_frame(&frame)
            .map_err(UiaBackendError::Unavailable)
    }
}

impl Drop for ProcessUiaTransport {
    fn drop(&mut self) {
        self.discard_worker();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform_windows::root::WindowIdentity;
    use crate::platform_windows::uia::{
        LookStore, RawUiaNode, UiaAction, UiaCallOp, UiaEngine, UiaError, UiaPatternKind,
    };
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PID: u32 = 7331;
    const GEN: u64 = 5;
    const HWND: u64 = 0xbeef;

    fn target() -> LookTarget {
        LookTarget::new(WindowIdentity::new(HWND, PID, GEN))
    }

    fn sample_raw(worker_generation: u64) -> RawLook {
        let mut root = RawUiaNode::leaf(PID, GEN, "ControlType.Window");
        root.hwnd = Some(HWND);
        root.name = Some("Worker Window".to_string());
        let mut save = RawUiaNode::leaf(PID, GEN, "ControlType.Button");
        save.name = Some("Save".to_string());
        save.patterns = vec![UiaPatternKind::Invoke];
        root.children = vec![save];
        RawLook {
            worker_generation,
            look_id: None,
            roots: vec![root],
            truncated: false,
            window_title: Some("Worker".to_string()),
        }
    }

    fn sample_call() -> UiaCall {
        UiaCall {
            look_id: "ulook_x".to_string(),
            path: vec![0, 0],
            op: UiaCallOp::Invoke,
        }
    }

    #[derive(Debug, Clone)]
    enum Script {
        Auto,
        Ack,
        Error(String),
        Cancelled,
        Timeout,
        WrongGeneration,
        TransportError(UiaBackendError),
    }

    #[derive(Default)]
    struct ScriptState {
        scripts: VecDeque<Script>,
        requests: Vec<(WorkerRequest, u64)>,
        notifications: Vec<WorkerRequest>,
        default_raw: Option<RawLook>,
    }

    struct ScriptedTransport {
        state: Mutex<ScriptState>,
    }

    impl ScriptedTransport {
        fn new(default_raw: Option<RawLook>) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(ScriptState {
                    default_raw,
                    ..ScriptState::default()
                }),
            })
        }

        fn push(&self, script: Script) {
            if let Ok(mut state) = self.state.lock() {
                state.scripts.push_back(script);
            }
        }

        fn requests(&self) -> Vec<(WorkerRequest, u64)> {
            self.state
                .lock()
                .map(|state| state.requests.clone())
                .unwrap_or_default()
        }

        fn notifications(&self) -> Vec<WorkerRequest> {
            self.state
                .lock()
                .map(|state| state.notifications.clone())
                .unwrap_or_default()
        }

        fn respond(
            state: &mut ScriptState,
            request: &WorkerRequest,
            generation: u64,
            script: Script,
        ) -> Result<Option<WorkerResponse>, UiaBackendError> {
            let payload = match script {
                Script::Auto => match request {
                    WorkerRequest::ReadTree { .. } => {
                        let mut raw = state
                            .default_raw
                            .clone()
                            .unwrap_or_else(|| sample_raw(generation));
                        raw.worker_generation = generation;
                        WorkerResponsePayload::Look(raw)
                    }
                    WorkerRequest::Call { .. } => WorkerResponsePayload::Ack,
                    WorkerRequest::Ping { .. } => WorkerResponsePayload::Pong,
                    WorkerRequest::Cancel { .. } => WorkerResponsePayload::Cancelled,
                },
                Script::Ack => WorkerResponsePayload::Ack,
                Script::Error(detail) => WorkerResponsePayload::Error(detail),
                Script::Cancelled => WorkerResponsePayload::Cancelled,
                Script::Timeout => return Ok(None),
                Script::WrongGeneration => {
                    let payload = match request {
                        WorkerRequest::ReadTree { .. } => {
                            WorkerResponsePayload::Look(sample_raw(generation.saturating_add(1)))
                        }
                        WorkerRequest::Ping { .. } => WorkerResponsePayload::Pong,
                        _ => WorkerResponsePayload::Ack,
                    };
                    return Ok(Some(envelope(request, generation.saturating_add(1), payload)));
                }
                Script::TransportError(error) => return Err(error),
            };
            Ok(Some(envelope(request, generation, payload)))
        }
    }

    enum WorkerResponsePayload {
        Ack,
        Look(RawLook),
        Error(String),
        Cancelled,
        Pong,
    }

    fn envelope(
        request: &WorkerRequest,
        generation: u64,
        payload: WorkerResponsePayload,
    ) -> WorkerResponse {
        let request_id = request.request_id();
        match payload {
            WorkerResponsePayload::Ack => WorkerResponse::CallResult {
                request_id,
                generation,
                response: UiaCallResponse::Ack,
            },
            WorkerResponsePayload::Look(look) => {
                WorkerResponse::Look { request_id, generation, look }
            }
            WorkerResponsePayload::Error(detail) => {
                WorkerResponse::Error { request_id, generation, detail }
            }
            WorkerResponsePayload::Cancelled => WorkerResponse::Cancelled { request_id },
            WorkerResponsePayload::Pong => WorkerResponse::Pong { request_id, generation },
        }
    }

    impl WorkerTransport for ScriptedTransport {
        fn round_trip(
            &self,
            request: &WorkerRequest,
            timeout_ms: u64,
        ) -> Result<Option<WorkerResponse>, UiaBackendError> {
            let mut state = self
                .state
                .lock()
                .map_err(|_| UiaBackendError::Protocol("script lock poisoned".to_string()))?;
            state.requests.push((request.clone(), timeout_ms));
            let script = state.scripts.pop_front().unwrap_or(Script::Auto);
            let generation = request.generation().unwrap_or(1);
            Self::respond(&mut state, request, generation, script)
        }

        fn notify(&self, request: &WorkerRequest) -> Result<(), UiaBackendError> {
            let mut state = self
                .state
                .lock()
                .map_err(|_| UiaBackendError::Protocol("script lock poisoned".to_string()))?;
            state.notifications.push(request.clone());
            Ok(())
        }
    }

    fn test_client() -> (WorkerClient, Arc<ScriptedTransport>, Arc<AtomicU64>) {
        let clock = Arc::new(AtomicU64::new(10_000));
        let transport = ScriptedTransport::new(Some(sample_raw(1)));
        let clock_ref = clock.clone();
        let client = WorkerClient::with_clock(
            transport.clone(),
            Box::new(move || clock_ref.load(Ordering::SeqCst)),
        );
        (client, transport, clock)
    }

    #[test]
    fn frame_round_trip_and_partial_coalesced_decoding() {
        let first = encode_frame(b"hello").expect("frame one");
        let second = encode_frame(b"world!").expect("frame two");
        assert_eq!(decode_frame(&first).expect("decode"), b"hello");
        let mut decoder = FrameDecoder::new();
        let mut all = Vec::new();
        for byte in first.iter().chain(second.iter()) {
            let frames = decoder.push(std::slice::from_ref(byte)).expect("push");
            all.extend(frames);
        }
        assert_eq!(all, vec![b"hello".to_vec(), b"world!".to_vec()]);
        assert_eq!(decoder.buffered_len(), 0);
        let frames = decoder
            .push(&[first.clone(), second.clone()].concat())
            .expect("coalesced");
        assert_eq!(frames.len(), 2);
    }

    #[test]
    fn frame_rejects_oversize_and_reports_incomplete() {
        let mut header = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes().to_vec();
        header.extend_from_slice(b"{}");
        let err = decode_frame(&header).expect_err("too large");
        assert!(matches!(err, FrameError::TooLarge { .. }));
        let mut decoder = FrameDecoder::new();
        let err = decoder.push(&header).expect_err("decoder too large");
        assert!(matches!(err, FrameError::TooLarge { .. }));
        let partial = encode_frame(b"abc").expect("frame");
        let err = decode_frame(&partial[..5]).expect_err("incomplete");
        assert_eq!(err, FrameError::Incomplete { declared: 3, available: 1 });
        let mut decoder = FrameDecoder::new();
        assert!(decoder.push(&partial[..3]).expect("short").is_empty());
        assert_eq!(decoder.buffered_len(), 3);
        let frames = decoder.push(&partial[3..]).expect("rest");
        assert_eq!(frames, vec![b"abc".to_vec()]);
    }

    #[test]
    fn worker_messages_round_trip_through_framed_json() {
        let requests = vec![
            WorkerRequest::ReadTree {
                request_id: 1,
                generation: 2,
                target: target(),
                limits: TreeLimits::default(),
            },
            WorkerRequest::Call {
                request_id: 2,
                generation: 2,
                call: sample_call(),
            },
            WorkerRequest::Cancel { request_id: 2 },
            WorkerRequest::Ping { request_id: 3, generation: 2 },
        ];
        for request in requests {
            let framed = encode_message(&request).expect("encode request");
            let payload = decode_frame(&framed).expect("frame");
            let decoded: WorkerRequest = decode_message(&payload).expect("decode");
            assert_eq!(decoded, request);
        }
        let responses = vec![
            WorkerResponse::Look {
                request_id: 4,
                generation: 2,
                look: sample_raw(2),
            },
            WorkerResponse::CallResult {
                request_id: 5,
                generation: 2,
                response: UiaCallResponse::Ack,
            },
            WorkerResponse::Cancelled { request_id: 6 },
            WorkerResponse::Error {
                request_id: 7,
                generation: 2,
                detail: "boom".to_string(),
            },
            WorkerResponse::Pong { request_id: 8, generation: 2 },
        ];
        for response in responses {
            let framed = encode_message(&response).expect("encode response");
            let payload = decode_frame(&framed).expect("frame");
            let decoded: WorkerResponse = decode_message(&payload).expect("decode");
            assert_eq!(decoded, response);
        }
    }

    #[test]
    fn protocol_tracks_pending_deadline_and_accepts_result() {
        let mut protocol = WorkerProtocol::with_limits(4, 500);
        let started = protocol
            .begin_read_tree(target(), TreeLimits::default(), 1_000)
            .expect("begin");
        assert_eq!(started.request_id, 1);
        assert_eq!(started.generation, 1);
        assert_eq!(started.deadline_ms, 1_500);
        assert_eq!(protocol.pending_ids(), vec![1]);
        assert_eq!(protocol.request_deadline(1), Some(1_500));
        let look = sample_raw(1);
        let accepted = protocol
            .accept_response(
                WorkerResponse::Look {
                    request_id: 1,
                    generation: 1,
                    look: look.clone(),
                },
                1_200,
            )
            .expect("accept");
        assert_eq!(
            accepted,
            AcceptedResponse::Look {
                request_id: 1,
                generation: 1,
                look
            }
        );
        assert_eq!(protocol.pending_count(), 0);
    }

    #[test]
    fn protocol_rejects_stale_generation_unknown_and_kind_mismatch() {
        let mut protocol = WorkerProtocol::with_limits(4, 500);
        let started = protocol
            .begin_call(sample_call(), 1_000)
            .expect("begin call");
        let err = protocol
            .accept_response(
                WorkerResponse::CallResult {
                    request_id: started.request_id,
                    generation: 2,
                    response: UiaCallResponse::Ack,
                },
                1_100,
            )
            .expect_err("stale generation");
        assert_eq!(err, WorkerResponseError::StaleGeneration { expected: 1, actual: 2 });
        let err = protocol
            .accept_response(WorkerResponse::Cancelled { request_id: 99 }, 1_100)
            .expect_err("unknown");
        assert_eq!(err, WorkerResponseError::UnknownRequest(99));
        let err = protocol
            .accept_response(
                WorkerResponse::Pong {
                    request_id: started.request_id,
                    generation: 1,
                },
                1_100,
            )
            .expect_err("pong for call");
        assert!(matches!(
            err,
            WorkerResponseError::KindMismatch {
                expected: PendingKind::Call,
                ..
            }
        ));
        // The mismatched response did not consume the pending request.
        assert!(protocol.is_pending(started.request_id));
        let accepted = protocol
            .accept_response(
                WorkerResponse::Error {
                    request_id: started.request_id,
                    generation: 1,
                    detail: "denied".to_string(),
                },
                1_100,
            )
            .expect("worker error accepted");
        assert_eq!(
            accepted,
            AcceptedResponse::WorkerError {
                request_id: started.request_id,
                detail: "denied".to_string()
            }
        );
        assert_eq!(protocol.pending_count(), 0);
    }

    #[test]
    fn protocol_rejects_response_at_deadline_and_expires_with_cancel() {
        let mut protocol = WorkerProtocol::with_limits(4, 100);
        let first = protocol
            .begin_read_tree(target(), TreeLimits::default(), 1_000)
            .expect("first");
        assert_eq!(first.deadline_ms, 1_100);
        assert!(protocol.expire(1_099).is_empty());
        let cancels = protocol.expire(1_100);
        assert_eq!(cancels, vec![WorkerRequest::Cancel { request_id: first.request_id }]);
        assert_eq!(protocol.pending_count(), 0);
        assert_eq!(protocol.termination(first.request_id), Some("expired"));
        let err = protocol
            .accept_response(
                WorkerResponse::Look {
                    request_id: first.request_id,
                    generation: 1,
                    look: sample_raw(1),
                },
                1_150,
            )
            .expect_err("late result after expiry");
        assert!(matches!(err, WorkerResponseError::DeadlineExceeded { .. }));
        let second = protocol
            .begin_read_tree(target(), TreeLimits::default(), 2_000)
            .expect("second");
        let err = protocol
            .accept_response(
                WorkerResponse::Look {
                    request_id: second.request_id,
                    generation: 1,
                    look: sample_raw(1),
                },
                2_100,
            )
            .expect_err("response exactly at deadline");
        assert!(matches!(err, WorkerResponseError::DeadlineExceeded { .. }));
        assert_eq!(protocol.pending_count(), 0);
    }

    #[test]
    fn protocol_cancel_marks_request_and_refuses_late_result() {
        let mut protocol = WorkerProtocol::with_limits(4, 500);
        let started = protocol.begin_call(sample_call(), 1_000).expect("begin");
        let cancel = protocol.cancel(started.request_id).expect("cancel msg");
        assert_eq!(cancel, WorkerRequest::Cancel { request_id: started.request_id });
        assert_eq!(protocol.pending_count(), 0);
        assert_eq!(protocol.termination(started.request_id), Some("cancelled"));
        let err = protocol
            .accept_response(
                WorkerResponse::CallResult {
                    request_id: started.request_id,
                    generation: 1,
                    response: UiaCallResponse::Ack,
                },
                1_050,
            )
            .expect_err("late result after cancel");
        assert_eq!(err, WorkerResponseError::Cancelled(started.request_id));
        let accepted = protocol
            .accept_response(WorkerResponse::Cancelled { request_id: started.request_id }, 1_050)
            .expect("cancelled acknowledgement");
        assert_eq!(accepted, AcceptedResponse::Cancelled { request_id: started.request_id });
    }

    #[test]
    fn protocol_restart_bumps_generation_and_invalidates_pending() {
        let mut protocol = WorkerProtocol::with_limits(4, 500);
        let first = protocol
            .begin_read_tree(target(), TreeLimits::default(), 1_000)
            .expect("first");
        let second = protocol.begin_call(sample_call(), 1_000).expect("second");
        assert_eq!(protocol.pending_count(), 2);
        let outcome = protocol.restart();
        assert_eq!(outcome.generation, 2);
        assert_eq!(
            outcome.cancels,
            vec![
                WorkerRequest::Cancel { request_id: first.request_id },
                WorkerRequest::Cancel { request_id: second.request_id }
            ]
        );
        assert_eq!(protocol.pending_count(), 0);
        let err = protocol
            .accept_response(
                WorkerResponse::CallResult {
                    request_id: second.request_id,
                    generation: 1,
                    response: UiaCallResponse::Ack,
                },
                1_100,
            )
            .expect_err("stale generation after restart");
        assert_eq!(err, WorkerResponseError::StaleGeneration { expected: 2, actual: 1 });
        let accepted = protocol
            .accept_response(WorkerResponse::Cancelled { request_id: first.request_id }, 1_100)
            .expect("old cancel acknowledged");
        assert_eq!(accepted, AcceptedResponse::Cancelled { request_id: first.request_id });
        let next = protocol
            .begin_call(sample_call(), 1_200)
            .expect("next after restart");
        assert_eq!(next.generation, 2);
        assert_eq!(next.request_id, 3);
    }

    #[test]
    fn protocol_caps_pending_and_tracks_ping() {
        let mut protocol = WorkerProtocol::with_limits(1, 500);
        let ping = protocol.begin_ping(1_000).expect("ping");
        let err = protocol
            .begin_read_tree(target(), TreeLimits::default(), 1_000)
            .expect_err("cap reached");
        assert_eq!(err, WorkerProtocolError::TooManyPending { max: 1 });
        let accepted = protocol
            .accept_response(
                WorkerResponse::Pong {
                    request_id: ping.request_id,
                    generation: 1,
                },
                1_100,
            )
            .expect("pong");
        assert_eq!(
            accepted,
            AcceptedResponse::Pong {
                request_id: ping.request_id,
                generation: 1
            }
        );
        assert_eq!(protocol.pending_count(), 0);
    }

    #[test]
    fn client_read_and_call_and_generation_check() {
        let (client, transport, _clock) = test_client();
        let raw = client
            .read_look(&target(), TreeLimits::default(), 1)
            .expect("read");
        assert_eq!(raw.worker_generation, 1);
        assert_eq!(raw.roots.len(), 1);
        let response = client.call(1, &sample_call()).expect("call");
        assert_eq!(response, UiaCallResponse::Ack);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert!(matches!(
            requests[0].0,
            WorkerRequest::ReadTree {
                request_id: 1,
                generation: 1,
                ..
            }
        ));
        assert_eq!(requests[0].1, DEFAULT_WORKER_TIMEOUT_MS);
        assert!(matches!(
            requests[1].0,
            WorkerRequest::Call {
                request_id: 2,
                generation: 1,
                ..
            }
        ));

        let err = client
            .call(2, &sample_call())
            .expect_err("generation mismatch");
        assert_eq!(err, UiaBackendError::WorkerGeneration { expected: 2, actual: 1 });
        // The mismatched call never reached the transport.
        assert_eq!(transport.requests().len(), 2);
    }

    #[test]
    fn client_maps_worker_error_wrong_generation_and_cancelled() {
        let (client, transport, _clock) = test_client();
        transport.push(Script::Error("element denied".to_string()));
        let err = client.call(1, &sample_call()).expect_err("worker error");
        assert_eq!(err, UiaBackendError::Provider("element denied".into()));

        transport.push(Script::WrongGeneration);
        let err = client
            .call(1, &sample_call())
            .expect_err("wrong generation");
        assert_eq!(err, UiaBackendError::WorkerGeneration { expected: 1, actual: 2 });

        transport.push(Script::Cancelled);
        let err = client.call(1, &sample_call()).expect_err("cancelled");
        assert_eq!(err, UiaBackendError::Cancelled);
        assert_eq!(client.pending_count().expect("pending"), 0);
    }

    #[test]
    fn client_timeout_sends_cancel_and_transport_error_cancels() {
        let (client, transport, _clock) = test_client();
        transport.push(Script::Timeout);
        let err = client.call(1, &sample_call()).expect_err("timeout");
        assert_eq!(err, UiaBackendError::Timeout);
        let notifications = transport.notifications();
        assert_eq!(notifications.len(), 1);
        match &notifications[0] {
            WorkerRequest::Cancel { request_id } => assert_eq!(*request_id, 1),
            other => panic!("expected cancel, got {other:?}"),
        }
        assert_eq!(client.pending_count().expect("pending"), 0);

        transport.push(Script::TransportError(UiaBackendError::Unavailable("pipe closed".into())));
        let err = client.call(1, &sample_call()).expect_err("transport error");
        assert_eq!(err, UiaBackendError::Unavailable("pipe closed".into()));
        assert_eq!(transport.notifications().len(), 2);
        assert_eq!(client.pending_count().expect("pending"), 0);
    }

    #[test]
    fn client_ping_and_restart_cycle() {
        let (client, transport, _clock) = test_client();
        client.ping().expect("ping");
        assert_eq!(transport.requests()[0].0, WorkerRequest::Ping { request_id: 1, generation: 1 });
        let new_generation = client.restart().expect("restart");
        assert_eq!(new_generation, 2);
        let err = client
            .read_look(&target(), TreeLimits::default(), 1)
            .expect_err("old generation rejected");
        assert_eq!(err, UiaBackendError::WorkerGeneration { expected: 1, actual: 2 });
        let raw = client
            .read_look(&target(), TreeLimits::default(), 2)
            .expect("new generation");
        assert_eq!(raw.worker_generation, 2);
        assert_eq!(transport.notifications().len(), 0);
    }

    #[test]
    fn client_expire_pending_sends_cancel() {
        let (client, transport, _clock) = test_client();
        {
            let mut protocol = client.lock_protocol().expect("lock");
            protocol
                .begin_call(sample_call(), 0)
                .expect("pending request");
        }
        let expired = client.expire_pending().expect("expire");
        assert_eq!(expired, vec![1]);
        assert_eq!(transport.notifications(), vec![WorkerRequest::Cancel { request_id: 1 }]);
        assert_eq!(client.pending_count().expect("pending"), 0);
    }

    #[test]
    fn engine_invalidates_looks_when_worker_restarts() {
        let clock = Arc::new(AtomicU64::new(10_000));
        let transport = ScriptedTransport::new(Some(sample_raw(1)));
        let clock_ref = clock.clone();
        let client = Arc::new(WorkerClient::with_clock(
            transport.clone(),
            Box::new(move || clock_ref.load(Ordering::SeqCst)),
        ));
        let engine =
            UiaEngine::with_look_store(client.clone(), LookStore::with_salt("worker-test"));
        let read = engine
            .read_tree(&target(), TreeLimits::default())
            .expect("read gen1");
        let token = read.roots[0].children[0].id.clone();
        assert_eq!(engine.generation().expect("gen"), 1);
        let new_gen = client.restart().expect("restart");
        assert_eq!(new_gen, 2);
        let err = engine
            .perform(&token, UiaAction::Invoke)
            .expect_err("restart invalidates token");
        assert!(matches!(err, UiaError::WorkerGeneration { .. }), "{err:?}");
        assert_eq!(engine.look_count().expect("looks"), 0);
        assert_eq!(engine.generation().expect("gen"), 2);
        assert_eq!(
            engine.resolve_token(&token).expect_err("evicted"),
            UiaError::LookEvicted(token.clone())
        );
        let read2 = engine
            .read_tree(&target(), TreeLimits::default())
            .expect("read gen2");
        assert_eq!(read2.generation, 2);
        let token2 = read2.roots[0].children[0].id.clone();
        transport.push(Script::Ack);
        let outcome = engine
            .perform(&token2, UiaAction::Invoke)
            .expect("invoke after restart");
        assert!(outcome.accepted);
        assert_eq!(outcome.generation, 2);
    }
}

#[cfg(test)]
mod process_tests {
    use super::*;
    use crate::platform_windows::root::WindowIdentity;
    use crate::platform_windows::uia::{
        LookTarget, RawLook, TreeLimits, UiaBackend, UiaCall, UiaCallOp, UiaCallResponse,
    };
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex};

    #[derive(Debug, Clone, Copy)]
    enum FakeBehavior {
        Auto,
        OffsetGeneration(u64),
        OffsetRequestId(u64),
        Malformed,
        Hang,
        ExitOnSend,
    }

    struct FakeWorker {
        sent: Mutex<Vec<WorkerRequest>>,
        behaviors: Mutex<VecDeque<FakeBehavior>>,
        ready: Mutex<VecDeque<Result<Vec<u8>, String>>>,
        ready_cv: Condvar,
        alive: AtomicBool,
        terminated: AtomicBool,
    }

    impl FakeWorker {
        fn new(behaviors: Vec<FakeBehavior>) -> Self {
            Self {
                sent: Mutex::new(Vec::new()),
                behaviors: Mutex::new(behaviors.into()),
                ready: Mutex::new(VecDeque::new()),
                ready_cv: Condvar::new(),
                alive: AtomicBool::new(true),
                terminated: AtomicBool::new(false),
            }
        }

        fn sent(&self) -> Vec<WorkerRequest> {
            self.sent.lock().expect("sent lock").clone()
        }

        fn was_terminated(&self) -> bool {
            self.terminated.load(Ordering::SeqCst)
        }
    }

    fn payload_of(response: &WorkerResponse) -> Vec<u8> {
        let frame = encode_message(response).expect("encode response");
        decode_frame(&frame).expect("strip response prefix")
    }

    fn auto_response(
        request: &WorkerRequest,
        generation_offset: u64,
        request_id_offset: u64,
    ) -> Option<WorkerResponse> {
        match request {
            WorkerRequest::ReadTree { request_id, generation, .. } => {
                let generation = generation.wrapping_add(generation_offset);
                Some(WorkerResponse::Look {
                    request_id: request_id.wrapping_add(request_id_offset),
                    generation,
                    look: RawLook {
                        worker_generation: generation,
                        look_id: None,
                        roots: Vec::new(),
                        truncated: false,
                        window_title: None,
                    },
                })
            }
            WorkerRequest::Call { request_id, generation, .. } => {
                Some(WorkerResponse::CallResult {
                    request_id: request_id.wrapping_add(request_id_offset),
                    generation: generation.wrapping_add(generation_offset),
                    response: UiaCallResponse::Ack,
                })
            }
            WorkerRequest::Ping { request_id, generation } => Some(WorkerResponse::Pong {
                request_id: request_id.wrapping_add(request_id_offset),
                generation: generation.wrapping_add(generation_offset),
            }),
            WorkerRequest::Cancel { .. } => None,
        }
    }

    impl WorkerProcess for FakeWorker {
        fn send_frame(&self, frame: &[u8]) -> Result<(), String> {
            let payload = decode_frame(frame).map_err(|error| error.to_string())?;
            let request: WorkerRequest =
                decode_message(&payload).map_err(|error| error.to_string())?;
            self.sent.lock().expect("sent lock").push(request.clone());
            if matches!(request, WorkerRequest::Cancel { .. }) {
                return Ok(());
            }
            let behavior = self
                .behaviors
                .lock()
                .expect("behaviors lock")
                .pop_front()
                .unwrap_or(FakeBehavior::Auto);
            let mut queue = self.ready.lock().expect("ready lock");
            match behavior {
                FakeBehavior::Auto => {
                    if let Some(response) = auto_response(&request, 0, 0) {
                        queue.push_back(Ok(payload_of(&response)));
                    }
                }
                FakeBehavior::OffsetGeneration(offset) => {
                    if let Some(response) = auto_response(&request, offset, 0) {
                        queue.push_back(Ok(payload_of(&response)));
                    }
                }
                FakeBehavior::OffsetRequestId(offset) => {
                    if let Some(response) = auto_response(&request, 0, offset) {
                        queue.push_back(Ok(payload_of(&response)));
                    }
                }
                FakeBehavior::Malformed => queue.push_back(Ok(b"not-json".to_vec())),
                FakeBehavior::Hang => {}
                FakeBehavior::ExitOnSend => {
                    self.alive.store(false, Ordering::SeqCst);
                    queue.push_back(Err("UIA worker process closed stdout".to_string()));
                }
            }
            drop(queue);
            self.ready_cv.notify_all();
            Ok(())
        }

        fn recv_frame(&self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
            let mut queue = self.ready.lock().expect("ready lock");
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(item) = queue.pop_front() {
                    return item.map(Some);
                }
                if !self.alive.load(Ordering::SeqCst) {
                    return Err("UIA worker process closed stdout".to_string());
                }
                let now = Instant::now();
                if now >= deadline {
                    return Ok(None);
                }
                let (guard, _) = self
                    .ready_cv
                    .wait_timeout(queue, deadline - now)
                    .expect("condvar wait");
                queue = guard;
            }
        }

        fn is_alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst) && !self.terminated.load(Ordering::SeqCst)
        }

        fn terminate(&self) {
            if self.terminated.swap(true, Ordering::SeqCst) {
                return;
            }
            self.alive.store(false, Ordering::SeqCst);
            self.ready_cv.notify_all();
        }
    }

    struct FakeLauncher {
        description: String,
        script: Mutex<VecDeque<Result<Vec<FakeBehavior>, String>>>,
        launches: AtomicUsize,
        workers: Mutex<Vec<Arc<FakeWorker>>>,
    }

    impl FakeLauncher {
        fn new() -> Self {
            Self {
                description: "fake UIA worker".to_string(),
                script: Mutex::new(VecDeque::new()),
                launches: AtomicUsize::new(0),
                workers: Mutex::new(Vec::new()),
            }
        }

        fn push_worker(&self, behaviors: Vec<FakeBehavior>) {
            self.script
                .lock()
                .expect("script lock")
                .push_back(Ok(behaviors));
        }

        fn push_launch_error(&self, detail: &str) {
            self.script
                .lock()
                .expect("script lock")
                .push_back(Err(detail.to_string()));
        }

        fn launches(&self) -> usize {
            self.launches.load(Ordering::SeqCst)
        }

        fn worker(&self, index: usize) -> Arc<FakeWorker> {
            self.workers.lock().expect("workers lock")[index].clone()
        }
    }

    impl WorkerProcessLauncher for FakeLauncher {
        fn launch(&self) -> Result<Arc<dyn WorkerProcess>, String> {
            self.launches.fetch_add(1, Ordering::SeqCst);
            let outcome = self
                .script
                .lock()
                .expect("script lock")
                .pop_front()
                .unwrap_or_else(|| Ok(Vec::new()));
            match outcome {
                Ok(behaviors) => {
                    let worker = Arc::new(FakeWorker::new(behaviors));
                    self.workers
                        .lock()
                        .expect("workers lock")
                        .push(Arc::clone(&worker));
                    Ok(worker)
                }
                Err(detail) => Err(detail),
            }
        }

        fn describe(&self) -> String {
            self.description.clone()
        }
    }

    fn target() -> LookTarget {
        LookTarget::new(WindowIdentity::new(0xbeef, 7331, 5))
    }

    fn sample_call() -> UiaCall {
        UiaCall {
            look_id: "ulook_x".to_string(),
            path: vec![0, 0],
            op: UiaCallOp::Invoke,
        }
    }

    fn client_and_transport(
        launcher: &Arc<FakeLauncher>,
        timeout_ms: u64,
    ) -> (WorkerClient, Arc<ProcessUiaTransport>) {
        let transport = Arc::new(ProcessUiaTransport::with_launcher(launcher.clone(), timeout_ms));
        let client = WorkerClient::new(Arc::clone(&transport) as Arc<dyn WorkerTransport>);
        (client, transport)
    }

    #[test]
    fn framed_requests_round_trip_and_reuse_one_worker() {
        let launcher = Arc::new(FakeLauncher::new());
        let (client, transport) = client_and_transport(&launcher, 200);

        let look = client
            .read_look(&target(), TreeLimits::default(), 1)
            .expect("read tree");
        assert_eq!(look.worker_generation, 1);
        let response = client.call(1, &sample_call()).expect("call");
        assert_eq!(response, UiaCallResponse::Ack);
        client.ping().expect("ping");

        assert_eq!(launcher.launches(), 1);
        assert!(transport.has_worker());
        let sent = launcher.worker(0).sent();
        assert_eq!(sent.len(), 3);
        assert!(matches!(
            &sent[0],
            WorkerRequest::ReadTree { generation: 1, target: sent_target, .. } if *sent_target == target()
        ));
        assert!(matches!(
            &sent[1],
            WorkerRequest::Call { generation: 1, call, .. } if *call == sample_call()
        ));
        assert!(matches!(sent[2], WorkerRequest::Ping { generation: 1, .. }));
        assert!(!launcher.worker(0).was_terminated());
    }

    #[test]
    fn timeout_kills_worker_and_next_request_respawns() {
        let launcher = Arc::new(FakeLauncher::new());
        launcher.push_worker(vec![FakeBehavior::Hang]);
        let (client, transport) = client_and_transport(&launcher, 25);

        let error = client.ping().expect_err("hang must time out");
        assert_eq!(error, UiaBackendError::Timeout);
        assert_eq!(launcher.launches(), 1);
        assert!(launcher.worker(0).was_terminated());
        assert!(!transport.has_worker());

        client.ping().expect("respawned worker answers ping");
        assert_eq!(launcher.launches(), 2);
        assert!(transport.has_worker());
        assert!(!launcher.worker(1).was_terminated());
    }

    #[test]
    fn launch_failure_is_unavailable_and_recovers_when_binary_appears() {
        let launcher = Arc::new(FakeLauncher::new());
        launcher.push_launch_error("No such file or directory");
        let (client, transport) = client_and_transport(&launcher, 100);

        let error = client.ping().expect_err("missing worker");
        match error {
            UiaBackendError::Unavailable(detail) => {
                assert!(detail.contains("fake UIA worker"), "{detail}");
                assert!(detail.contains("No such file or directory"), "{detail}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
        assert_eq!(launcher.launches(), 1);
        assert!(!transport.has_worker());

        launcher.push_worker(Vec::new());
        client
            .ping()
            .expect("worker available after launch succeeds");
        assert_eq!(launcher.launches(), 2);
    }

    #[test]
    fn child_exit_is_unavailable_and_respawns() {
        let launcher = Arc::new(FakeLauncher::new());
        launcher.push_worker(vec![FakeBehavior::ExitOnSend]);
        let (client, transport) = client_and_transport(&launcher, 100);

        let error = client.ping().expect_err("child exited");
        match error {
            UiaBackendError::Unavailable(detail) => {
                assert!(detail.contains("closed stdout"), "{detail}")
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
        assert!(launcher.worker(0).was_terminated());
        assert!(!transport.has_worker());

        client.ping().expect("fresh worker after exit");
        assert_eq!(launcher.launches(), 2);
    }

    #[test]
    fn mismatched_request_id_kills_worker() {
        let launcher = Arc::new(FakeLauncher::new());
        launcher.push_worker(vec![FakeBehavior::OffsetRequestId(1)]);
        let (client, transport) = client_and_transport(&launcher, 100);

        let error = client.ping().expect_err("request id mismatch");
        match error {
            UiaBackendError::Protocol(detail) => {
                assert!(detail.contains("does not match"), "{detail}")
            }
            other => panic!("expected Protocol, got {other:?}"),
        }
        assert!(launcher.worker(0).was_terminated());
        assert!(!transport.has_worker());

        client
            .ping()
            .expect("fresh worker after protocol violation");
        assert_eq!(launcher.launches(), 2);
    }

    #[test]
    fn malformed_response_frame_is_protocol_error() {
        let launcher = Arc::new(FakeLauncher::new());
        launcher.push_worker(vec![FakeBehavior::Malformed]);
        let (client, transport) = client_and_transport(&launcher, 100);

        let error = client.ping().expect_err("malformed json");
        match error {
            UiaBackendError::Protocol(detail) => {
                assert!(detail.contains("decode worker response"), "{detail}")
            }
            other => panic!("expected Protocol, got {other:?}"),
        }
        assert!(launcher.worker(0).was_terminated());
        assert!(!transport.has_worker());
    }

    #[test]
    fn stale_generation_response_is_rejected_by_client() {
        let launcher = Arc::new(FakeLauncher::new());
        launcher.push_worker(vec![FakeBehavior::OffsetGeneration(1)]);
        let (client, _transport) = client_and_transport(&launcher, 100);

        let error = client.ping().expect_err("stale generation");
        assert!(
            matches!(error, UiaBackendError::WorkerGeneration { expected: 1, actual: 2 }),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn restart_advances_generation_and_rejects_old_generation_requests() {
        let launcher = Arc::new(FakeLauncher::new());
        launcher.push_worker(vec![FakeBehavior::Auto]);
        let (client, transport) = client_and_transport(&launcher, 100);

        assert_eq!(client.generation().expect("generation"), 1);
        assert_eq!(client.restart().expect("restart"), 2);
        let look = client
            .read_look(&target(), TreeLimits::default(), 2)
            .expect("read tree with new generation");
        assert_eq!(look.worker_generation, 2);

        let error = client
            .read_look(&target(), TreeLimits::default(), 1)
            .expect_err("old generation refused");
        assert_eq!(error, UiaBackendError::WorkerGeneration { expected: 1, actual: 2 });
        let sent = launcher.worker(0).sent();
        assert_eq!(sent.len(), 1, "stale request must not reach the worker");
        assert!(matches!(&sent[0], WorkerRequest::ReadTree { generation: 2, .. }));

        transport.shutdown();
        assert!(!transport.has_worker());
        assert!(launcher.worker(0).was_terminated());
    }

    #[test]
    fn cancel_notify_sends_frame_without_spawning_and_shutdown_cleans_up() {
        let launcher = Arc::new(FakeLauncher::new());
        let (client, transport) = client_and_transport(&launcher, 100);

        transport
            .notify(&WorkerRequest::Cancel { request_id: 7 })
            .expect("cancel with no worker is a no-op");
        assert_eq!(launcher.launches(), 0);
        assert!(!transport.has_worker());

        client.ping().expect("ping spawns worker");
        assert_eq!(launcher.launches(), 1);
        transport
            .notify(&WorkerRequest::Cancel { request_id: 9 })
            .expect("cancel reaches live worker");
        let sent = launcher.worker(0).sent();
        assert!(matches!(sent.last(), Some(WorkerRequest::Cancel { request_id: 9 })));

        transport.shutdown();
        assert!(!transport.has_worker());
        assert!(launcher.worker(0).was_terminated());
        transport.shutdown();
        assert!(launcher.worker(0).was_terminated());
    }

    #[test]
    fn drop_terminates_live_worker() {
        let launcher = Arc::new(FakeLauncher::new());
        {
            let (client, _transport) = client_and_transport(&launcher, 100);
            client.ping().expect("ping spawns worker");
            assert_eq!(launcher.launches(), 1);
            assert!(!launcher.worker(0).was_terminated());
        }
        assert!(launcher.worker(0).was_terminated());
    }

    #[test]
    fn worker_program_resolution_prefers_override_then_sibling_then_deps_parent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let override_path = temp.path().join("custom-worker.exe");
        assert_eq!(
            resolve_worker_program(Some(&override_path), Some(&temp.path().join("app.exe"))),
            override_path
        );

        let bin_dir = temp.path().join("debug");
        std::fs::create_dir_all(&bin_dir).expect("debug dir");
        let app = bin_dir.join("syscity.exe");
        assert_eq!(
            resolve_worker_program(None, Some(&app)),
            bin_dir.join("syscity-uia-worker.exe")
        );

        let sibling = bin_dir.join("syscity-uia-worker.exe");
        std::fs::write(&sibling, b"").expect("worker placeholder");
        assert_eq!(resolve_worker_program(None, Some(&app)), sibling);

        let deps_dir = bin_dir.join("deps");
        std::fs::create_dir_all(&deps_dir).expect("deps dir");
        let dll_bin = deps_dir.join("integration_test.exe");
        assert_eq!(
            resolve_worker_program(None, Some(&dll_bin)),
            bin_dir.join("syscity-uia-worker.exe")
        );

        let orphan_deps = temp.path().join("other").join("deps");
        std::fs::create_dir_all(&orphan_deps).expect("orphan deps dir");
        assert_eq!(
            resolve_worker_program(None, Some(&orphan_deps.join("test.exe"))),
            orphan_deps.join("syscity-uia-worker.exe")
        );

        assert_eq!(resolve_worker_program(None, None), PathBuf::from("syscity-uia-worker.exe"));
    }
}
