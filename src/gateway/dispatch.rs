//! Inbound message dispatch — workers, queue-mode handling, agent fan-out.
//!
//! Extracted from `gateway/mod.rs`. Provides the unified inbound entry worker,
//! the routed-message worker, and the per-message dispatch logic that fans
//! `RoutedMessage` into the resolved agent's ACP queue.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use super::{AgentStatus, BufferedMessage, GatewayEvent, GatewayState};
use crate::agent::session_store::AppendMessageParams;
use crate::observe::record::ChannelObservation;

/// Unified worker that consumes `IncomingMessage`s from `inbound_entry`
/// and drives them through the inbound pipeline.
///
/// The pipeline forwards `RoutedMessage`s to `routed_tx`; the separate
/// `process_routed_messages` worker handles actual agent dispatch.
pub(crate) async fn process_inbound_entries(
    state: Arc<GatewayState>,
    mut rx: mpsc::Receiver<crate::channels::IncomingMessage>,
    shutdown: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                info!("Inbound entry worker received shutdown signal");
                break;
            }
            Some(incoming) = rx.recv() => {
                if answer_pending_prompt(&state, &incoming).await {
                    continue;
                }
                match state.pipelines.inbound.process_detailed(incoming).await {
                    crate::inbound::InboundProcessOutcome::Routed(routed) => {
                        info!("Inbound message routed through pipeline: agent={}", routed.agent_id);
                    }
                    crate::inbound::InboundProcessOutcome::Denied { agent_id, message } => {
                        announce_denied(&state, &agent_id, &message).await;
                    }
                    other => {
                        debug!("Inbound message not routed: {other:?}");
                    }
                }
            }
        }
    }

    // Drain any in-flight messages with a bounded timeout.
    let drain_deadline = Duration::from_secs(5);
    while let Ok(Some(incoming)) = timeout(drain_deadline, rx.recv()).await {
        match state.pipelines.inbound.process_detailed(incoming).await {
            crate::inbound::InboundProcessOutcome::Routed(_)
            | crate::inbound::InboundProcessOutcome::Absorbed => {}
            crate::inbound::InboundProcessOutcome::Denied { agent_id, message } => {
                announce_denied(&state, &agent_id, &message).await;
            }
            other => {
                warn!("Drain: inbound pipeline did not route a message: {other:?}");
            }
        }
    }
    info!("Inbound entry worker stopped");
}

/// Apply a chat message as the answer to a prompt the agent is blocked on.
///
/// Returns `true` when the message was consumed — the caller must then *not*
/// route it to an agent, because it is an answer, not a new request. Returns
/// `false` for every other message, including one that is a plain remark while
/// a prompt is outstanding: the prompt keeps waiting and the remark is handled
/// normally.
///
/// This is the other half of `lifecycle::deliver_ask_to_channel` /
/// `deliver_approval_to_channel`. The WS surfaces resolve these through
/// `ask.respond` / `approvals.approve`; a channel user has no WebSocket, so the
/// conversation itself is the answer channel.
pub(crate) async fn answer_pending_prompt(
    state: &Arc<GatewayState>,
    incoming: &crate::channels::IncomingMessage,
) -> bool {
    use crate::gateway::channel_answers::Answer;

    // Only a real external user answers prompts; internal/system traffic must
    // not be able to resolve one. The table also checks that the message
    // arrived on the channel the prompt was posted to.
    let Some(channel) = incoming.channel_key() else {
        return false;
    };
    if !incoming.provenance.is_external() {
        return false;
    }
    // Keyed by the session, which is what the prompt was recorded under: on
    // Telegram the reply address is the chat id, and in a group that is not the
    // sender's user id — a `{channel}:{user}` key would never meet.
    let key = incoming.conversation_id.0.clone();
    let Some((prompt, answer)) = state
        .channels
        .channel_answers
        .take(&key, channel, &incoming.content)
        .await
    else {
        return false;
    };

    // Tell the person what happened, in the same conversation, before the
    // agent's turn resumes and produces its own reply.
    let confirmation = match (&answer, prompt.kind) {
        (Answer::Approve, _) => format!("✅ Approved {}.", prompt.id),
        (Answer::Deny, _) => format!("🚫 Denied {}.", prompt.id),
        (Answer::Text(text), _) => format!("✅ Answer sent: {text}"),
    };

    let applied = match prompt.kind {
        crate::gateway::channel_answers::PromptKind::Ask => {
            let text = match &answer {
                Answer::Text(t) => t.clone(),
                Answer::Approve => "yes".to_string(),
                Answer::Deny => "no".to_string(),
            };
            state.tools.ask_queue.resolve(&prompt.id, text).await
        }
        crate::gateway::channel_answers::PromptKind::Approval => {
            let decision = match &answer {
                Answer::Approve => crate::tools::approval::ApprovalDecision::Approve,
                Answer::Deny => crate::tools::approval::ApprovalDecision::Deny {
                    reason: "denied from chat".to_string(),
                },
                // Free text is not an approval answer; `interpret` never
                // yields it for an approval, but stay honest if that changes.
                Answer::Text(t) => {
                    crate::tools::approval::ApprovalDecision::Deny { reason: t.clone() }
                }
            };
            state
                .tools
                .approval_queue
                .resolve(&prompt.id, decision)
                .await
        }
    };

    if !applied {
        warn!(
            "Channel answer for {} ({}) arrived after the prompt was already resolved",
            prompt.id, incoming.user_id.0
        );
        return false;
    }

    // Echo the acknowledgment back out the channel that answered.
    let reply_channel = channel.to_string();
    let conversation_id = Some(incoming.conversation_id.0.clone());
    send_prompt_reply(state, reply_channel, conversation_id, confirmation).await;
    info!("Resolved prompt {} from a channel answer", prompt.id);
    true
}

/// Tell the sender that the agent they reached is not one they may use.
///
/// Shared by both inbound paths: a message that bypasses the debouncer comes
/// back to `process_inbound_entries` as a `Denied` outcome, while a debounced
/// one is flushed inside the pipeline and arrives through the denial channel.
/// Both have to produce the same sentence.
async fn announce_denied(
    state: &Arc<GatewayState>,
    agent_id: &str,
    message: &crate::channels::IncomingMessage,
) {
    info!(
        "Refused agent '{}' for user {} on channel {:?}",
        agent_id,
        message.user_id.0,
        message.channel_key()
    );
    // Only a real external user can be told anything; an internal message that
    // somehow reached here is simply dropped.
    if !message.provenance.is_external() {
        return;
    }
    let Some(channel) = message.channel_key().map(str::to_string) else {
        return;
    };
    send_prompt_reply(
        state,
        channel,
        Some(message.conversation_id.0.clone()),
        format!("🔒 You're not authorized to use the agent \"{agent_id}\"."),
    )
    .await;
}

/// Worker that answers refusals the inbound pipeline found on the debounced
/// path.
///
/// The pipeline flushes debounced batches itself, so the caller that enqueued
/// the message never sees an outcome for it — without this worker a refusal
/// there would be indistinguishable from the bot being broken.
pub(crate) async fn process_denied_messages(
    state: Arc<GatewayState>,
    mut rx: mpsc::Receiver<crate::inbound::DeniedMessage>,
    shutdown: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                info!("Denied message worker received shutdown signal");
                break;
            }
            Some(denied) = rx.recv() => {
                announce_denied(&state, &denied.agent_id, &denied.message).await;
            }
        }
    }

    let drain_deadline = Duration::from_secs(5);
    while let Ok(Some(denied)) = timeout(drain_deadline, rx.recv()).await {
        announce_denied(&state, &denied.agent_id, &denied.message).await;
    }
    info!("Denied message worker stopped");
}

/// Post a short status line back to the channel a prompt was answered from.
async fn send_prompt_reply(
    state: &Arc<GatewayState>,
    channel: String,
    conversation_id: Option<String>,
    text: String,
) {
    let (model_name, model_provider) = {
        let cfg = state.config.read().await;
        (Some(cfg.model.clone()), Some(cfg.model_provider.clone()))
    };
    let ctx = crate::outbound::OutboundContext {
        session_id: String::new(),
        conversation_id,
        channel,
        agent_id: String::new(),
        raw_output: text,
        tool_calls: vec![],
        usage: None,
        side_effects: vec![],
        model_name,
        model_provider,
        reasoning_content: None,
    };
    state.pipelines.outbound.process(ctx).await;
}

/// Process routed messages from the inbound pipeline.
///
/// Converts `RoutedMessage` into `AgentCommand::ProcessMessage` and
/// forwards it to the resolved agent, respecting `QueueMode`.
///
/// Each conversation gets its own lane — a small queue drained by its own
/// task — so two people talking to the same agent run their turns at the
/// same time, while one person's messages keep their order. A single worker
/// used to await the whole turn inline, so every user on the gateway queued
/// behind whoever spoke first: one long turn (a streamed reply, a slow tool)
/// held everybody else's message in the channel, and the per-conversation
/// controller slots did not help because only one turn was ever running.
/// Everything below this point was already per-session — the ACP actor keeps
/// a serial queue per session — so this worker was the one serial point.
pub(crate) async fn process_routed_messages(
    state: Arc<GatewayState>,
    mut rx: mpsc::Receiver<crate::inbound::RoutedMessage>,
    shutdown: CancellationToken,
) {
    let lanes = new_lanes();

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                info!("Routed message worker received shutdown signal");
                break;
            }
            Some(routed) = rx.recv() => {
                deliver_to_lane(&state, &lanes, routed).await;
            }
        }
    }

    // Drain what is already queued with a bounded timeout. These are messages
    // a client has had acknowledged, so they go to their lanes rather than
    // being dropped; the lanes finish their turns (or are aborted by
    // `stop_gateway` once the window closes).
    let drain_deadline = Duration::from_secs(5);
    while let Ok(Some(routed)) = timeout(drain_deadline, rx.recv()).await {
        deliver_to_lane(&state, &lanes, routed).await;
    }

    // Close every lane: dropping the senders is what makes each lane's
    // `recv()` return `None`, so a lane finishes the turn it is running and
    // then stops instead of idling out its window. Lanes are also in the task
    // registry, so `stop_gateway` aborts any still going once its own drain
    // window closes.
    lanes.senders.lock().await.clear();
    info!("Routed message worker stopped");
}

