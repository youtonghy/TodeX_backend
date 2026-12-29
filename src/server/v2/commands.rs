use super::*;
use crate::provider::FollowUpAddOutcome;
use crate::server::read_positions;
use crate::server::ws::socket::{Outbound, SendFailure};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

/// Command types handled natively by the v2 dispatcher. Everything else on the
/// socket is a legacy `ClientMessage` (`terminal.*`, `codex.local.*`,
/// `codex.gateway.control`, `codex.mcp.*`, `codex.cloudTask.*`) dispatched
/// through the shared scoped legacy machinery.
pub(super) fn is_v2_native_command(command_type: &str) -> bool {
    matches!(
        command_type,
        "conversation.subscribe"
            | "conversation.unsubscribe"
            | "conversation.create"
            | "conversation.prompt"
            | "conversation.followUp"
            | "conversation.queue.add"
            | "conversation.queue.remove"
            | "conversation.queue.take"
            | "conversation.queue.pause"
            | "conversation.queue.clear"
            | "conversation.queue.resume"
            | "conversation.queue.list"
            | "conversation.schedule"
            | "conversation.read"
            | "conversation.retry"
            | "conversation.resume"
            | "conversation.fork"
            | "conversation.rollback"
            | "conversation.compact"
            | "conversation.goal"
            | "conversation.control"
            | "conversation.cancel"
            | "conversation.interrupt"
            | "conversation.stop"
            | "conversation.runtime.stop"
            | "conversation.backgroundTasks.stop"
            | "conversation.warm"
            | "conversation.permission.respond"
            | "mcp.list"
            | "mcp.refresh"
            | "mcp.call"
            | "server.ping"
            | "session.resume"
            | "history.encryption.get"
            | "history.recipient.register"
            | "history.recipient.revoke"
            | "history.recovery.set"
            | "history.grant.request"
            | "history.grant.list"
            | "history.grant.dismiss"
            | "history.grant.fulfill"
            | "history.keys.list"
            | "history.keys.wraps"
            | "history.keys.wrapsBatch"
            | "history.device.restore"
            | "mesh.node.get"
            | "mesh.presence.get"
            | "mesh.state.get"
            | "mesh.state.push"
            | "mesh.join.list"
            | "mesh.join.approve"
            | "mesh.join.reject"
    )
}

/// Agent desktop frames: watching the agent browser live, and the retired
/// desktop executor protocol (older desktops still send it).
pub(super) fn is_agent_desktop_frame(command_type: &str) -> bool {
    matches!(
        command_type,
        "agentBrowser.watch"
            | "agentBrowser.unwatch"
            | "executor.register"
            | "executor.result"
            | "tunnel.open"
            | "tunnel.data"
            | "tunnel.ack"
            | "tunnel.close"
    )
}

/// Live agent browser views one connection may hold.
pub(super) const MAX_BROWSER_WATCHES: usize = 8;

pub(super) fn is_v2_background_command(command_type: &str) -> bool {
    matches!(
        command_type,
        "mcp.refresh"
            | "mcp.call"
            | "conversation.control"
            | "conversation.warm"
            | "conversation.backgroundTasks.stop"
    )
}

/// Commands the read loop answers itself: they change this connection's
/// subscriptions or event scope, which must apply in arrival order, and they
/// never wait on a provider. Every other native command runs in a lane.
pub(super) fn is_v2_connection_command(command_type: &str) -> bool {
    matches!(
        command_type,
        "conversation.subscribe" | "conversation.unsubscribe" | "session.resume" | "server.ping"
    )
}

/// Per-connection ordering for commands run off the read loop. Commands for
/// one conversation (or, without a `conversationId`, the connection's global
/// lane) run one at a time in arrival order; different lanes run
/// concurrently, so a command stuck on one conversation (a provider start, a
/// contended lock) delays neither `server.ping` nor other conversations.
#[derive(Default)]
pub(super) struct CommandLanes {
    pub(super) lanes: HashMap<Option<String>, Lane>,
}

pub(super) struct Lane {
    /// The most recently queued command; its sender drops when that command
    /// finishes, however it ends.
    pub(super) tail: oneshot::Receiver<()>,
    /// Commands queued or running on this lane.
    pub(super) depth: Arc<AtomicUsize>,
}

