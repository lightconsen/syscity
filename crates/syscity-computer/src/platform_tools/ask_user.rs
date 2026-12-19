//! Human-in-the-loop clarification queue and policy.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot, RwLock};
use tracing::{debug, info, warn};

/// A question the agent wants answered.
#[derive(Debug, Clone)]
pub struct AskRequest {
    /// Unique ask ID.
    pub id: String,
    /// Session / conversation the question belongs to (for event routing).
    pub conversation_id: String,
    /// The question text.
    pub question: String,
    /// Optional multiple-choice options; empty means free-text only.
    pub options: Vec<String>,
    /// Whether the human must answer (UI hint; `false` allows dismissing).
    pub required: bool,
    /// Optional default answer (pre-filled in the UI).
    pub default: Option<String>,
}

/// A pending question with the oneshot back-channel to the blocked tool.
#[derive(Debug)]
pub struct PendingQuestion {
    pub request: AskRequest,
    /// Channel to send the answer back to suspended execution.
    pub response_tx: Option<oneshot::Sender<String>>,
}

/// Broadcast payload when a question is submitted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskRequiredEvent {
    pub ask_id: String,
    pub session_id: String,
    pub question: String,
    pub options: Vec<String>,
    pub required: bool,
    pub default: Option<String>,
}

/// Broadcast payload when a question is answered or cancelled.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskResolvedEvent {
    pub ask_id: String,
    /// Session the question belonged to (for WS routing).
    pub session_id: String,
    pub cancelled: bool,
}

/// Events carried by the `AskQueue` broadcast channel.
#[derive(Debug, Clone)]
pub enum AskEvent {
    Required(AskRequiredEvent),
    Resolved(AskResolvedEvent),
}

/// Thread-safe queue of pending questions with broadcast notifications.
#[derive(Debug, Clone)]
pub struct AskQueue {
    pending: Arc<RwLock<HashMap<String, PendingQuestion>>>,
    /// Broadcast channel for question lifecycle events.
    pub event_tx: broadcast::Sender<AskEvent>,
    /// Default timeout while waiting for a human answer.
    pub default_timeout: Duration,
}

impl AskQueue {
    /// Create a new empty queue.
    pub fn new() -> Self {
        let (event_tx, _) = broadcast::channel(256);
        Self {
            pending: Arc::new(RwLock::new(HashMap::new())),
            event_tx,
            default_timeout: Duration::from_secs(300), // 5 minutes
        }
    }

    /// Submit a question. Returns the ask ID; the caller awaits the oneshot
    /// receiver it supplied in `PendingQuestion.response_tx`.
    pub async fn submit(&self, pending: PendingQuestion) -> String {
        let id = pending.request.id.clone();
        let event = AskRequiredEvent {
            ask_id: id.clone(),
            session_id: pending.request.conversation_id.clone(),
            question: pending.request.question.clone(),
            options: pending.request.options.clone(),
            required: pending.request.required,
            default: pending.request.default.clone(),
        };

        {
            let mut pending_map = self.pending.write().await;
            pending_map.insert(id.clone(), pending);
        }

        info!("Question {} submitted: {}", id, event.question);

        if self.event_tx.send(AskEvent::Required(event)).is_err() {
            warn!("No active subscribers for ask event");
        }

        id
    }

    /// Answer a pending question, waking the blocked tool.
    ///
    /// Returns `true` if the question was found and answered, `false` if it
    /// was already resolved or never existed.
    pub async fn resolve(&self, ask_id: &str, response: String) -> bool {
        let pending = {
            let mut pending_map = self.pending.write().await;
            pending_map.remove(ask_id)
        };

        match pending {
            Some(mut p) => {
                let session_id = p.request.conversation_id.clone();
                if let Some(tx) = p.response_tx.take() {
                    let _ = tx.send(response);
                    info!("Question {} answered", ask_id);
                } else {
                    warn!("Question {} already resolved", ask_id);
                    return false;
                }
                let _ = self.event_tx.send(AskEvent::Resolved(AskResolvedEvent {
                    ask_id: ask_id.into(),
                    session_id,
                    cancelled: false,
                }));
                true
            }
            None => {
                warn!("Question {} not found", ask_id);
                false
            }
        }
    }

    /// IDs of every currently pending question.
    pub async fn pending_ids(&self) -> Vec<String> {
        self.pending.read().await.keys().cloned().collect()
    }

    /// Cancel a pending question (e.g. on tool timeout). Returns `true` if a
    /// pending entry was removed.
    pub async fn cancel(&self, ask_id: &str) -> bool {
        let (removed, session_id) = {
            let mut pending_map = self.pending.write().await;
            match pending_map.remove(ask_id) {
                Some(p) => (true, p.request.conversation_id),
                None => (false, String::new()),
            }
        };
        if removed {
            let _ = self.event_tx.send(AskEvent::Resolved(AskResolvedEvent {
                ask_id: ask_id.into(),
                session_id,
                cancelled: true,
            }));
            debug!("Question {} cancelled", ask_id);
        }
        removed
    }

    /// Number of pending questions.
    pub async fn len(&self) -> usize {
        self.pending.read().await.len()
    }

    /// Whether the queue has no pending questions.
    pub async fn is_empty(&self) -> bool {
        self.pending.read().await.is_empty()
    }
}

impl Default for AskQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a question asked from this context could reach a human.
pub fn can_ask_a_human(ctx: &super::ToolContext) -> bool {
    background_context_reason(ctx).is_none() && ctx.ask_queue.is_some()
}

/// Why this context cannot ask a human, or `None` for an interactive session.
pub fn background_context_reason(ctx: &super::ToolContext) -> Option<&'static str> {
    if ctx.delegated {
        return Some("delegated sub-agent context has no interactive human");
    }
    if ctx.user_id == "system" {
        let cid = ctx.conversation_id.as_str();
        if cid.starts_with("cron:")
            || cid.starts_with("heartbeat:")
            || cid.starts_with("standing_order:")
            || cid.starts_with("goal_")
        {
            return Some("background system context has no interactive human");
        }
    }
    None
}