/// How many messages one conversation may have waiting behind its running
/// turn before the worker applies backpressure instead of queueing more.
const LANE_QUEUE_DEPTH: usize = 64;

/// How long a conversation's lane stays alive with nothing to do.
///
/// Lanes are cheap, but a gateway that has served tens of thousands of
/// sessions should not keep a task for each: a quiet lane removes itself.
const LANE_IDLE: Duration = Duration::from_secs(60);

/// Prefix of the registry entries for the per-conversation dispatch lanes.
///
/// Under `message:` so `stop_gateway` stops them with the other message
/// workers.
const LANE_TASK_PREFIX: &str = "message:lane:";

/// Per-conversation queues feeding the dispatch lanes.
struct Lanes {
    /// The live lanes, by conversation id.
    senders: tokio::sync::Mutex<HashMap<String, mpsc::Sender<crate::inbound::RoutedMessage>>>,
    /// Distinguishes a conversation's successive lanes.
    ///
    /// A lane that went idle removes itself and stops; the next message for
    /// that conversation starts a new one. Without a distinct name the new
    /// lane's `insert_join` would abort the old one, and the old one may still
    /// be flushing messages handed to it in the moment it decided to go.
    next_lane: AtomicUsize,
}

fn new_lanes() -> Arc<Lanes> {
    Arc::new(Lanes {
        senders: tokio::sync::Mutex::new(HashMap::new()),
        next_lane: AtomicUsize::new(0),
    })
}

/// Hand a routed message to its conversation's lane, starting one if this is
/// the first message for that conversation.
///
/// The map lock is taken around the `try_send`, which is what keeps "find the
/// lane and put the message in it" one step: a lane deciding to go idle takes
/// the same lock before it removes itself, so it can neither leave after this
/// message was accepted into its queue nor take the message with it — the
/// message is in the buffer before the lane's emptiness check, so the lane
/// stays. Without that, the next message could start a second lane while this
/// one still had work, and two lanes would dispatch one conversation at once.
///
/// Only a non-blocking send happens under the lock. A lane at its queue depth
/// is waited out *outside* the lock, so one busy conversation cannot stall
/// every other one's dispatch.
async fn deliver_to_lane(
    state: &Arc<GatewayState>,
    lanes: &Arc<Lanes>,
    routed: crate::inbound::RoutedMessage,
) {
    let session_id = routed.incoming.conversation_id.0.clone();
    // Held in an `Option` so a failed hand-off can put it back: the send
    // consumes the message, and the retry loop must carry it to the next
    // iteration.
    let mut pending = Some(routed);

    loop {
        // Only ever `None` while a message is in flight, and every path that
        // takes it out either returns or puts it back.
        #[allow(clippy::expect_used)]
        let routed = pending.take().expect("a message is always in hand here");
        let blocked = {
            let mut senders = lanes.senders.lock().await;
            let tx = match senders.get(&session_id) {
                Some(tx) => tx.clone(),
                None => {
                    // Only shutdown closes a lane out from under the worker,
                    // and spawning a new one now would create a task the
                    // registry has already drained. Say so and stop.
                    if state.shutdown_token.is_cancelled() {
                        warn!(
                            "Gateway is shutting down; dropping a routed message for {}",
                            session_id
                        );
                        return;
                    }
                    let (tx, lane_rx) =
                        mpsc::channel::<crate::inbound::RoutedMessage>(LANE_QUEUE_DEPTH);
                    let generation = lanes.next_lane.fetch_add(1, Ordering::Relaxed);
                    let task_name = format!("{LANE_TASK_PREFIX}{generation}:{session_id}");
                    let task_state = state.clone();
                    let task_lanes = lanes.clone();
                    let task_session = session_id.clone();
                    let task_name_for_lane = task_name.clone();
                    let handle = tokio::spawn(async move {
                        run_session_lane(
                            task_state,
                            lane_rx,
                            task_lanes,
                            task_session,
                            task_name_for_lane,
                        )
                        .await;
                    });

                    // Registered before the first message is sent, so the
                    // lane's own exit (which forgets the entry) cannot run
                    // before the entry exists.
                    state.task_registry.insert_join(task_name, handle).await;
                    senders.insert(session_id.clone(), tx.clone());
                    tx
                }
            };

            match tx.try_send(routed) {
                Ok(()) => return,
                Err(mpsc::error::TrySendError::Full(back)) => Some((tx, back)),
                Err(mpsc::error::TrySendError::Closed(back)) => {
                    // The lane has already gone: drop the stale entry so the
                    // next iteration starts a fresh one. Identity-checked
                    // because the entry is removed by key — see the failed
                    // blocking send below.
                    remove_if_same(&mut senders, &session_id, &tx);
                    pending = Some(back);
                    None
                }
            }
        };

        let Some((tx, back)) = blocked else {
            continue;
        };
        // The queue is full: wait for room without holding the map lock. The
        // lane may still go idle and leave while we wait, so a failed send
        // goes back around and starts a new lane.
        match tx.send(back).await {
            Ok(()) => return,
            Err(mpsc::error::SendError(back)) => {
                // By key would be wrong here: between the lock release above
                // and this line the exhausted lane can have gone and the next
                // iteration of another delivery can have installed a fresh one
                // for the same conversation. Removing by key would then take
                // that live lane out of the map, and the next message would
                // start a second lane dispatching alongside it.
                let mut senders = lanes.senders.lock().await;
                remove_if_same(&mut senders, &session_id, &tx);
                drop(senders);
                pending = Some(back);
            }
        }
    }
}

/// Drop `session`'s sender from the map only if it is still the channel `tx`
/// belongs to.
///
/// Removing by key alone would be a race: between taking a full lane's sender
/// out of the map and the blocking send failing, the lane can have gone idle,
/// and another delivery can have installed a fresh lane under the same
/// conversation. Dropping by key would then remove that *live* lane, and the
/// next message would start a second lane dispatching alongside it.
fn remove_if_same(
    senders: &mut HashMap<String, mpsc::Sender<crate::inbound::RoutedMessage>>,
    session: &str,
    tx: &mpsc::Sender<crate::inbound::RoutedMessage>,
) {
    if let Some(current) = senders.get(session) {
        if current.same_channel(tx) {
            senders.remove(session);
        }
    }
}

/// One conversation's serial queue.
///
/// Messages for a conversation are dispatched one at a time, in order; other
/// conversations' lanes run at the same time. The lane ends after a quiet
/// spell and forgets its registry entry, so a gateway that has seen many
/// conversations does not accumulate handles for them.
async fn run_session_lane(
    state: Arc<GatewayState>,
    rx: mpsc::Receiver<crate::inbound::RoutedMessage>,
    lanes: Arc<Lanes>,
    session_id: String,
    task_name: String,
) {
    run_lane(&lanes, &session_id, rx, LANE_IDLE, |routed| {
        let state = state.clone();
        async move {
            dispatch_routed_message(&state, routed).await;
        }
    })
    .await;

    state.task_registry.forget(&task_name).await;
    debug!("Dispatch lane for {} stopped", session_id);
}

/// The lane loop itself, with dispatch as a parameter so its one guarantee —
/// a conversation's messages are dispatched one at a time, in the order they
/// arrived — can be tested without an agent to dispatch to.
async fn run_lane<F, Fut>(
    lanes: &Arc<Lanes>,
    session_id: &str,
    mut rx: mpsc::Receiver<crate::inbound::RoutedMessage>,
    idle: Duration,
    mut dispatch: F,
) where
    F: FnMut(crate::inbound::RoutedMessage) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    loop {
        match timeout(idle, rx.recv()).await {
            Ok(Some(routed)) => dispatch(routed).await,
            // Every sender is gone, which only happens at shutdown.
            Ok(None) => break,
            Err(_) => {
                // Quiet. Leave only if the queue is empty, decided under the
                // senders lock that `deliver_to_lane` sends under: while that
                // lock is held here, no message can be handed to this lane and
                // no new lane can start. Leaving with work still queued would
                // let the next message start a second lane that dispatches
                // alongside this one; leaving without the lock could drop a
                // message that `try_send` accepted on the same tick.
                let mut senders = lanes.senders.lock().await;
                if !rx.is_empty() {
                    drop(senders);
                    continue;
                }
                senders.remove(session_id);
                drop(senders);
                break;
            }
        }
    }
}