/// A command's place in its lane, held until the command is done.
pub(super) struct LaneSlot {
    /// The previous command on the lane, which must finish first.
    pub(super) predecessor: Option<oneshot::Receiver<()>>,
    pub(super) depth: Arc<AtomicUsize>,
    pub(super) _done: oneshot::Sender<()>,
}

impl Drop for LaneSlot {
    fn drop(&mut self) {
        // Before `_done` releases the successor, so a finished lane reads 0.
        self.depth.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl CommandLanes {
    /// Whether `lane` already holds [`MAX_WS_LANE_DEPTH`] commands.
    pub(super) fn is_full(&self, lane: &Option<String>) -> bool {
        self.lanes.get(lane).is_some_and(|lane| {
            lane.depth.load(std::sync::atomic::Ordering::Acquire) >= MAX_WS_LANE_DEPTH
        })
    }

    /// Queues a command on `lane`. It must await the slot's predecessor, if
    /// any, before running and hold the slot until it is done.
    pub(super) fn enqueue(&mut self, lane: Option<String>) -> LaneSlot {
        // Forget lanes whose last command already finished.
        self.lanes.retain(|_, lane| {
            matches!(
                lane.tail.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            )
        });
        let (done, tail) = oneshot::channel();
        let (predecessor, depth) = match self.lanes.remove(&lane) {
            Some(previous) => (Some(previous.tail), previous.depth),
            None => (None, Arc::default()),
        };
        depth.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.lanes.insert(
            lane,
            Lane {
                tail,
                depth: depth.clone(),
            },
        );
        LaneSlot {
            predecessor,
            depth,
            _done: done,
        }
    }
}

/// `conversation.cancel` / `interrupt` / `stop`: answered without waiting
/// for the conversation's lane, so Stop is not queued behind the prompt it
/// is meant to stop.
pub(super) fn is_v2_cancel_command(command_type: &str) -> bool {
    matches!(
        command_type,
        "conversation.cancel" | "conversation.interrupt" | "conversation.stop"
    )
}

/// What a command run off the read loop needs from its connection.
#[derive(Clone)]
pub(super) struct LaneContext {
    pub(super) state: AppState,
    pub(super) owner_id: String,
    pub(super) device_id: String,
    /// Weak, so a command still running after the client left does not
    /// hold the send task open during teardown.
    pub(super) outgoing: mpsc::WeakSender<Outbound>,
    /// Set as soon as the connection starts tearing down: a queued command
    /// that has not started by then never does.
    pub(super) closed: Arc<AtomicBool>,
    /// Wakes the read loop to tear the connection down when an answer could
    /// not be queued within `queue_timeout`.
    pub(super) stalled: Arc<tokio::sync::Notify>,
    pub(super) queue_timeout: Duration,
}

impl LaneContext {
    /// Runs `command` in its own task, after the slot's predecessor if it
    /// has a lane slot, and answers it unless `answer` is false. A panic is
    /// answered as `INTERNAL_ERROR` and still releases the lane.
    pub(super) fn spawn(
        &self,
        permit: tokio::sync::OwnedSemaphorePermit,
        slot: Option<LaneSlot>,
        command: V2Command,
        answer: bool,
    ) {
        let context = self.clone();
        // Not aborted at teardown: a command that started (a prompt
        // journaling its turn) must not stop halfway, the same as when it
        // ran inline and finished before the read loop noticed the
        // disconnect.
        tokio::spawn(async move {
            let _permit = permit;
            let mut slot = slot;
            if let Some(slot) = slot.as_mut() {
                if let Some(predecessor) = slot.predecessor.take() {
                    // Resolves however the previous command ended.
                    let _ = predecessor.await;
                }
                if context.closed.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
            }
            let id = command.id.clone();
            let result = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
                dispatch_lane_command(
                    &context.state,
                    &context.owner_id,
                    &context.device_id,
                    &command,
                ),
            ))
            .await
            .unwrap_or_else(|_| {
                warn!(command_type = %command.command_type, "v2 websocket command panicked");
                Err(AppError::Anyhow(anyhow::anyhow!(
                    "{} failed unexpectedly",
                    command.command_type
                )))
            });
            if !answer {
                return;
            }
            if let Some(outgoing) = context.outgoing.upgrade() {
                let delivered = queue_frame_within(
                    context.queue_timeout,
                    &outgoing,
                    command_result(id, result),
                )
                .await;
                if delivered == Err(SendFailure::Stalled) {
                    context.stalled.notify_one();
                }
            }
        });
    }
}

/// The lane of a command: its `conversationId`, or the global lane.
pub(super) fn command_lane(command: &V2Command) -> Option<String> {
    command
        .payload
        .get("conversationId")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub(super) async fn dispatch_command(
    state: &AppState,
    outgoing: &mpsc::Sender<Outbound>,
    subscriptions: &mut WsSubscriptions,
    event_scope: &Arc<tokio::sync::RwLock<websocket::LegacyEventScope>>,
    owner_id: &str,
    device_id: &str,
    command: V2Command,
) -> Option<Value> {
    // Reap forwarding tasks that exited on their own (channel closed, send
    // failure) so the map does not accumulate finished handles.
    subscriptions
        .tasks
        .retain(|_, task| !task.handle.is_finished());
    let result = if command.command_type == "conversation.subscribe" {
        match start_subscription(state, outgoing, subscriptions, owner_id, &command).await {
            // The subscription task answers after its backfill.
            Ok(None) => return None,
            Ok(Some(payload)) => Ok(payload),
            Err(error) => Err(error),
        }
    } else {
        dispatch_command_inner(
            state,
            outgoing,
            subscriptions,
            event_scope,
            owner_id,
            device_id,
            &command,
        )
        .await
    };
    Some(command_result(command.id, result))
}

/// The `server.result` or `server.error` frame answering command `id`.
pub(super) fn command_result(id: String, result: Result<Value, AppError>) -> Value {
    match result {
        Ok(payload) => json!({
            "id": id,
            "type": "server.result",
            "payload": payload,
        }),
        Err(error) => error_response(Some(id), error),
    }
}

/// Validates a `conversation.subscribe`, reserves its slot and creates the
/// live receiver on the read loop, then hands the backfill and the ack to a
/// subscription task so later commands are not queued behind the backfill.
/// Returns an immediate payload only for a duplicate subscribe.
pub(super) async fn start_subscription(
    state: &AppState,
    outgoing: &mpsc::Sender<Outbound>,
    subscriptions: &mut WsSubscriptions,
    owner_id: &str,
    command: &V2Command,
) -> Result<Option<Value>, AppError> {
    let request: SubscribeRequest = Deserialize::deserialize(&command.payload)?;
    let summary = summary_detail(request.detail.as_deref())?;
    ensure_history_client(subscriptions.history_encryption)?;
    let manifest = state
        .conversations
        .get_owned(owner_id, &request.conversation_id)
        .await?;
    {
        let mut active = subscriptions.active.lock().await;
        if active.contains(&request.conversation_id) {
            drop(active);
            let mut result = json!({
                "conversationId": request.conversation_id,
                "subscribed": true,
                "alreadySubscribed": true,
            });
            // A client that rebuilt its window (new history keys) asks again.
            add_control_state(&mut result, &state.conversations, &request.conversation_id).await;
            return Ok(Some(result));
        }
        if active.len() >= MAX_WS_SUBSCRIPTIONS {
            return Err(AppError::InvalidRequest(
                "v2 websocket subscription limit reached".to_owned(),
            ));
        }
        active.insert(request.conversation_id.clone());
    }
    // Subscribe before the worker reads the high-water mark so no event
    // falls between backfill and live delivery.
    let receiver = state.conversation_hub.track(
        &request.conversation_id,
        state.conversations.subscribe(&request.conversation_id),
    );
    let answered = Arc::new(AtomicBool::new(false));
    let worker = SubscriptionWorker {
        conversations: state.conversations.clone(),
        outgoing: outgoing.clone(),
        active: subscriptions.active.clone(),
        answered: answered.clone(),
        owner_id: owner_id.to_owned(),
        request_id: command.id.clone(),
        conversation_id: request.conversation_id.clone(),
        after_sequence: request.after_sequence,
        page_size: request.limit.unwrap_or(500),
        backfill_limit: request.backfill_limit,
        summary,
        legacy_plaintext: manifest.legacy_plaintext,
    };
    let handle = tokio::spawn(worker.run(receiver, subscriptions.backfill_permits.clone()));
    let task = SubscriptionTask {
        handle,
        request_id: command.id.clone(),
        answered,
    };
    // A task still mapped to this id already released its slot and is only
    // queueing its final frame; it finishes on its own.
    subscriptions.tasks.insert(request.conversation_id, task);
    Ok(None)
}

pub(super) async fn dispatch_command_inner(
    state: &AppState,
    outgoing: &mpsc::Sender<Outbound>,
    subscriptions: &mut WsSubscriptions,
    event_scope: &Arc<tokio::sync::RwLock<websocket::LegacyEventScope>>,
    owner_id: &str,
    device_id: &str,
    command: &V2Command,
) -> Result<Value, AppError> {
    match command.command_type.as_str() {
        "conversation.unsubscribe" => {
            let request: UnsubscribeRequest = Deserialize::deserialize(&command.payload)?;
            let was_subscribed = subscriptions
                .active
                .lock()
                .await
                .remove(&request.conversation_id);
            if let Some(task) = subscriptions.tasks.remove(&request.conversation_id) {
                task.handle.abort();
                // Wait for the abort so the task cannot answer concurrently.
                if let Err(error) = task.handle.await {
                    if error.is_panic() {
                        warn!(error = %error, "v2 websocket subscription task panicked");
                    }
                }
                // A subscribe still backfilling gets an answer instead of
                // leaving the client's request pending forever. Clients
                // unsubscribe on purpose (e.g. evicting the least recently
                // used subscription), so this is a result, not an error.
                if !task.answered.load(std::sync::atomic::Ordering::Acquire) {
                    queue_frame(
                        outgoing,
                        json!({
                            "id": task.request_id,
                            "type": "server.result",
                            "payload": {
                                "conversationId": request.conversation_id,
                                "subscribed": false,
                                "cancelled": true,
                            },
                        }),
                    )
                    .await
                    .map_err(|_| AppError::StreamClosed)?;
                }
            }
            Ok(json!({
                "conversationId": request.conversation_id,
                "unsubscribed": was_subscribed,
            }))
        }
        "session.resume" => {
            // Replaces the transport-hello session cursor replay: grant this
            // connection visibility for still-existing Codex sessions and
            // replay gateway events after each cursor directly to this connection,
            // serialized with its live forwarding (never republished globally).
            let request: SessionResumeRequest = Deserialize::deserialize(&command.payload)?;
            let resumed = websocket::resume_session_cursors(
                state,
                event_scope,
                &request.session_cursors,
                outgoing,
            )
            .await?;
            Ok(json!({ "resumed": resumed }))
        }
        _ => dispatch_lane_command(state, owner_id, device_id, command).await,
    }
}

/// Native commands that touch no connection state. The socket runs them in
/// [`CommandLanes`]; [`dispatch_command_inner`] falls through to them too.
pub(super) async fn dispatch_lane_command(
    state: &AppState,
    owner_id: &str,
    device_id: &str,
    command: &V2Command,
) -> Result<Value, AppError> {
    #[cfg(test)]
    if command.payload["panicForTests"] == true {
        panic!("{} panicked for a test", command.command_type);
    }
    match command.command_type.as_str() {
        "conversation.create" => {
            let request: CreateConversationRequest = Deserialize::deserialize(&command.payload)?;
            Ok(serde_json::to_value(
                create_requested_conversation(state, owner_id, request).await?,
            )?)
        }
        "conversation.prompt" | "conversation.followUp" => {
            let request: WsConversationRequest = Deserialize::deserialize(&command.payload)?;
            let text = request.text.unwrap_or_default();
            if text.trim().is_empty()
                && request.options.skills.is_empty()
                && request.options.content.is_empty()
            {
                return Err(AppError::InvalidRequest(
                    "conversation.prompt requires text, content, or skills".to_owned(),
                ));
            }
            let seen = read_positions::sequence_before_send(
                &state.conversations,
                owner_id,
                &request.conversation_id,
            )
            .await;
            let turn_id = state
                .conversations
                .prompt_owned(
                    owner_id,
                    &request.conversation_id,
                    request.options.into_prompt(Some(command.id.clone()), text),
                )
                .await?;
            read_positions::mark_sent(
                &state.conversations,
                &state.events,
                owner_id,
                &request.conversation_id,
                seen,
            )
            .await;
            Ok(json!({ "conversationId": request.conversation_id, "turnId": turn_id }))
        }
        "conversation.queue.add" => {
            let request: WsConversationRequest = Deserialize::deserialize(&command.payload)?;
            let item_id = request
                .item_id
                .clone()
                .unwrap_or_else(|| command.id.clone());
            let seen = read_positions::sequence_before_send(
                &state.conversations,
                owner_id,
                &request.conversation_id,
            )
            .await;
            let outcome = state
                .conversations
                .queue_add_owned(
                    owner_id,
                    &request.conversation_id,
                    &item_id,
                    request
                        .options
                        .into_prompt(Some(item_id.clone()), request.text.unwrap_or_default()),
                    request.front,
                    request.paused,
                )
                .await?;
            read_positions::mark_sent(
                &state.conversations,
                &state.events,
                owner_id,
                &request.conversation_id,
                seen,
            )
            .await;
            Ok(match outcome {
                FollowUpAddOutcome::Queued => json!({
                    "conversationId": request.conversation_id, "itemId": item_id, "status": "queued",
                }),
                FollowUpAddOutcome::Started(turn_id) => json!({
                    "conversationId": request.conversation_id, "itemId": item_id, "status": "started", "turnId": turn_id,
                }),
            })
        }
        "conversation.queue.take" => {
            let request: WsConversationRequest = Deserialize::deserialize(&command.payload)?;
            let item_id = request.item_id.as_deref().ok_or_else(|| {
                AppError::InvalidRequest("conversation.queue.take requires itemId".to_owned())
            })?;
            let (item, snapshot) = state
                .conversations
                .queue_take_owned(owner_id, &request.conversation_id, item_id)
                .await?;
            Ok(json!({
                "conversationId": request.conversation_id, "itemId": item_id, "item": item, "queue": snapshot,
            }))
        }
        "conversation.queue.remove"
        | "conversation.queue.pause"
        | "conversation.queue.clear"
        | "conversation.queue.resume"
        | "conversation.queue.list" => {
            let request: WsConversationRequest = Deserialize::deserialize(&command.payload)?;
            let conversations = &state.conversations;
            let conversation_id = request.conversation_id.as_str();
            let snapshot = match command.command_type.as_str() {
                "conversation.queue.remove" => {
                    let item_id = request.item_id.as_deref().ok_or_else(|| {
                        AppError::InvalidRequest(
                            "conversation.queue.remove requires itemId".to_owned(),
                        )
                    })?;
                    conversations
                        .queue_remove_owned(owner_id, conversation_id, item_id)
                        .await?
                }
                "conversation.queue.pause" => {
                    conversations
                        .queue_pause_owned(owner_id, conversation_id)
                        .await?
                }
                "conversation.queue.clear" => {
                    conversations
                        .queue_clear_owned(owner_id, conversation_id)
                        .await?
                }
                "conversation.queue.resume" => {
                    conversations
                        .queue_resume_owned(owner_id, conversation_id)
                        .await?
                }
                _ => {
                    conversations
                        .queue_list_owned(owner_id, conversation_id)
                        .await?
                }
            };
            Ok(json!({ "conversationId": request.conversation_id, "queue": snapshot }))
        }
        "conversation.read" => {
            read_positions::command(
                &state.conversations,
                &state.events,
                owner_id,
                &command.payload,
            )
            .await
        }
        "conversation.schedule" => {
            let request: ScheduleRequest = Deserialize::deserialize(&command.payload)?;
            let (queue, schedule) = state
                .conversations
                .schedule_owned(owner_id, &request.conversation_id, request.at)
                .await?;
            Ok(json!({
                "conversationId": request.conversation_id, "queue": queue, "schedule": schedule,
            }))
        }
        "conversation.retry" => {
            let request: WsConversationRequest = Deserialize::deserialize(&command.payload)?;
            let seen = read_positions::sequence_before_send(
                &state.conversations,
                owner_id,
                &request.conversation_id,
            )
            .await;
            let turn_id = state
                .conversations
                .retry_owned(
                    owner_id,
                    &request.conversation_id,
                    Some(command.id.clone()),
                    // An e2e client returns the decrypted `retryRequest` as
                    // `text` + `content`; `prompt` is the older text-only form.
                    request.prompt.or_else(|| request.text.clone()),
                    request.text.is_some().then_some(request.options.content),
                )
                .await?;
            read_positions::mark_sent(
                &state.conversations,
                &state.events,
                owner_id,
                &request.conversation_id,
                seen,
            )
            .await;
            Ok(
                json!({ "conversationId": request.conversation_id, "turnId": turn_id, "retried": true }),
            )
        }
        "conversation.resume" => {
            let request: WsConversationRequest = Deserialize::deserialize(&command.payload)?;
            state
                .conversations
                .get_owned(owner_id, &request.conversation_id)
                .await?;
            Err(AppError::Unsupported("Native resume is not implemented; submit an explicit follow-up to continue this conversation.".to_owned()))
        }
        "conversation.compact" => {
            let request: WsConversationRequest = Deserialize::deserialize(&command.payload)?;
            let operation_id = state
                .conversations
                .compact_owned(
                    owner_id,
                    &request.conversation_id,
                    &command.id,
                    request.instructions,
                )
                .await?;
            Ok(
                json!({ "conversationId": request.conversation_id, "operationId": operation_id, "started": true }),
            )
        }
        "conversation.goal" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct GoalCommand {
                conversation_id: String,
                #[serde(flatten)]
                request: crate::provider::types::GoalRequest,
            }
            let request: GoalCommand = Deserialize::deserialize(&command.payload)?;
            let goal = state
                .conversations
                .goal_owned(owner_id, &request.conversation_id, request.request)
                .await?;
            Ok(json!({ "conversationId": request.conversation_id, "goal": goal }))
        }
        "conversation.fork" => {
            let request: WsConversationRequest = Deserialize::deserialize(&command.payload)?;
            let fork = state
                .conversations
                .fork_owned(
                    owner_id,
                    &request.conversation_id,
                    request.title,
                    request.through_turn_id,
                )
                .await?;
            Ok(json!({ "conversationId": fork.id, "forkedFrom": request.conversation_id }))
        }
        "conversation.rollback" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct RollbackCommand {
                conversation_id: String,
                checkpoint_id: String,
                mode: crate::provider::RollbackMode,
            }
            let request: RollbackCommand = Deserialize::deserialize(&command.payload)?;
            let result = state
                .conversations
                .rollback_owned(
                    owner_id,
                    &request.conversation_id,
                    &request.checkpoint_id,
                    request.mode,
                )
                .await;
            let event = crate::event::EventRecord::new(
                "checkpoint.audit",
                None,
                None,
                None,
                json!({
                    "action": "rollback",
                    "tenant_id": owner_id,
                    "device_id": device_id,
                    "conversation_id": request.conversation_id,
                    "checkpoint_id": request.checkpoint_id,
                    "decision": if result.is_ok() { "allowed" } else { "failed" },
                    "changed_files": result.as_ref().ok().map(|outcome| outcome.changed_files),
                }),
            );
            if let Err(error) = websocket::append_audit_event(state, &event).await {
                warn!(%error, "rollback finished but its audit record was not written");
            }
            Ok(serde_json::to_value(result?)?)
        }
        "conversation.cancel" | "conversation.interrupt" | "conversation.stop" => {
            let request: WsConversationRequest = Deserialize::deserialize(&command.payload)?;
            let outcome = state
                .conversations
                .cancel_owned(
                    owner_id,
                    &request.conversation_id,
                    request.turn_id.as_deref(),
                )
                .await?;
            Ok(cancel_result(
                &request.conversation_id,
                request.turn_id.as_deref(),
                outcome,
            ))
        }
        "conversation.runtime.stop" => {
            let request: WsConversationRequest = Deserialize::deserialize(&command.payload)?;
            state
                .conversations
                .stop_runtime_owned(owner_id, &request.conversation_id)
                .await
        }
        "conversation.permission.respond" => {
            let request: WsPermissionRequest = Deserialize::deserialize(&command.payload)?;
            state
                .conversations
                .resolve_permission_owned(
                    owner_id,
                    device_id,
                    &request.conversation_id,
                    &request.permission_id,
                    request.decision,
                )
                .await?;
            Ok(json!({
                "conversationId": request.conversation_id,
                "permissionId": request.permission_id,
                "accepted": true,
            }))
        }
        "conversation.control" => dispatch_provider_control(state, owner_id, command).await,
        "mcp.list" | "mcp.refresh" | "mcp.call" => {
            dispatch_mcp_command(state, owner_id, command).await
        }
        "server.ping" => Ok(json!({ "pong": true })),
        command_type if history_keys::is_history_command(command_type) => {
            history_keys::dispatch(state, owner_id, device_id, command_type, &command.payload).await
        }
        command_type if crate::server::mesh::is_mesh_command(command_type) => {
            crate::server::mesh::dispatch(state, command_type, &command.payload).await
        }
        other => Err(AppError::Unsupported(format!(
            "v2 websocket command {other}"
        ))),
    }
}