/// Dispatch a single `RoutedMessage` to the resolved agent.
///
/// Lock hierarchy observed in this function:
/// `agents.group_manager` → `agents.message_buffer` → `agents.agents`
/// → `infra.runtime_settings`.
pub(crate) async fn dispatch_routed_message(
    state: &Arc<GatewayState>,
    routed: crate::inbound::RoutedMessage,
) {
    if routed.suppress_delivery {
        debug!("Suppressing delivery for session {}", routed.incoming.conversation_id.0);
        return;
    }

    let session_id = routed.incoming.conversation_id.0.clone();
    let agent_id = routed.agent_id.clone();
    // The configured instance, not the channel type: the reply dispatcher
    // registers each `[channels.<name>]` section under its own name, so a
    // second instance of the same type would otherwise have its reply sent to
    // the first one's endpoint.
    let channel = routed
        .incoming
        .channel_key()
        .unwrap_or("unknown")
        .to_string();
    // Channel-layer observation carried into the turn: not debounced here
    // (this is a direct dispatch), enriched when media was attached during
    // inbound processing, routed to the resolved agent.
    let channel_obs = Some(ChannelObservation {
        debounced: false,
        enriched: routed.media_results.is_some(),
        route: Some(agent_id.clone()),
    });

    // ── Group session membership check ───────────────────────────────
    {
        let user_id = &routed.incoming.user_id.0;
        // Look up the group under a short-lived lock, then release it before
        // acquiring the per-group lock. This avoids holding the group-manager
        // read lock across an await point.
        let group_opt = {
            let groups = state.agents.group_manager.read().await;
            groups.get_group(&session_id)
        };
        if let Some(group) = group_opt {
            let group = group.read().await;
            if !group.is_member(user_id) {
                warn!(
                    "User {} is not a member of group session {}, dropping message",
                    user_id, session_id
                );
                return;
            }
            if let Some(member) = group.get_member(user_id) {
                if !member.role.can_participate() {
                    warn!(
                        "User {} (role: {}) cannot participate in group session {}, dropping \
                         message",
                        user_id, member.role, session_id
                    );
                    return;
                }
            }
        }
    }

    // ── Cache runtime settings used for this dispatch ─────────────────
    let (think_level, queue_mode) = {
        let settings = state.infra.runtime_settings.read().await;
        (
            settings
                .get("think.level")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            settings
                .get("queue.mode")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        )
    };

    match routed.queue_mode {
        crate::inbound::QueueMode::Interrupt => {
            // Clear any buffered messages and pending timer for this session
            {
                let mut buffers = state.agents.message_buffer.write().await;
                buffers.remove(&session_id);
            }
            clear_follow_up_timer(state, &session_id).await;
            send_to_agent(
                state,
                AgentDispatch {
                    agent_id: agent_id.clone(),
                    session_id: session_id.clone(),
                    message: routed.incoming.content.clone(),
                    user_id: routed.incoming.user_id.0.clone(),
                    channel: channel.clone(),
                    think_level: think_level.clone(),
                    queue_mode: queue_mode.clone(),
                    channel_obs: channel_obs.clone(),
                    mentions: routed.incoming.metadata.extra.get("mentions").cloned(),
                },
            )
            .await;
        }

        crate::inbound::QueueMode::Steer => {
            // Append to the running turn, keeping the work it has done. Cancel
            // and resend used to stand in for this, but `AgentCommand::Cancel`
            // is a log line rather than an interruption, so the "steer" arrived
            // as a second turn racing the first.
            let steered = {
                let agents = state.agents.agents.read().await;
                match agents.get(&agent_id) {
                    Some(agent) => {
                        agent
                            .agent
                            .steer(&session_id, routed.incoming.content.clone())
                            .await
                    }
                    None => false,
                }
            };
            if steered {
                clear_follow_up_timer(state, &session_id).await;
                return;
            }
            // No turn running: the message is simply the next turn. That is
            // also what makes this safe to use with a turn that just finished.
            send_to_agent(
                state,
                AgentDispatch {
                    agent_id: agent_id.clone(),
                    session_id: session_id.clone(),
                    message: routed.incoming.content.clone(),
                    user_id: routed.incoming.user_id.0.clone(),
                    channel: channel.clone(),
                    think_level: think_level.clone(),
                    queue_mode: queue_mode.clone(),
                    channel_obs: channel_obs.clone(),
                    mentions: routed.incoming.metadata.extra.get("mentions").cloned(),
                },
            )
            .await;
        }
        crate::inbound::QueueMode::FollowUp => {
            // Buffer message; flush after a delay if no more arrive.
            let should_flush = {
                let mut buffers = state.agents.message_buffer.write().await;
                let buffer = buffers.entry(session_id.clone()).or_default();
                buffer.push(BufferedMessage {
                    content: routed.incoming.content.clone(),
                    user_id: routed.incoming.user_id.0.clone(),
                    channel: channel.clone(),
                });
                buffer.len() >= 5 // Max 5 messages before forced flush
            };

            if should_flush {
                clear_follow_up_timer(state, &session_id).await;
                flush_session_buffer(
                    state,
                    &agent_id,
                    &session_id,
                    think_level.clone(),
                    queue_mode.clone(),
                )
                .await;
            } else {
                // Always register the timer. insert_join aborts any existing
                // timer for this session under the registry lock, eliminating
                // the race between contains() and insert.
                let timer_name = format!("followup:{}", session_id);
                let state_clone = state.clone();
                let agent_id_clone = agent_id.clone();
                let session_id_clone = session_id.clone();
                let think_level_clone = think_level.clone();
                let queue_mode_clone = queue_mode.clone();
                let handle = tokio::spawn(async move {
                    tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;
                    flush_session_buffer(
                        &state_clone,
                        &agent_id_clone,
                        &session_id_clone,
                        think_level_clone,
                        queue_mode_clone,
                    )
                    .await;
                });
                state.task_registry.insert_join(timer_name, handle).await;
            }
        }

        crate::inbound::QueueMode::Collect => {
            // /done trigger: flush the buffer
            clear_follow_up_timer(state, &session_id).await;
            let has_buffered = {
                let buffers = state.agents.message_buffer.read().await;
                buffers
                    .get(&session_id)
                    .map(|b| !b.is_empty())
                    .unwrap_or(false)
            };

            if has_buffered {
                flush_session_buffer(
                    state,
                    &agent_id,
                    &session_id,
                    think_level.clone(),
                    queue_mode.clone(),
                )
                .await;
            } else {
                // No buffer to flush; treat as normal message
                send_to_agent(
                    state,
                    AgentDispatch {
                        agent_id: agent_id.clone(),
                        session_id: session_id.clone(),
                        message: routed.incoming.content.clone(),
                        user_id: routed.incoming.user_id.0.clone(),
                        channel: channel.clone(),
                        think_level: think_level.clone(),
                        queue_mode: queue_mode.clone(),
                        channel_obs: channel_obs.clone(),
                        mentions: routed.incoming.metadata.extra.get("mentions").cloned(),
                    },
                )
                .await;
            }
        }

        crate::inbound::QueueMode::Normal => {
            send_to_agent(
                state,
                AgentDispatch {
                    agent_id: agent_id.clone(),
                    session_id: session_id.clone(),
                    message: routed.incoming.content.clone(),
                    user_id: routed.incoming.user_id.0.clone(),
                    channel: channel.clone(),
                    think_level: think_level.clone(),
                    queue_mode: queue_mode.clone(),
                    channel_obs: channel_obs.clone(),
                    mentions: routed.incoming.metadata.extra.get("mentions").cloned(),
                },
            )
            .await;
        }
    }
}

/// Cancel any pending FollowUp flush timer for a session.
async fn clear_follow_up_timer(state: &GatewayState, session_id: &str) {
    state
        .task_registry
        .abort(&format!("followup:{}", session_id))
        .await;
}

/// Flush buffered messages for a session and send as a single batch.
pub(crate) async fn flush_session_buffer(
    state: &Arc<GatewayState>,
    agent_id: &str,
    session_id: &str,
    think_level: Option<String>,
    queue_mode: Option<String>,
) {
    let messages: Vec<BufferedMessage> = {
        let mut buffers = state.agents.message_buffer.write().await;
        buffers.remove(session_id).unwrap_or_default()
    };

    if messages.is_empty() {
        return;
    }

    let combined = messages
        .iter()
        .map(|m| m.content.clone())
        .collect::<Vec<_>>()
        .join("\n\n");

    let first_user_id = messages
        .first()
        .map(|m| m.user_id.clone())
        .unwrap_or_default();
    let first_channel = messages
        .first()
        .map(|m| m.channel.clone())
        .unwrap_or_default();

    info!(
        "Flushing {} buffered messages for session {} (combined length: {})",
        messages.len(),
        session_id,
        combined.len()
    );

    send_to_agent(
        state,
        AgentDispatch {
            agent_id: agent_id.to_string(),
            session_id: session_id.to_string(),
            message: combined,
            user_id: first_user_id,
            channel: first_channel,
            think_level,
            queue_mode,
            // This message is the result of a debounce flush of buffered
            // follow-ups; no media enrichment happened at this point.
            channel_obs: Some(ChannelObservation {
                debounced: true,
                enriched: false,
                route: Some(agent_id.to_string()),
            }),
            // A debounce batch coalesces several user turns; per-turn chip
            // attribution is meaningless here, so mentions are dropped.
            mentions: None,
        },
    )
    .await;
}

/// Extract a concise session name from the first assistant response.
/// Strips markdown, takes the first meaningful words, and limits length.
pub(crate) fn extract_session_name(content: &str) -> String {
    // Strip common markdown patterns
    let cleaned = content
        .replace("#", "")
        .replace("**", "")
        .replace("*", "")
        .replace("`", "")
        .replace(">", "")
        .replace("-", "")
        .replace("|", "")
        .replace("\n", " ")
        .replace("\r", " ");

    let name = cleaned
        .split_whitespace()
        .take(6)
        .collect::<Vec<_>>()
        .join(" ");

    if name.len() > 40 {
        format!("{}...", &name[..40])
    } else if name.is_empty() {
        "New Session".to_string()
    } else {
        name
    }
}

/// Payload for dispatching a single message to an agent via ACP.
#[derive(Clone)]
pub(crate) struct AgentDispatch {
    /// Target agent ID.
    pub agent_id: String,
    /// Target session ID.
    pub session_id: String,
    /// Message content.
    pub message: String,
    /// Originating user ID.
    pub user_id: String,
    /// Originating channel.
    pub channel: String,
    /// Optional thinking level from runtime settings.
    pub think_level: Option<String>,
    /// Optional queue mode override.
    pub queue_mode: Option<String>,
    /// Inbound channel-layer observation (debounce/enrich/route) carried into
    /// the turn for observability. `None` for non-dispatch paths.
    pub channel_obs: Option<ChannelObservation>,
    /// Entity chips attached by the web composer (`metadata.extra["mentions"]`
    /// of the routed message), forwarded so the engine can inject the hidden
    /// per-turn mentions block. `None` for paths without chips.
    pub mentions: Option<serde_json::Value>,
}

/// Resolve the effective concrete model ID for a session: the session's
/// explicit pin first, then the bound agent's configured model, else `None`
/// (caller falls back to the global default via the model router's fallback
/// chains).
pub(crate) async fn resolve_session_model(
    state: &Arc<GatewayState>,
    session_id: &str,
    agent_id: &str,
) -> Option<String> {
    if let Some(ref store) = state.agents.store {
        if let Ok(Some(ps)) = store.load_session(session_id).await {
            if let Some(m) = ps.metadata.model.filter(|m| !m.is_empty()) {
                return Some(m);
            }
        }
    }
    state
        .config
        .read()
        .await
        .agent_models
        .get(agent_id)
        .cloned()
}