pub(super) async fn dispatch_mcp_command_response(
    state: &AppState,
    owner_id: &str,
    command: V2Command,
) -> Value {
    let result = if command.command_type == "conversation.control" {
        dispatch_provider_control(state, owner_id, &command).await
    } else if command.command_type == "conversation.warm" {
        dispatch_warm(state, owner_id, &command).await
    } else if command.command_type == "conversation.backgroundTasks.stop" {
        // Off the conversation's lane, like a cancel: it must not wait
        // behind a prompt that is starting the provider.
        match Deserialize::deserialize(&command.payload) {
            Ok(WsConversationRequest {
                conversation_id, ..
            }) => {
                state
                    .conversations
                    .stop_background_tasks_owned(owner_id, &conversation_id)
                    .await
            }
            Err(error) => Err(error.into()),
        }
    } else {
        dispatch_mcp_command(state, owner_id, &command).await
    };
    command_result(command.id, result)
}

/// `conversation.warm`; it runs off the read loop because starting a
/// provider can take seconds.
pub(super) async fn dispatch_warm(
    state: &AppState,
    owner_id: &str,
    command: &V2Command,
) -> Result<Value, AppError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Request {
        conversation_id: String,
    }
    let request: Request = Deserialize::deserialize(&command.payload)?;
    let skipped = state
        .conversations
        .warm_owned(owner_id, &request.conversation_id)
        .await?;
    Ok(warm_result(&request.conversation_id, skipped))
}