/// Send a single message to an agent via the ACP controller.
///
/// This routes execution through the centralized ACP actor queue,
/// enabling per-session serial processing and runtime controls
/// (pause / resume / step / cancel).
/// The hosts of every `scheme://…` URL in the text, lowercased and without
/// userinfo or port.
///
/// Deliberately literal — no URL parser and no scheme allowlist. The question
/// is whether the user pasted a link to `linear.app`, not whether the link is
/// well-formed, so anything after `://` up to the next delimiter counts.
fn mentioned_hosts(text: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        rest = &rest[at + 3..];
        let end = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | '>' | ')' | ',')
            })
            .unwrap_or(rest.len());
        let authority = &rest[..end];
        let host = authority
            .rsplit('@')
            .next()
            .unwrap_or(authority)
            .split(':')
            .next()
            .unwrap_or(authority)
            .to_lowercase();
        if !host.is_empty() {
            hosts.push(host);
        }
        rest = &rest[end..];
    }
    hosts
}

/// Whether a mentioned host names `suggested` or a subdomain of it.
fn host_matches(mentioned: &str, suggested: &str) -> bool {
    let suggested = suggested.trim().to_lowercase();
    !suggested.is_empty()
        && (mentioned == suggested || mentioned.ends_with(&format!(".{suggested}")))
}

/// Connectors the catalog says fit this request, matched on its own `suggest`
/// hints — keywords against the text, hosts against any URL in it.
///
/// Advice, not capability: none of these is connected, and the block the agent
/// receives says so. Matching is literal on both sides: a connector should
/// surface when the user names the thing it is for or links to it, not on a
/// guess about what they meant.
async fn suggested_connectors(state: &Arc<GatewayState>, text: &str) -> Vec<String> {
    /// Three is enough to be useful and few enough to stay advice.
    const MAX_SUGGESTIONS: usize = 3;

    if text.trim().is_empty() {
        return Vec::new();
    }
    let Ok(Some(doc)) = state.tools.connector_manager.cached_catalog().await else {
        return Vec::new();
    };
    let lowered = text.to_lowercase();
    let hosts = mentioned_hosts(text);

    let mut out = Vec::new();
    for entry in &doc.connectors {
        if out.len() >= MAX_SUGGESTIONS {
            break;
        }
        let Some(suggest) = entry
            .connector_extra
            .as_ref()
            .and_then(|extra| extra.get("suggest"))
        else {
            continue;
        };

        let keyword_hit = suggest
            .get("keywords")
            .and_then(|keywords| keywords.as_array())
            .is_some_and(|keywords| {
                keywords.iter().filter_map(|k| k.as_str()).any(|keyword| {
                    !keyword.trim().is_empty() && lowered.contains(&keyword.to_lowercase())
                })
            });
        let host_hit = suggest
            .get("hosts")
            .and_then(|suggested| suggested.as_array())
            .is_some_and(|suggested| {
                suggested
                    .iter()
                    .filter_map(|h| h.as_str())
                    .any(|suggested| hosts.iter().any(|host| host_matches(host, suggested)))
            });

        if keyword_hit || host_hit {
            out.push(if entry.display_name.is_empty() {
                entry.id.clone()
            } else {
                entry.display_name.clone()
            });
        }
    }
    out
}

pub(crate) async fn send_to_agent(state: &Arc<GatewayState>, dispatch: AgentDispatch) {
    let AgentDispatch {
        ref agent_id,
        ref session_id,
        ref message,
        ref user_id,
        ref channel,
        think_level,
        queue_mode,
        channel_obs,
        mentions,
    } = dispatch;

    // UserPromptSubmit gate: a configured shell hook can block a message
    // before it reaches the agent. A blocked message must never trigger an
    // on-demand spawn, broadcast a Processing status, or reach the queue —
    // it is dropped here with a chat.error to the caller.
    if let Some(reason) = state
        .infra
        .shell_hooks
        .check_user_prompt(session_id, user_id, message, channel)
        .await
    {
        if let Err(e) = state.events.tx.send(GatewayEvent::ProcessingError {
            session_id: session_id.to_string(),
            agent_id: agent_id.to_string(),
            message: reason,
            code: None,
        }) {
            debug!("No receivers for ProcessingError event: {}", e);
        }
        return;
    }

    // Pre-read directive settings so the progress callback does not need to
    // capture the runtime_settings Arc across await boundaries.
    let (reasoning_vis, verbose_mode) = {
        let settings = state.infra.runtime_settings.read().await;
        (
            settings
                .get("reasoning.visibility")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            settings
                .get("verbose.mode")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        )
    };

    let agent_handle = {
        let agents = state.agents.agents.read().await;
        match agents.get(agent_id).cloned() {
            Some(h) => {
                drop(agents);
                h
            }
            None => {
                drop(agents);
                // Agent not yet spawned — try on-demand spawn from personality registry.
                let personality = {
                    let registry = state.agents.registry.read().await;
                    registry.get(agent_id).cloned()
                };
                let Some(personality) = personality else {
                    error!("Agent {} not found in registry for session {}", agent_id, session_id);
                    return;
                };

                let config = personality.to_agent_config();
                info!(
                    "On-demand spawning agent '{}' from personality (dispatch, session={})",
                    agent_id, session_id
                );

                if let Err(e) = crate::gateway::agent_spawn::spawn_agent_inner(
                    state.clone(),
                    agent_id.to_string(),
                    config,
                )
                .await
                {
                    error!("Failed to on-demand spawn agent {}: {}", agent_id, e);
                    return;
                }

                // Wait briefly for the handle to appear (concurrent spawn may have finished).
                let mut handle = None;
                for _ in 0..10 {
                    let agents = state.agents.agents.read().await;
                    handle = agents.get(agent_id).cloned();
                    drop(agents);
                    if handle.is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                match handle {
                    Some(h) => h,
                    None => {
                        error!("Agent {} spawned but handle never appeared", agent_id);
                        return;
                    }
                }
            }
        }
    };

    // Apply thinking config from runtime settings, scoped to this conversation.
    // Keyed by session so a concurrent session on the same shared agent is not
    // overwritten — and so a change to `think.level` affects only turns that
    // start after it, not every in-flight turn on the agent.
    let extra = think_level.and_then(|level| {
        let budget = match level.as_str() {
            "minimal" => 1024u32,
            "low" => 4096u32,
            "medium" => 16000u32,
            "high" => 32000u32,
            _ => return None,
        };
        Some(serde_json::json!({ "thinking": { "type": "enabled", "budget_tokens": budget } }))
    });
    agent_handle.agent.set_extra_params(session_id, extra).await;

    // Resolve the per-session model binding (session pin -> agent binding ->
    // global default) and apply it scoped to this conversation so concurrent
    // sessions on this shared agent do not interfere.
    let session_model = resolve_session_model(state, session_id, agent_id).await;
    agent_handle
        .agent
        .set_session_model(session_id, session_model)
        .await;

    // Check queue mode and apply interrupt behavior if needed
    if queue_mode.as_deref() == Some("interrupt") {
        if let Err(e) = state.agents.acp.cancel(session_id.to_string()).await {
            warn!("Failed to cancel ACP session {}: {}", session_id, e);
        }
    }

    let mut incoming_msg = crate::channels::IncomingMessage::new(
        user_id.to_string(),
        session_id.to_string(),
        message.to_string(),
    )
    .with_provenance(crate::channels::InputProvenance::ExternalUser {
        channel: channel.to_string(),
        is_direct: true,
    });

    // Carry the channel-layer observation into the turn via the message's
    // extra metadata; the agent drains it onto the turn record.
    if let Some(obs) = channel_obs {
        incoming_msg.metadata.extra.insert(
            "channel_observation".to_string(),
            serde_json::to_value(obs).unwrap_or(serde_json::Value::Null),
        );
    }

    // Re-attach composer chips: this function rebuilds the IncomingMessage
    // from bare dispatch fields, so the routed message's extra metadata would
    // otherwise be lost here (same mechanism as channel_observation above).
    if let Some(m) = mentions {
        incoming_msg
            .metadata
            .extra
            .insert("mentions".to_string(), m);
    }

    // Connectors the catalog's own hints match to this request. Carried in the
    // same hidden block the composer chips use, so it reaches the model without
    // entering the transcript and without touching the cached system prompt.
    let suggested = suggested_connectors(state, &incoming_msg.content).await;
    if !suggested.is_empty() {
        let mut merged = incoming_msg
            .metadata
            .extra
            .get("mentions")
            .and_then(|v| serde_json::from_value::<crate::channels::Mentions>(v.clone()).ok())
            .unwrap_or_default();
        merged.connectors = suggested;
        if let Ok(value) = serde_json::to_value(&merged) {
            incoming_msg
                .metadata
                .extra
                .insert("mentions".to_string(), value);
        }
    }

    // Broadcast processing status
    if let Err(e) = state.events.tx.send(GatewayEvent::AgentStatus {
        agent_id: agent_id.to_string(),
        status: AgentStatus::Processing {
            session_id: session_id.to_string(),
        },
    }) {
        debug!("No receivers for AgentStatus event: {}", e);
    }

    // The gateway's own record that this conversation has a turn in flight.
    // A client cannot know this on its own — a reload mid-turn leaves it with
    // no local run state — so `sessions.status`/`sessions.list` answer from
    // here and the live view can say "running" instead of looking stopped.
    state.agents.mark_turn_started(session_id).await;

    // Build progress callback that forwards events to gateway subscribers
    let event_tx = state.events.tx.clone();
    let progress_session = session_id.to_string();
    let progress_agent = agent_id.to_string();
    let progress_channel = channel.to_string();
    let progress_cb: crate::agent::ProgressCallback = Arc::new(move |event| {
        let tx = event_tx.clone();
        let reasoning_vis = reasoning_vis.clone();
        let verbose_mode = verbose_mode.clone();
        let sid = progress_session.clone();
        let aid = progress_agent.clone();
        let _ch = progress_channel.clone();
        Box::pin(async move {
            match event {
                crate::agent::ProgressEvent::Started => {
                    if let Err(e) = tx.send(GatewayEvent::AgentStatus {
                        agent_id: aid.clone(),
                        status: AgentStatus::Processing { session_id: sid.clone() },
                    }) {
                        debug!("No receivers for AgentStatus event: {}", e);
                    }
                }
                crate::agent::ProgressEvent::Generating { content } => {
                    // Skip reasoning events if visibility is off
                    if reasoning_vis.as_deref() == Some("off") {
                        return;
                    }
                    // Only emit thinking events when there's actual content
                    if let Some(ref thinking) = content {
                        if !thinking.is_empty() {
                            if let Err(e) = tx.send(GatewayEvent::Thinking {
                                session_id: sid.clone(),
                                agent_id: aid.clone(),
                                content: Some(thinking.clone()),
                            }) {
                                debug!("No receivers for Thinking event: {}", e);
                            }
                        }
                    }
                }
                crate::agent::ProgressEvent::ContentDelta { text } => {
                    if let Err(e) = tx.send(GatewayEvent::ContentDelta {
                        session_id: sid.clone(),
                        agent_id: aid.clone(),
                        delta: text,
                    }) {
                        debug!("No receivers for ContentDelta event: {}", e);
                    }
                }
                crate::agent::ProgressEvent::ToolCalling { name, arguments } => {
                    // Skip tool events if verbose is off
                    if verbose_mode.as_deref() == Some("off") {
                        return;
                    }
                    if let Err(e) = tx.send(GatewayEvent::ToolCalling {
                        session_id: sid.clone(),
                        agent_id: aid.clone(),
                        tool_name: name.clone(),
                        arguments: arguments.clone(),
                    }) {
                        debug!("No receivers for ToolCalling event: {}", e);
                    }
                }
                crate::agent::ProgressEvent::ToolResult { name, result, data, .. } => {
                    // Skip tool events if verbose is off
                    if verbose_mode.as_deref() == Some("off") {
                        return;
                    }
                    // In compact verbose mode, truncate long results
                    let result = if verbose_mode.as_deref() == Some("compact") {
                        if result.len() > 500 {
                            format!("{}... (truncated)", &result[..500])
                        } else {
                            result
                        }
                    } else {
                        result
                    };
                    if let Err(e) = tx.send(GatewayEvent::ToolResult {
                        session_id: sid.clone(),
                        agent_id: aid.clone(),
                        tool_name: name.clone(),
                        result,
                        data,
                    }) {
                        debug!("No receivers for ToolResult event: {}", e);
                    }
                }
                crate::agent::ProgressEvent::ToolResultDelta { .. } => {
                    // Streaming tool chunks are accumulated locally and emitted
                    // as a final ToolResult event; no per-chunk gateway event
                    // yet.
                }
                crate::agent::ProgressEvent::Completed { response, turn_id, usage } => {
                    if let Err(e) = tx.send(GatewayEvent::Completed {
                        session_id: sid.clone(),
                        agent_id: aid.clone(),
                        response,
                        turn_id,
                        usage,
                    }) {
                        debug!("No receivers for Completed event: {}", e);
                    }
                }
                crate::agent::ProgressEvent::RoundUsage { usage } => {
                    if let Err(e) = tx.send(GatewayEvent::AgentUsage {
                        session_id: sid.clone(),
                        agent_id: aid.clone(),
                        usage,
                    }) {
                        debug!("No receivers for AgentUsage event: {}", e);
                    }
                }
                crate::agent::ProgressEvent::Error { message } => {
                    if let Err(e) = tx.send(GatewayEvent::ProcessingError {
                        session_id: sid.clone(),
                        agent_id: aid.clone(),
                        message,
                        code: None,
                    }) {
                        debug!("No receivers for ProcessingError event: {}", e);
                    }
                }
            }
        })
    });

    // Route through ACP for serialized execution
    match state
        .agents
        .acp
        .execute_session_with_progress(agent_handle.agent.clone(), incoming_msg, progress_cb)
        .await
    {
        Ok(mut outgoing) => {
            // Apply reasoning visibility filter
            let reasoning_vis = {
                let s = state.infra.runtime_settings.read().await;
                s.get("reasoning.visibility")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            };
            if reasoning_vis.as_deref() == Some("off") {
                outgoing.reasoning_content = None;
            }

            // Accumulate usage statistics (minimal write-lock hold)
            if let Some(ref usage) = outgoing.usage {
                {
                    let mut settings = state.infra.runtime_settings.write().await;
                    let current_tokens = settings
                        .get("usage.tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let total_tokens = usage.prompt_tokens as u64 + usage.completion_tokens as u64;
                    settings.insert(
                        "usage.tokens".to_string(),
                        serde_json::json!(current_tokens + total_tokens),
                    );
                    let current_calls = settings
                        .get("usage.calls")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let tool_calls = outgoing
                        .tool_calls
                        .as_ref()
                        .map(|c| c.len() as u64)
                        .unwrap_or(0);
                    settings.insert(
                        "usage.calls".to_string(),
                        serde_json::json!(current_calls + tool_calls + 1),
                    );
                }
            }

            // Generate run_id for this agent execution (run tracking)
            let run_id = uuid::Uuid::new_v4().to_string();

            // Save assistant response to persistent session history
            if let Some(ref store) = state.agents.store {
                let reasoning = outgoing.reasoning_content.as_deref();
                let tool_calls_json = outgoing
                    .tool_calls
                    .as_ref()
                    .map(|calls| serde_json::to_string(calls).unwrap_or_default());
                if let Err(e) = store
                    .append_message(&AppendMessageParams {
                        session_id,
                        role: "assistant",
                        content: &outgoing.content,
                        reasoning_content: reasoning,
                        tool_calls_json: tool_calls_json.as_deref(),
                        transcript_id: Some(session_id),
                        run_id: Some(&run_id),
                        ..Default::default()
                    })
                    .await
                {
                    warn!("Failed to save assistant message to session history: {}", e);
                }

                // Auto-name session from first assistant response if no name yet
                if let Ok(existing) = store.get_session_name(session_id).await {
                    if existing.is_none() {
                        let name = extract_session_name(&outgoing.content);
                        if let Err(e) = store.set_session_name(session_id, &name).await {
                            warn!("Failed to save session name: {}", e);
                        } else {
                            info!("Session {} auto-named: '{}'", session_id, name);
                            if let Err(e) = state.events.tx.send(GatewayEvent::SessionRenamed {
                                session_id: session_id.to_string(),
                                name: name.clone(),
                            }) {
                                debug!("No receivers for SessionRenamed event: {}", e);
                            }
                        }
                    }
                }
            }
            if let Err(e) = state.events.tx.send(GatewayEvent::AgentResponse {
                session_id: session_id.to_string(),
                agent_id: agent_id.to_string(),
                content: outgoing.content.clone(),
                channel: channel.to_string(),
                conversation_id: session_id.to_string(),
                usage: outgoing.usage,
            }) {
                debug!("No receivers for AgentResponse event: {}", e);
            }

            // Channel reply leg: hand the final answer to the outbound
            // pipeline so it reaches the channel the message came from
            // (canvas → sse → reply dispatch → side effects). Without this,
            // a channel user's message is processed but the reply never
            // leaves the gateway — WS clients receive it only as the
            // AgentResponse event above.
            //
            // Gated on the channel actually being registered in the reply
            // dispatcher: WS-originated conversations carry channel "web"
            // and have no such channel — their reply is the event above, and
            // dispatching would only log ChannelNotFound per turn.
            let channels = state.channels.reply_dispatcher.list_channels().await;
            if channels.iter().any(|c| c == &channel.to_string()) {
                let outbound_ctx = {
                    let cfg = state.config.read().await;
                    crate::outbound::OutboundContext {
                        session_id: session_id.to_string(),
                        // The platform id when this session arrived over a
                        // webhook channel — the value its handler recorded so
                        // the reply could be addressed. `None` for the built-in
                        // surfaces, whose conversation *is* the session.
                        conversation_id: {
                            let sessions = state.channels.session_channels.read().await;
                            sessions.get(session_id).map(|(_, cid)| cid.clone())
                        },
                        channel: channel.to_string(),
                        agent_id: agent_id.to_string(),
                        raw_output: outgoing.content,
                        tool_calls: outgoing.tool_calls.unwrap_or_default(),
                        usage: outgoing.usage,
                        side_effects: vec![],
                        model_name: Some(cfg.model.clone()),
                        model_provider: Some(cfg.model_provider.clone()),
                        reasoning_content: outgoing.reasoning_content,
                    }
                };
                let outbound_result = state.pipelines.outbound.process(outbound_ctx).await;
                if let Some(canvas_update) = outbound_result.canvas_update {
                    state
                        .tools
                        .canvas_manager
                        .apply_update(session_id, canvas_update)
                        .await;
                }
            }
        }
        Err(e) => {
            error!("ACP execution failed for agent {} session {}: {}", agent_id, session_id, e);
            let code = extract_error_code(&e);
            // The cloud relay 401 means the stored session token is dead:
            // drop it so the global cloud status flips to logged-out and the
            // UI's cloud-dependent surfaces update instead of silently
            // retrying with a credential no rotation can revive.
            if code.as_deref() == Some("cloud_login_required") {
                clear_expired_cloud_token(state).await;
            }
            if let Err(e) = state.events.tx.send(GatewayEvent::ProcessingError {
                session_id: session_id.to_string(),
                agent_id: agent_id.to_string(),
                message: format!("Execution failed: {}", e),
                code,
            }) {
                debug!("No receivers for ProcessingError event: {}", e);
            }
        }
    }

    if let Err(e) = state.events.tx.send(GatewayEvent::AgentStatus {
        agent_id: agent_id.to_string(),
        status: AgentStatus::Idle,
    }) {
        debug!("No receivers for AgentStatus event: {}", e);
    }

    // The turn is over, whichever way it ended: no client should go on
    // showing a Stop button (or waiting for a live status) for it.
    state.agents.mark_turn_finished(session_id).await;

    // Stop hook: fire-and-forget shell commands for the turn that just ended.
    state
        .infra
        .shell_hooks
        .fire_stop(session_id, agent_id, channel);
}

/// Extract a machine-readable error code from a provider failure when one
/// is recognizable. The cloud relay returns HTTP 403 with an
/// `insufficient_credits` body when the credit balance falls below the
/// overdraft floor; surfacing the code lets clients render a recharge
/// prompt instead of a generic error. Always `None` without the cloud
/// feature.
#[cfg(feature = "cloud")]
fn extract_error_code(e: &crate::error::SyscityError) -> Option<String> {
    match e {
        crate::error::SyscityError::ExternalService { source, .. } => {
            if source.contains("insufficient_credits") {
                Some("insufficient_credits".to_string())
            } else if source.contains("cloud login expired") {
                Some("cloud_login_required".to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

#[cfg(not(feature = "cloud"))]
fn extract_error_code(_e: &crate::error::SyscityError) -> Option<String> {
    None
}

/// The cloud relay 401 means the stored session token is dead: drop it so
/// the global cloud status flips to logged-out and the UI's
/// cloud-dependent surfaces update instead of silently retrying with a
/// credential no rotation can revive.
#[cfg(feature = "cloud")]
async fn clear_expired_cloud_token(state: &Arc<GatewayState>) {
    if let Err(clear_err) = crate::cloud::session::clear_token(&state.secrets).await {
        warn!("Failed to clear the expired cloud session token: {clear_err}");
    }
}

#[cfg(not(feature = "cloud"))]
async fn clear_expired_cloud_token(_state: &Arc<GatewayState>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::session_store::SessionMetadata;
    use crate::gateway::state_tests::{make_test_state, make_test_state_with_store};
    use crate::gateway::GatewayConfig;

    /// Persist a session row with the given pinned model (if any) for `session_id`.
    async fn seed_session(state: &GatewayState, session_id: &str, model: Option<&str>) {
        let store = state.agents.store.as_ref().expect("store wired in");
        let mut meta = SessionMetadata::new(session_id, "default", "web", "u1");
        meta.model = model.map(String::from);
        store
            .save_session(session_id, &meta, "{}")
            .await
            .expect("save session");
    }

    #[tokio::test]
    async fn resolve_uses_session_pin_over_agent_binding() {
        let state = Arc::new(make_test_state_with_store(GatewayConfig::default()).await);
        seed_session(&state, "s1", Some("alt")).await;
        {
            let mut config = state.config.write().await;
            let cfg = Arc::make_mut(&mut config);
            cfg.agent_models
                .insert("default".into(), "agent-model".into());
        }
        let resolved = resolve_session_model(&state, "s1", "default").await;
        assert_eq!(resolved.as_deref(), Some("alt"));
    }

    #[tokio::test]
    async fn resolve_falls_back_to_agent_binding_when_no_pin() {
        let state = Arc::new(make_test_state_with_store(GatewayConfig::default()).await);
        seed_session(&state, "s1", None).await;
        {
            let mut config = state.config.write().await;
            let cfg = Arc::make_mut(&mut config);
            cfg.agent_models
                .insert("default".into(), "agent-model".into());
        }
        let resolved = resolve_session_model(&state, "s1", "default").await;
        assert_eq!(resolved.as_deref(), Some("agent-model"));
    }

    #[tokio::test]
    async fn resolve_ignores_empty_pin_and_falls_back() {
        let state = Arc::new(make_test_state_with_store(GatewayConfig::default()).await);
        seed_session(&state, "s1", Some("")).await;
        {
            let mut config = state.config.write().await;
            let cfg = Arc::make_mut(&mut config);
            cfg.agent_models
                .insert("default".into(), "agent-model".into());
        }
        let resolved = resolve_session_model(&state, "s1", "default").await;
        assert_eq!(resolved.as_deref(), Some("agent-model"));
    }

    #[tokio::test]
    async fn resolve_returns_none_when_neither_bound() {
        let state = Arc::new(make_test_state_with_store(GatewayConfig::default()).await);
        seed_session(&state, "s1", None).await;
        let resolved = resolve_session_model(&state, "s1", "default").await;
        assert_eq!(resolved, None);
    }

    #[tokio::test]
    async fn resolve_without_store_uses_agent_binding() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        {
            let mut config = state.config.write().await;
            let cfg = Arc::make_mut(&mut config);
            cfg.agent_models
                .insert("default".into(), "agent-model".into());
        }
        let resolved = resolve_session_model(&state, "s1", "default").await;
        assert_eq!(resolved.as_deref(), Some("agent-model"));
    }

    fn routed_msg(
        agent_id: &str,
        session: &str,
        queue_mode: crate::inbound::QueueMode,
        suppress_delivery: bool,
    ) -> crate::inbound::RoutedMessage {
        let incoming = crate::channels::IncomingMessage::new(
            "u1".to_string(),
            session.to_string(),
            "hello".to_string(),
        )
        .with_provenance(crate::channels::InputProvenance::ExternalUser {
            channel: "web".to_string(),
            is_direct: true,
        });
        crate::inbound::RoutedMessage {
            incoming,
            agent_id: agent_id.to_string(),
            workspace_id: None,
            queue_mode,
            suppress_delivery,
            media_results: None,
            envelope_context: None,
        }
    }

    #[test]
    fn extract_session_name_strips_markdown() {
        assert_eq!(extract_session_name("# **Hello** `world`"), "Hello world");
    }

    #[test]
    fn extract_session_name_keeps_six_words() {
        assert_eq!(
            extract_session_name("one two three four five six seven"),
            "one two three four five six"
        );
    }

    /// The catalog's own `suggest` keywords drive the per-turn connector advice.
    #[tokio::test]
    async fn suggested_connectors_match_the_request_text() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/catalog.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "version": 1,
                "connectors": [
                    { "id": "linear", "version": "1.0.0", "display_name": "Linear",
                      "type": "connector", "kind": "cloud", "visibility": "public",
                      "source": { "type": "mcp", "url": "https://example.test/mcp" },
                      "connector_extra": { "suggest": { "keywords": ["issue tracking", "backlog"], "hosts": ["linear.app"] } } },
                    { "id": "figma", "version": "1.0.0", "display_name": "Figma",
                      "type": "connector", "kind": "cloud", "visibility": "public",
                      "source": { "type": "mcp", "url": "https://example.test/mcp2" },
                      "connector_extra": { "suggest": { "keywords": ["design file"] } } },
                    { "id": "plain", "version": "1.0.0", "display_name": "Plain",
                      "type": "connector", "kind": "cloud", "visibility": "public",
                      "source": { "type": "mcp", "url": "https://example.test/mcp3" } },
                ]
            })))
            .mount(&server)
            .await;

        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        state
            .tools
            .connector_manager
            .sync_catalog(&format!("{}/catalog.json", server.uri()), None)
            .await
            .expect("sync the mock catalog");

        assert_eq!(
            suggested_connectors(&state, "please file these in our backlog").await,
            vec!["Linear".to_string()]
        );
        // Nothing matches, and an entry with no hints can never match.
        assert!(suggested_connectors(&state, "what is the weather")
            .await
            .is_empty());
        // Case-insensitive, and two hits come back in catalog order.
        let both = suggested_connectors(&state, "Backlog and DESIGN FILE").await;
        assert_eq!(both, vec!["Linear".to_string(), "Figma".to_string()]);

        // A URL matches on its host, including a subdomain, userinfo and port.
        for text in [
            "see https://linear.app/team/eng for context",
            "https://www.linear.app/team/x",
            "https://user:pw@linear.app:8443/x",
        ] {
            assert_eq!(
                suggested_connectors(&state, text).await,
                vec!["Linear".to_string()],
                "{text}"
            );
        }

        // Naming the host without a URL is not a link, and a lookalike domain
        // must not match `linear.app`.
        assert!(suggested_connectors(&state, "we use linear.app internally")
            .await
            .is_empty());
        assert!(suggested_connectors(&state, "https://notlinear.app/x")
            .await
            .is_empty());
    }

    #[test]
    fn extract_session_name_empty_returns_new_session() {
        assert_eq!(extract_session_name(""), "New Session");
    }

    #[test]
    fn extract_session_name_truncates_long() {
        let long = "a".repeat(60);
        let name = extract_session_name(&long);
        assert!(name.ends_with("..."));
        assert!(name.len() <= 43);
    }

    #[tokio::test]
    async fn dispatch_suppressed_delivery_returns_early() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        dispatch_routed_message(
            &state,
            routed_msg("default", "s1", crate::inbound::QueueMode::Normal, true),
        )
        .await;
        let buffers = state.agents.message_buffer.read().await;
        assert!(buffers.is_empty());
    }

    #[tokio::test]
    async fn dispatch_normal_unknown_agent_noop() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        // Agent is neither spawned nor in the personality registry: the
        // dispatch logs an error and returns without spawning.
        dispatch_routed_message(
            &state,
            routed_msg("ghost", "s1", crate::inbound::QueueMode::Normal, false),
        )
        .await;
        let agents = state.agents.agents.read().await;
        assert!(agents.is_empty());
    }

    #[tokio::test]
    async fn dispatch_interrupt_unknown_agent_noop() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        dispatch_routed_message(
            &state,
            routed_msg("ghost", "s1", crate::inbound::QueueMode::Interrupt, false),
        )
        .await;
        let buffers = state.agents.message_buffer.read().await;
        assert!(buffers.is_empty());
    }

    #[tokio::test]
    async fn dispatch_collect_empty_buffer_sends() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        dispatch_routed_message(
            &state,
            routed_msg("ghost", "s1", crate::inbound::QueueMode::Collect, false),
        )
        .await;
    }

    #[tokio::test]
    async fn dispatch_follow_up_flushes_after_five_messages() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        for _ in 0..5 {
            dispatch_routed_message(
                &state,
                routed_msg("ghost", "s1", crate::inbound::QueueMode::FollowUp, false),
            )
            .await;
        }
        // The fifth message forces a flush; the buffer must be drained.
        let buffers = state.agents.message_buffer.read().await;
        assert!(buffers.get("s1").map(|b| b.is_empty()).unwrap_or(true));
    }

    #[tokio::test]
    async fn flush_session_buffer_empty_is_noop() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        flush_session_buffer(&state, "default", "s1", None, None).await;
        let buffers = state.agents.message_buffer.read().await;
        assert!(buffers.is_empty());
    }

    // ── channel answers ──────────────────────────────────────────────────

    /// A message a channel user sends must be able to resolve a tool approval
    /// their agent is blocked on. Without this an agent whose human is on WeCom
    /// stalls to the 300 s timeout the first time a gate fires.
    fn channel_message(session: &str, user: &str, text: &str) -> crate::channels::IncomingMessage {
        crate::channels::IncomingMessage::new(user, session, text)
            .with_provenance(crate::channels::InputProvenance::ExternalUser {
                channel: "wecom".to_string(),
                is_direct: true,
            })
            .with_channel_instance("wecom")
    }

    fn approval_prompt(id: &str) -> crate::gateway::channel_answers::PendingPrompt {
        crate::gateway::channel_answers::PendingPrompt {
            kind: crate::gateway::channel_answers::PromptKind::Approval,
            id: id.into(),
            options: vec![],
            free_text: false,
        }
    }

    #[tokio::test]
    async fn channel_yes_resolves_a_pending_approval() {
        use crate::tools::approval::{ApprovalDecision, PendingApproval};

        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let (tx, rx) = tokio::sync::oneshot::channel();
        state
            .tools
            .approval_queue
            .submit(
                PendingApproval::new("ap-1", "shell", serde_json::json!({}), "alice")
                    .with_response_tx(tx),
            )
            .await;
        state
            .channels
            .channel_answers
            .record("session-1", "wecom", approval_prompt("ap-1"))
            .await;

        let consumed =
            answer_pending_prompt(&state, &channel_message("session-1", "alice", "yes")).await;
        assert!(consumed, "an approval answer must not reach the model");
        assert!(state.channels.channel_answers.is_empty().await);
        // The decision reached the blocked tool, not just the queue table.
        assert_eq!(rx.await.expect("decision delivered"), ApprovalDecision::Approve);
    }

    /// A `no` denies rather than approves.
    #[tokio::test]
    async fn channel_no_denies_a_pending_approval() {
        use crate::tools::approval::{ApprovalDecision, PendingApproval};

        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let (tx, rx) = tokio::sync::oneshot::channel();
        state
            .tools
            .approval_queue
            .submit(
                PendingApproval::new("ap-5", "shell", serde_json::json!({}), "alice")
                    .with_response_tx(tx),
            )
            .await;
        state
            .channels
            .channel_answers
            .record("session-1", "wecom", approval_prompt("ap-5"))
            .await;

        assert!(answer_pending_prompt(&state, &channel_message("session-1", "alice", "no")).await);
        assert!(matches!(rx.await.expect("decision delivered"), ApprovalDecision::Deny { .. }));
    }

    /// An unrelated remark mid-prompt is an ordinary message: the prompt must
    /// survive it, or a person loses the question by saying anything else.
    #[tokio::test]
    async fn unrelated_channel_text_leaves_the_prompt_pending() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        state
            .channels
            .channel_answers
            .record("session-1", "wecom", approval_prompt("ap-2"))
            .await;

        let consumed =
            answer_pending_prompt(&state, &channel_message("session-1", "alice", "what's up?"))
                .await;
        assert!(!consumed);
        assert_eq!(state.channels.channel_answers.len().await, 1);
    }

    /// A prompt recorded for one session must not be answerable from another —
    /// two people (or two bots) asking concurrently must not settle each
    /// other's questions.
    #[tokio::test]
    async fn prompts_are_scoped_to_their_session() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        state
            .channels
            .channel_answers
            .record("session-alice", "wecom", approval_prompt("ap-3"))
            .await;

        let consumed =
            answer_pending_prompt(&state, &channel_message("session-bob", "bob", "yes")).await;
        assert!(!consumed);
        assert_eq!(state.channels.channel_answers.len().await, 1);
    }

    /// An answer arriving on a different channel must not resolve the prompt:
    /// the same session key can exist on two bridges (a proxy deployment, a
    /// test), and only the channel the question was posted to may answer it.
    #[tokio::test]
    async fn an_answer_from_another_channel_does_not_resolve_the_prompt() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        state
            .channels
            .channel_answers
            .record("session-1", "wecom", approval_prompt("ap-6"))
            .await;

        let elsewhere = crate::channels::IncomingMessage::new("alice", "session-1", "yes")
            .with_provenance(crate::channels::InputProvenance::ExternalUser {
                channel: "telegram".to_string(),
                is_direct: true,
            })
            .with_channel_instance("telegram");
        assert!(!answer_pending_prompt(&state, &elsewhere).await);
        assert_eq!(state.channels.channel_answers.len().await, 1);
    }

    /// A free-text `ask` takes the reply verbatim.
    #[tokio::test]
    async fn free_text_ask_answer_is_applied() {
        use crate::gateway::channel_answers::{PendingPrompt, PromptKind};
        use crate::tools::ask_user::{AskRequest, PendingQuestion};

        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let (tx, rx) = tokio::sync::oneshot::channel();
        state
            .tools
            .ask_queue
            .submit(PendingQuestion {
                request: AskRequest {
                    id: "ask-9".into(),
                    conversation_id: "session-1".into(),
                    question: "Which city?".into(),
                    options: vec![],
                    required: true,
                    default: None,
                },
                response_tx: Some(tx),
            })
            .await;
        state
            .channels
            .channel_answers
            .record(
                "session-1",
                "wecom",
                PendingPrompt {
                    kind: PromptKind::Ask,
                    id: "ask-9".into(),
                    options: vec![],
                    free_text: true,
                },
            )
            .await;

        let consumed =
            answer_pending_prompt(&state, &channel_message("session-1", "alice", "Berlin")).await;
        assert!(consumed);
        assert!(state.channels.channel_answers.is_empty().await);
        assert_eq!(rx.await.expect("answer delivered"), "Berlin");
    }

    /// Internal traffic has no channel identity, so it can never answer a
    /// prompt — even one recorded for the very same session.
    #[tokio::test]
    async fn internal_traffic_cannot_answer_a_prompt() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        state
            .channels
            .channel_answers
            .record("session-1", "wecom", approval_prompt("ap-4"))
            .await;

        // Spelled out rather than left to `Default`: the default provenance is
        // an external user, so a message that merely forgot to say it was
        // internal would pass this gate. That fail-open is worth its own
        // investigation, but it must not hide here.
        let internal = crate::channels::IncomingMessage::new("alice", "session-1", "yes")
            .with_provenance(crate::channels::InputProvenance::InternalSystem {
                source: "cron".to_string(),
            });
        assert!(!answer_pending_prompt(&state, &internal).await);
        assert_eq!(state.channels.channel_answers.len().await, 1);
    }

    // ── per-conversation dispatch lanes ─────────────────────────────────

    /// Two conversations on one agent run at the same time.
    ///
    /// With the single routed worker, the second message could not start until
    /// the first turn finished — one slow turn (a streamed reply, a slow tool)
    /// held everybody else. That was the whole point of per-conversation
    /// lanes, so it is what this asserts: the second lane reaches the middle
    /// of its turn while the first is still parked in the middle of its own.
    #[tokio::test]
    async fn lanes_run_two_conversations_at_the_same_time() {
        let lanes = new_lanes();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        // Each lane's turn parks until both have started, so the test fails on
        // a timeout rather than passing by luck if they are serialized.
        let both_started = Arc::new(tokio::sync::Notify::new());
        let started = Arc::new(AtomicUsize::new(0));

        let mut senders = Vec::new();
        let mut lanes_running = Vec::new();
        for session in ["s-a", "s-b"] {
            let (tx, rx) = mpsc::channel::<crate::inbound::RoutedMessage>(LANE_QUEUE_DEPTH);
            lanes
                .senders
                .lock()
                .await
                .insert(session.to_string(), tx.clone());
            senders.push(tx);

            let in_flight = in_flight.clone();
            let peak = peak.clone();
            let both_started = both_started.clone();
            let started = started.clone();
            let lanes_for_task = lanes.clone();
            let session = session.to_string();
            // A bare test task: nothing to shut down, and its result is
            // asserted through the atomics the closure updates.
            let lane = tokio::spawn(async move {
                run_lane(&lanes_for_task, &session, rx, LANE_IDLE, move |_routed| {
                    let in_flight = in_flight.clone();
                    let peak = peak.clone();
                    let both_started = both_started.clone();
                    let started = started.clone();
                    async move {
                        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        if started.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                            both_started.notify_waiters();
                        }
                        // Hold the turn until the other lane has started, or
                        // give up after a grace period so a serialized
                        // implementation fails instead of hanging.
                        if timeout(Duration::from_secs(2), both_started.notified())
                            .await
                            .is_err()
                        {
                            debug!("the other lane did not start in time");
                        }
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                    }
                })
                .await;
            });
            lanes_running.push(lane);
        }

        // Both lanes are already registered above, so deliver straight onto
        // them — the ordering under test is the lane's, not `deliver_to_lane`'s.
        senders[0]
            .send(routed_msg("default", "s-a", crate::inbound::QueueMode::Normal, false))
            .await
            .expect("lane s-a accepts the message");
        senders[1]
            .send(routed_msg("default", "s-b", crate::inbound::QueueMode::Normal, false))
            .await
            .expect("lane s-b accepts the message");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while peak.load(Ordering::SeqCst) < 2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "the two conversations must be in their turns at the same time"
        );

        // The assertions above are the test's result. Tear down like shutdown
        // does — drop the map's senders, then the lane's own `rx` sees the
        // channel closed and ends — rather than leaving two parked tasks.
        lanes.senders.lock().await.clear();
        drop(senders);
        for lane in lanes_running {
            timeout(Duration::from_secs(5), lane)
                .await
                .expect("a lane must end once its senders are gone")
                .expect("a lane must not panic");
        }
    }

    /// One conversation's messages are dispatched one at a time, in order.
    ///
    /// Per-conversation parallelism must not become per-message parallelism: a
    /// second message for the same conversation is the next turn, and the
    /// agent's thread for that conversation would be corrupted by two turns
    /// writing it at once.
    #[tokio::test]
    async fn lanes_dispatch_one_conversation_in_order() {
        let lanes = new_lanes();
        let (tx, rx) = mpsc::channel::<crate::inbound::RoutedMessage>(LANE_QUEUE_DEPTH);
        lanes
            .senders
            .lock()
            .await
            .insert("s-1".to_string(), tx.clone());

        let observed = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        // How many dispatches are inside the loop at once. Sequential
        // dispatch never takes this above 1; the peak is what the test reads.
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let observed_for_lane = observed.clone();
        let in_flight_for_lane = in_flight.clone();
        let peak_for_lane = peak.clone();
        let lanes_for_task = lanes.clone();
        let lane = tokio::spawn(async move {
            run_lane(&lanes_for_task, "s-1", rx, LANE_IDLE, move |routed| {
                let observed = observed_for_lane.clone();
                let in_flight = in_flight_for_lane.clone();
                let peak = peak_for_lane.clone();
                async move {
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    let content = routed.incoming.content.clone();
                    observed.lock().await.push(content);
                    // Hold the turn briefly: a parallel dispatcher would have
                    // its own dispatch overlap this window.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                }
            })
            .await;
        });

        for content in ["first", "second", "third"] {
            let mut routed = routed_msg("default", "s-1", crate::inbound::QueueMode::Normal, false);
            routed.incoming.content = content.to_string();
            tx.send(routed).await.expect("lane accepts the message");
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while observed.lock().await.len() < 3 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *observed.lock().await,
            vec![
                "first".to_string(),
                "second".to_string(),
                "third".to_string()
            ],
            "messages must be dispatched in arrival order"
        );
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "one conversation must never have two dispatches in flight"
        );

        // The lane stays parked on `rx.recv()` while the map holds a sender
        // for it. Remove the entry and drop this clone, exactly as shutdown
        // does, so the lane sees the channel close and ends instead of idling
        // out its window.
        lanes.senders.lock().await.remove("s-1");
        drop(tx);
        timeout(Duration::from_secs(5), lane)
            .await
            .expect("the lane must end once its senders are gone")
            .expect("the lane must not panic");
    }

    /// A lane with work queued does not go idle out from under it.
    ///
    /// The idle timeout can fire while a message is sitting in the queue — the
    /// lane is quiet because it has not been polled yet, not because there is
    /// nothing to do. Exiting on that timeout would drop the message along
    /// with the receiver, so the lane checks the queue before it leaves.
    #[tokio::test]
    async fn an_idle_lane_checks_its_queue_before_leaving() {
        let lanes = new_lanes();
        let (tx, rx) = mpsc::channel::<crate::inbound::RoutedMessage>(LANE_QUEUE_DEPTH);
        lanes
            .senders
            .lock()
            .await
            .insert("s-1".to_string(), tx.clone());

        let handled = Arc::new(AtomicUsize::new(0));
        let handled_for_lane = handled.clone();
        let lanes_for_task = lanes.clone();
        let lane = tokio::spawn(async move {
            run_lane(&lanes_for_task, "s-1", rx, Duration::from_millis(5), move |_routed| {
                let handled = handled_for_lane.clone();
                async move {
                    handled.fetch_add(1, Ordering::SeqCst);
                }
            })
            .await;
        });

        // Queued before the lane's first poll, so the first timeout tick lands
        // with work already waiting.
        tx.send(routed_msg("default", "s-1", crate::inbound::QueueMode::Normal, false))
            .await
            .expect("lane accepts the message");

        timeout(Duration::from_secs(5), lane)
            .await
            .expect("the lane must end once it has gone idle")
            .expect("the lane task must not panic");
        assert_eq!(
            handled.load(Ordering::SeqCst),
            1,
            "a message queued at the idle tick must be dispatched, not dropped"
        );
        assert!(
            lanes.senders.lock().await.is_empty(),
            "the lane must remove its own entry when it leaves"
        );
    }

    /// A stale sender must not evict a live lane installed after it.
    ///
    /// When a full lane's blocking send fails, the worker learns only after
    /// the await that the lane is gone. By then the lane may have gone idle
    /// and another delivery may have installed a fresh lane for the same
    /// conversation. Removing by key at that point would delete the live lane,
    /// and the next message would start a second lane dispatching alongside it
    /// — the per-conversation ordering guarantee, and a single dispatcher for
    /// one conversation, both gone.
    #[tokio::test]
    async fn a_stale_sender_does_not_evict_a_replacement_lane() {
        let lanes = new_lanes();
        let (old_tx, _old_rx) = mpsc::channel::<crate::inbound::RoutedMessage>(LANE_QUEUE_DEPTH);
        let (new_tx, _new_rx) = mpsc::channel::<crate::inbound::RoutedMessage>(LANE_QUEUE_DEPTH);

        lanes
            .senders
            .lock()
            .await
            .insert("s-1".to_string(), new_tx.clone());

        // The old sender was handed out before the replacement was installed.
        {
            let mut senders = lanes.senders.lock().await;
            remove_if_same(&mut senders, "s-1", &old_tx);
        }

        let senders = lanes.senders.lock().await;
        let current = senders.get("s-1").expect("the live lane must survive");
        assert!(current.same_channel(&new_tx), "the entry still names the replacement lane");

        // And a sender that *is* the current one may still remove it — the
        // check must not turn the normal stale-lane cleanup into a no-op.
        drop(senders);
        {
            let mut senders = lanes.senders.lock().await;
            remove_if_same(&mut senders, "s-1", &new_tx);
        }
        assert!(
            lanes.senders.lock().await.is_empty(),
            "the current sender removes its own entry"
        );
    }

    /// The whole way through: two conversations on one agent overlap inside
    /// their provider calls.
    ///
    /// The lane tests above prove the queue structure; this proves the
    /// structure reaches the agent. Each turn's provider call parks until the
    /// other has arrived, so a serialized dispatcher (the old single worker)
    /// deadlocks into the timeout instead of passing.
    #[tokio::test]
    async fn routed_messages_for_two_conversations_reach_the_provider_together() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);

        // A provider that lets both turns into its call together, then
        // answers. The barrier times out rather than hanging on a serialized
        // dispatcher.
        struct RendezvousProvider {
            arrived: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl crate::providers::Provider for RendezvousProvider {
            fn name(&self) -> &str {
                "rendezvous-test"
            }
            fn default_model(&self) -> &str {
                "test-model"
            }
            fn supports_tools(&self) -> bool {
                false
            }
            fn max_context(&self) -> usize {
                32_000
            }
            async fn complete(
                &self,
                _request: crate::providers::CompletionRequest,
            ) -> crate::Result<crate::providers::CompletionResponse> {
                self.arrived.fetch_add(1, Ordering::SeqCst);
                // Park until the other turn has also arrived, so a serialized
                // dispatcher times out instead of passing.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while self.arrived.load(Ordering::SeqCst) < 2
                    && tokio::time::Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok(crate::providers::CompletionResponse {
                    message: crate::providers::Message::assistant("done"),
                    model: self.default_model().to_string(),
                    usage: Some(crate::providers::Usage::default()),
                    finish_reason: Some("stop".to_string()),
                })
            }
            async fn stream(
                &self,
                request: crate::providers::CompletionRequest,
            ) -> crate::Result<crate::providers::CompletionStream> {
                let response = self.complete(request).await?;
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                let _ = tx.send(crate::providers::CompletionChunk {
                    content: Some(response.message.content),
                    reasoning_content: None,
                    tool_calls: None,
                    is_done: true,
                    error: None,
                    usage: None,
                });
                Ok(Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)))
            }
            async fn health_check(&self) -> crate::Result<bool> {
                Ok(true)
            }
            async fn set_credential(
                &self,
                _credential: crate::model_router::Credential,
            ) -> crate::Result<()> {
                Ok(())
            }
        }

        let arrived = Arc::new(AtomicUsize::new(0));
        let provider: Arc<dyn crate::providers::Provider> =
            Arc::new(RendezvousProvider { arrived: arrived.clone() });
        let agent = Arc::new(crate::agent::Agent::new(
            crate::agent::AgentConfig::default(),
            provider,
            Arc::new(crate::tools::ToolRegistry::new()),
        ));
        let agent_config = crate::agent::AgentConfig::default();
        let (tx, _agent_rx) = mpsc::channel(64);
        let (query_tx, _query_rx) = mpsc::channel(8);
        state.agents.agents.write().await.insert(
            "default".to_string(),
            crate::gateway::AgentHandle {
                id: "default".to_string(),
                config: agent_config.clone(),
                base_config: agent_config,
                tx,
                query_tx,
                busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                agent,
            },
        );

        let (routed_tx, routed_rx) = mpsc::channel(16);
        let worker = tokio::spawn(process_routed_messages(
            state.clone(),
            routed_rx,
            state.shutdown_token.clone(),
        ));

        routed_tx
            .send(routed_msg("default", "conv-a", crate::inbound::QueueMode::Normal, false))
            .await
            .expect("worker accepts the message");
        routed_tx
            .send(routed_msg("default", "conv-b", crate::inbound::QueueMode::Normal, false))
            .await
            .expect("worker accepts the message");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while arrived.load(Ordering::SeqCst) < 2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            arrived.load(Ordering::SeqCst),
            2,
            "both conversations must reach the provider without waiting for the other's turn to end"
        );

        // Close the inbound side first: the worker's post-shutdown drain waits
        // out its full window on a receiver that still has a sender, so leaving
        // `routed_tx` alive would make this assertion race that window.
        drop(routed_tx);
        state.shutdown_token.cancel();
        timeout(Duration::from_secs(10), worker)
            .await
            .expect("the worker must stop once shutdown is cancelled")
            .expect("the worker must not panic");
    }
}