pub(super) async fn dispatch_provider_control(
    state: &AppState,
    owner_id: &str,
    command: &V2Command,
) -> Result<Value, AppError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Request {
        conversation_id: String,
        expected_turn_id: String,
        control: crate::provider::types::ProviderControl,
    }
    let request: Request = Deserialize::deserialize(&command.payload)?;
    let sends_message = matches!(
        request.control,
        crate::provider::types::ProviderControl::Steer { .. }
            | crate::provider::types::ProviderControl::QueueAdd { .. }
    );
    let seen = if sends_message {
        read_positions::sequence_before_send(
            &state.conversations,
            owner_id,
            &request.conversation_id,
        )
        .await
    } else {
        None
    };
    let result = state
        .conversations
        .control_owned(
            owner_id,
            &request.conversation_id,
            &request.expected_turn_id,
            &command.id,
            request.control,
        )
        .await?;
    if sends_message {
        read_positions::mark_sent(
            &state.conversations,
            &state.events,
            owner_id,
            &request.conversation_id,
            seen,
        )
        .await;
    }
    Ok(result)
}

pub(super) async fn dispatch_mcp_command(
    state: &AppState,
    owner_id: &str,
    command: &V2Command,
) -> Result<Value, AppError> {
    let request: WsMcpRequest = Deserialize::deserialize(&command.payload)?;
    match command.command_type.as_str() {
        "mcp.list" => Ok(serde_json::to_value(
            state
                .conversations
                .list_mcp_owned(owner_id, &request.conversation_id)
                .await?,
        )?),
        "mcp.refresh" => {
            let resource_id = request.resource_id.ok_or_else(|| {
                AppError::InvalidRequest("mcp.refresh requires resourceId".to_owned())
            })?;
            Ok(serde_json::to_value(
                state
                    .conversations
                    .refresh_mcp_owned(owner_id, &request.conversation_id, &resource_id)
                    .await?,
            )?)
        }
        "mcp.call" => {
            let resource_id = request.resource_id.ok_or_else(|| {
                AppError::InvalidRequest("mcp.call requires resourceId".to_owned())
            })?;
            let tool_name = request
                .tool_name
                .ok_or_else(|| AppError::InvalidRequest("mcp.call requires toolName".to_owned()))?;
            let result = state
                .conversations
                .call_mcp_owned(
                    owner_id,
                    &request.conversation_id,
                    &resource_id,
                    &tool_name,
                    request.arguments.unwrap_or(Value::Null),
                )
                .await?;
            Ok(json!({
                "conversationId": request.conversation_id,
                "resourceId": resource_id,
                "toolName": tool_name,
                "result": result,
            }))
        }
        _ => Err(AppError::Unsupported(format!(
            "v2 websocket command {}",
            command.command_type
        ))),
    }
}
