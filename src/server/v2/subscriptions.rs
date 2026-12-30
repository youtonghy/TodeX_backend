use super::*;
use crate::conversation::{ConversationSubscription, ReplayDetail};
use crate::server::websocket;
use crate::server::ws::codec::{self as ws_socket_codec, WsTransport};
use crate::server::ws::socket::{
    self as ws_socket, send_with_deadline, FrameSlots, Outbound, SendFailure,
};
use axum::extract::ws::WebSocket;
use axum::extract::WebSocketUpgrade;
use axum::http::Uri;
use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex, Semaphore};
use tracing::warn;

/// Matches MAX_LEGACY_WS_MESSAGE_BYTES: chat attachments travel as base64
/// data URLs (up to 8 MiB per image) and the legacy plane has no outbound
/// chunking, so a tighter cap would reject source images the v1 plane accepted.
/// Client v2.ts keeps a stricter 4MB guard for `conversation.*` commands.
/// Enforced by the upgrade itself, so a larger message is never buffered; the
/// connection closes with a receive error instead.
pub(super) const MAX_WS_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_WS_SUBSCRIPTIONS: usize = 128;
/// Subscription backfills run beside the read loop, at most this many at once
/// per connection.
pub(super) const MAX_WS_CONCURRENT_BACKFILLS: usize = 4;
/// Sealed-frame bytes one subscription backfill may carry across its
/// messages before it stops early with `hasMore` (history encryption).
pub(super) const MAX_WS_BACKFILL_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Repeated sealed-frame bytes one subscription backfill may re-send across
/// self-contained messages before stopping early with `hasMore` so the client
/// switches to HTTP page-level frame deduplication.
pub(super) const MAX_WS_BACKFILL_REPEATED_FRAME_BYTES: usize = 256 * 1024;
pub(super) const MAX_WS_IN_FLIGHT_OPERATIONS: usize = 16;
/// Lane commands one connection may have queued or running. A client past
/// it is not refused: the read loop waits for room, as it did when every
/// command ran inline.
pub(super) const MAX_WS_LANE_COMMANDS: usize = 64;
/// Commands one lane may have queued or running. Past it the command is
/// refused at once, so one stuck conversation cannot fill the connection's
/// room and stall its read loop.
pub(super) const MAX_WS_LANE_DEPTH: usize = 16;
/// Commands and subscription backfill wait at most this long for room in the
/// outgoing queue; a queue that stays full means the send side is stuck.
pub(super) const WS_QUEUE_SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// How often an open `/v2/ws` connection checks that its device is still
/// paired; a revoked device's connection closes with 4401.
#[cfg(not(test))]
pub(super) const WS_DEVICE_RECHECK: Duration = Duration::from_secs(5);
#[cfg(test)]
pub(super) const WS_DEVICE_RECHECK: Duration = Duration::from_millis(50);
/// Teardown lets queued frames drain for this long before aborting the send task.
pub(super) const WS_SEND_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) async fn ws(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, AppError> {
    // Device signature auth already ran in `device_auth_middleware`, covering
    // the full request query (including the transport handshake parameters)
    // so the encrypted channel is bound to the device identity.
    let auth = require_auth(&state, &headers)?;
    let transport = WsTransport::negotiate(&state, &headers, uri.query())?;
    // Transport v2 binds the device id from the signed credential into the
    // key schedule; anonymous (auth disabled) sessions use the empty string.
    let device_id = if state.config.security.enable_auth {
        auth.principal_id.clone()
    } else {
        String::new()
    };
    let history_encryption = declares_history_encryption(uri.query());
    Ok(ws
        .max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |mut socket| async move {
            let Some(codec) = transport.establish(&state, &mut socket, &device_id).await else {
                return;
            };
            handle_socket(state, socket, codec, auth, history_encryption).await
        }))
}

/// History crypto version the client can decrypt (spec §5.4).
pub(super) const HISTORY_ENCRYPTION_VERSION: u8 = 1;

/// Whether the client declared `historyEncryption=1` (or later) in the query
/// of the `/v2/ws` handshake (covered by the device signature) or of an HTTP
/// history request.
pub(super) fn declares_history_encryption(query: Option<&str>) -> bool {
    query
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter_map(|pair| pair.split_once('='))
        .any(|(key, value)| {
            key == "historyEncryption"
                && value
                    .parse::<u8>()
                    .is_ok_and(|version| version >= HISTORY_ENCRYPTION_VERSION)
        })
}

/// History is always end-to-end encrypted, so it only goes to clients that
/// declared they can decrypt it; older clients get `CLIENT_UPGRADE_REQUIRED`.
/// Legacy plaintext conversations included: one client protocol for all.
pub(super) fn ensure_history_client(declared: bool) -> Result<(), AppError> {
    if declared {
        return Ok(());
    }
    Err(AppError::ClientUpgradeRequired(
        "conversation history is end-to-end encrypted; update this client".to_owned(),
    ))
}

/// Queues a frame for the send task. The read loop tears the connection down
/// on failure instead of blocking behind a peer that stopped reading.
pub(super) async fn queue_frame(
    outgoing: &mpsc::Sender<Outbound>,
    message: impl Into<Outbound>,
) -> Result<(), SendFailure> {
    queue_frame_within(WS_QUEUE_SEND_TIMEOUT, outgoing, message).await
}

pub(super) async fn queue_frame_within(
    deadline: Duration,
    outgoing: &mpsc::Sender<Outbound>,
    message: impl Into<Outbound>,
) -> Result<(), SendFailure> {
    let result = send_with_deadline(deadline, outgoing.send(message.into())).await;
    if result == Err(SendFailure::Stalled) {
        warn!(
            timeout_secs = deadline.as_secs(),
            "v2 websocket outgoing queue stayed full, closing connection"
        );
    }
    result
}

pub(super) async fn handle_socket(
    state: AppState,
    socket: WebSocket,
    codec: ws_socket_codec::WsCodec,
    auth: AuthContext,
    history_encryption: bool,
) {
    let authenticated = state.config.security.enable_auth;
    let ws_socket_codec::WsCodec {
        sealer,
        mut opener,
        protocol,
        transport_version,
    } = codec;
    let encryption_protocol = protocol.map(|protocol| protocol.as_str());
    // Group devices' connections are visible to the group (`presence`).
    let _presence = if authenticated {
        crate::server::mesh::PresenceGuard::open(&state, &auth.principal_id).await
    } else {
        None
    };
    let active_connections = state.increment_websocket_connections();
    state
        .events
        .publish(crate::event::EventRecord::new(
            "server.websocket.connected",
            None,
            None,
            None,
            json!({
                "active_connections": active_connections,
                "authenticated": authenticated,
                "principal_id": auth.principal_id,
                "encrypted": encryption_protocol.is_some(),
                "encryption_protocol": encryption_protocol,
                "transport_version": transport_version,
                "plane": "v2",
            }),
        ))
        .await;

    // Legacy-plane authorization parity with `/v1/ws`: without a configured
    // token the legacy dispatcher trusted any tenant, so pass `None` instead
    // of the synthetic local principal the v2 layer always produces.
    let legacy_auth = authenticated.then(|| auth.clone());

    let (sender, mut receiver) = socket.split();
    let mut event_rx = state.events.subscribe();
    let (outgoing_tx, outgoing_rx) = mpsc::channel::<Outbound>(256);
    let browser_frames = FrameSlots::default();
    let (send_task, close_handle) =
        ws_socket::spawn_sender(sender, sealer, outgoing_rx, browser_frames.clone());

    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    let bus_event_scope = event_scope.clone();
    let bus_outgoing_tx = outgoing_tx.clone();
    let bus_state = state.clone();
    let bus_task = tokio::spawn(async move {
        loop {
            match event_rx.recv().await {
                Ok(event) => {
                    if let Err(error) = websocket::forward_legacy_event(
                        &bus_state,
                        &bus_event_scope,
                        &bus_outgoing_tx,
                        event,
                    )
                    .await
                    {
                        let _ = bus_outgoing_tx
                            .send(error_response(None, error).into())
                            .await;
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    if let Err(error) = websocket::recover_legacy_lag(
                        &bus_state,
                        &bus_event_scope,
                        &bus_outgoing_tx,
                    )
                    .await
                    {
                        let _ = bus_outgoing_tx
                            .send(error_response(None, error).into())
                            .await;
                        break;
                    }
                    // Non-journal legacy surfaces (e.g. terminal output) still need an explicit signal.
                    if let Ok(value) = serde_json::to_value(websocket::direct_error_event(
                        AppError::StreamLagged(skipped),
                    )) {
                        if bus_outgoing_tx.send(value.into()).await.is_err() {
                            break;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    if let Ok(value) =
                        serde_json::to_value(websocket::direct_error_event(AppError::StreamClosed))
                    {
                        let _ = bus_outgoing_tx.send(value.into()).await;
                    }
                    break;
                }
            }
        }
    });

    let mut subscriptions = WsSubscriptions::new();
    subscriptions.history_encryption = history_encryption;
    let mut browser_watches: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    let operation_limit = Arc::new(Semaphore::new(MAX_WS_IN_FLIGHT_OPERATIONS));
    let mut operation_tasks = Vec::new();
    let lane_limit = Arc::new(Semaphore::new(MAX_WS_LANE_COMMANDS));
    let mut lanes = CommandLanes::default();
    let closed = Arc::new(AtomicBool::new(false));
    let lane_context = LaneContext {
        state: state.clone(),
        owner_id: auth.tenant_id.clone(),
        device_id: auth.principal_id.clone(),
        outgoing: outgoing_tx.downgrade(),
        closed: closed.clone(),
        stalled: Arc::new(tokio::sync::Notify::new()),
        queue_timeout: WS_QUEUE_SEND_TIMEOUT,
    };
    let stalled = lane_context.stalled.clone();
    // Revocation happens in devices.json, usually from another process.
    let mut device_recheck = tokio::time::interval(WS_DEVICE_RECHECK);
    device_recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    device_recheck.tick().await;
    loop {
        let text = tokio::select! {
            text = ws_socket::next_text(&mut receiver, opener.as_mut(), &close_handle) => text,
            // The send task stopped (socket error or send deadline): nothing
            // queued from here on can reach the client.
            _ = outgoing_tx.closed() => break,
            // A command off the read loop could not queue its answer.
            _ = stalled.notified() => break,
            _ = device_recheck.tick(), if authenticated => {
                if state.device_auth.is_registered(&auth.principal_id) {
                    continue;
                }
                warn!(device_id = %auth.principal_id, "closing the websocket of a revoked device");
                close_handle.device_revoked();
                // Finish the closing handshake: read (and drop) until the
                // client answers the close. Dropping the socket with its
                // reply unread resets the connection on Windows, and the
                // reset can discard the close frame before the client reads it.
                let _ = tokio::time::timeout(WS_SEND_DRAIN_TIMEOUT, async {
                    while ws_socket::next_text(&mut receiver, opener.as_mut(), &close_handle)
                        .await
                        .is_some()
                    {}
                })
                .await;
                break;
            }
        };
        let Some(text) = text else { break };
        // Parse once; every dispatcher below takes the parsed value.
        let frame: Value = match serde_json::from_str(&text) {
            Ok(frame) => frame,
            Err(error) => {
                let error =
                    AppError::InvalidRequest(format!("failed to parse client message: {error}"));
                if let Ok(value) = serde_json::to_value(websocket::direct_error_event(error)) {
                    if queue_frame(&outgoing_tx, value).await.is_err() {
                        break;
                    }
                }
                continue;
            }
        };
        drop(text);
        let command_type = frame.get("type").and_then(Value::as_str).map(str::to_owned);
        match command_type.as_deref() {
            Some(command_type) if is_agent_desktop_frame(command_type) => {
                let response = handle_agent_desktop_frame(
                    &state,
                    &auth,
                    &browser_frames,
                    &mut browser_watches,
                    &frame,
                )
                .await;
                if let Some(response) = response {
                    if queue_frame(&outgoing_tx, response).await.is_err() {
                        break;
                    }
                }
            }
            Some(command_type) if is_v2_native_command(command_type) => {
                let command = match V2Command::deserialize(frame) {
                    Ok(command) => command,
                    Err(error) => {
                        let response = error_response(
                            None,
                            AppError::InvalidRequest(format!(
                                "invalid v2 websocket command: {error}"
                            )),
                        );
                        if queue_frame(&outgoing_tx, response).await.is_err() {
                            break;
                        }
                        continue;
                    }
                };
                if is_v2_background_command(&command.command_type) {
                    let permit = match operation_limit.clone().try_acquire_owned() {
                        Ok(permit) => permit,
                        Err(_) => {
                            let response = error_response(
                                Some(command.id),
                                AppError::ResourceExhausted(format!(
                                    "v2 websocket allows at most {MAX_WS_IN_FLIGHT_OPERATIONS} concurrent operations"
                                )),
                            );
                            if queue_frame(&outgoing_tx, response).await.is_err() {
                                break;
                            }
                            continue;
                        }
                    };
                    operation_tasks
                        .retain(|task: &tokio::task::JoinHandle<()>| !task.is_finished());
                    let operation_state = state.clone();
                    let operation_outgoing = outgoing_tx.clone();
                    let owner_id = auth.tenant_id.clone();
                    let operation_stalled = stalled.clone();
                    operation_tasks.push(tokio::spawn(async move {
                        let _permit = permit;
                        let response =
                            dispatch_mcp_command_response(&operation_state, &owner_id, command)
                                .await;
                        // A stalled queue stops the read loop, which aborts
                        // this task during teardown; a closed one already did.
                        let delivered = queue_frame(&operation_outgoing, response).await;
                        if delivered == Err(SendFailure::Stalled) {
                            operation_stalled.notify_one();
                        }
                    }));
                    continue;
                }
                if command.command_type == "conversation.permission.respond" {
                    // Answers a dialog the lane's own prompt may be waiting
                    // on, so it never queues behind that lane.
                    match lane_limit.clone().try_acquire_owned() {
                        Ok(permit) => lane_context.spawn(permit, None, command, true),
                        Err(_) => {
                            let response = error_response(
                                Some(command.id),
                                AppError::ResourceExhausted(format!(
                                    "v2 websocket allows at most {MAX_WS_LANE_COMMANDS} queued commands"
                                )),
                            );
                            if queue_frame(&outgoing_tx, response).await.is_err() {
                                break;
                            }
                        }
                    }
                    continue;
                }
                if is_v2_cancel_command(&command.command_type) {
                    // Without room, it takes its place in the lane below.
                    if let Ok(permit) = lane_limit.clone().try_acquire_owned() {
                        // The answer comes from the immediate run; a silent
                        // copy in the lane also stops a prompt queued before
                        // it whose turn was not registered yet.
                        let lane = command_lane(&command);
                        if !lanes.is_full(&lane) {
                            if let Ok(follow_up) = lane_limit.clone().try_acquire_owned() {
                                lane_context.spawn(
                                    follow_up,
                                    Some(lanes.enqueue(lane)),
                                    command.clone(),
                                    false,
                                );
                            }
                        }
                        lane_context.spawn(permit, None, command, true);
                        continue;
                    }
                }
                if !is_v2_connection_command(&command.command_type) {
                    let lane = command_lane(&command);
                    if lanes.is_full(&lane) {
                        let response = error_response(
                            Some(command.id),
                            AppError::ResourceExhausted(format!(
                                "v2 websocket allows at most {MAX_WS_LANE_DEPTH} queued commands per conversation"
                            )),
                        );
                        if queue_frame(&outgoing_tx, response).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    let permit = tokio::select! {
                        permit = lane_limit.clone().acquire_owned() => match permit {
                            Ok(permit) => permit,
                            // The semaphore is never closed.
                            Err(_) => break,
                        },
                        _ = outgoing_tx.closed() => break,
                    };
                    lane_context.spawn(permit, Some(lanes.enqueue(lane)), command, true);
                    continue;
                }
                let response = dispatch_command(
                    &state,
                    &outgoing_tx,
                    &mut subscriptions,
                    &event_scope,
                    &auth.tenant_id,
                    &auth.principal_id,
                    command,
                )
                .await;
                if let Some(response) = response {
                    if queue_frame(&outgoing_tx, response).await.is_err() {
                        break;
                    }
                }
            }
            _ => {
                // Legacy command plane: same scoped dispatch, error events and
                // scope semantics as the previous `/v1/ws` socket.
                if let Err(error) = websocket::dispatch_scoped_client_message(
                    frame,
                    &state,
                    legacy_auth.as_ref(),
                    &event_scope,
                )
                .await
                {
                    if let Ok(value) = serde_json::to_value(error) {
                        if queue_frame(&outgoing_tx, value).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
    // First, so no queued lane command starts from here on.
    closed.store(true, std::sync::atomic::Ordering::Release);

    // Ends this connection's live browser views (their screencasts stop
    // when nobody else watches).
    for (_, watch) in browser_watches.drain() {
        watch.abort();
    }
    subscriptions.abort_all();
    for task in operation_tasks {
        task.abort();
        let _ = task.await;
    }
    bus_task.abort();
    drop(outgoing_tx);
    let mut send_task = send_task;
    if tokio::time::timeout(WS_SEND_DRAIN_TIMEOUT, &mut send_task)
        .await
        .is_err()
    {
        warn!(
            timeout_secs = WS_SEND_DRAIN_TIMEOUT.as_secs(),
            "v2 websocket send task did not drain, aborting it"
        );
        send_task.abort();
    }

    let active_connections = state.decrement_websocket_connections();
    state
        .events
        .publish(crate::event::EventRecord::new(
            "server.websocket.disconnected",
            None,
            None,
            None,
            json!({
                "active_connections": active_connections,
                "authenticated": authenticated,
                "encrypted": encryption_protocol.is_some(),
                "encryption_protocol": encryption_protocol,
                "transport_version": transport_version,
                "plane": "v2",
            }),
        ))
        .await;
}

/// `agentBrowser.watch { conversationId }` streams the conversation's
/// agent browser tab as `agentBrowser.frame` through the connection's
/// latest-wins frame slots (an unsent frame is replaced by a newer one; the
/// final `closed` frame is never dropped); `agentBrowser.unwatch` stops it. The executor frames of older desktops are answered without
/// effect: the browser runs in the daemon now.
pub(super) async fn handle_agent_desktop_frame(
    state: &AppState,
    auth: &AuthContext,
    frames: &FrameSlots,
    watches: &mut HashMap<String, tokio::task::JoinHandle<()>>,
    frame: &Value,
) -> Option<Value> {
    let id = frame["id"].as_str().map(str::to_owned);
    let payload = &frame["payload"];
    match frame["type"].as_str().unwrap_or_default() {
        kind @ ("agentBrowser.watch" | "agentBrowser.unwatch") => {
            let Some(conversation_id) = payload["conversationId"].as_str().map(str::to_owned)
            else {
                return Some(error_response(
                    id,
                    AppError::InvalidRequest(format!("{kind} needs conversationId")),
                ));
            };
            if kind == "agentBrowser.unwatch" {
                if let Some(watch) = watches.remove(&conversation_id) {
                    watch.abort();
                }
                frames.remove(&conversation_id);
                return id.map(|id| json!({ "id": id, "type": "server.result", "payload": { "watching": false } }));
            }
            if let Err(error) = state
                .conversations
                .get_owned(&auth.tenant_id, &conversation_id)
                .await
            {
                return Some(error_response(id, error));
            }
            watches.retain(|_, watch| !watch.is_finished());
            if !watches.contains_key(&conversation_id) {
                if watches.len() >= MAX_BROWSER_WATCHES {
                    return Some(error_response(
                        id,
                        AppError::ResourceExhausted(format!(
                            "at most {MAX_BROWSER_WATCHES} live browser views per connection"
                        )),
                    ));
                }
                let browser = state.agent_desktop.browser().clone();
                // `unwatch` unregisters the key, so a put the aborted task
                // was finishing cannot queue a frame after it.
                frames.register(&conversation_id);
                let frames = frames.clone();
                let watched = conversation_id.clone();
                let task = tokio::spawn(async move {
                    let mut watch = browser.watch(&watched).await;
                    loop {
                        let current = watch.frames.borrow_and_update().clone();
                        let message = match current {
                            // The tab exists but has shown nothing yet: not
                            // "closed".
                            crate::agent_browser::View::Pending => {
                                if watch.frames.changed().await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            crate::agent_browser::View::Frame(frame) => json!({
                                "type": "agentBrowser.frame",
                                "payload": {
                                    "conversationId": watched,
                                    "seq": frame.seq,
                                    "mimeType": "image/jpeg",
                                    "data": frame.data,
                                    "width": frame.width,
                                    "height": frame.height,
                                },
                            }),
                            crate::agent_browser::View::Closed => json!({
                                "type": "agentBrowser.frame",
                                "payload": { "conversationId": watched, "closed": true },
                            }),
                        };
                        // Serialized here, off the send task; `Text` keeps
                        // the frame as is.
                        let message = Outbound::Text(message.to_string().into());
                        frames.put(&watched, message);
                        if watch.frames.changed().await.is_err() {
                            break;
                        }
                    }
                });
                watches.insert(conversation_id, task);
            }
            id.map(
                |id| json!({ "id": id, "type": "server.result", "payload": { "watching": true } }),
            )
        }
        "executor.register" => id.map(|id| {
            json!({
                "id": id,
                "type": "server.result",
                "payload": { "executorId": 0, "deviceId": auth.principal_id, "retired": true },
            })
        }),
        "tunnel.open" => Some(json!({
            "type": "tunnel.close",
            "payload": {
                "streamId": payload["streamId"],
                "error": "the agent browser runs on the backend now; tunnels are retired",
            },
        })),
        _ => None,
    }
}

/// Per-connection `conversation.subscribe` bookkeeping.
pub(super) struct WsSubscriptions {
    /// Conversation ids with a live or still-backfilling subscription. An id is
    /// reserved before its backfill starts, so a duplicate subscribe arriving
    /// during the backfill is deduplicated.
    pub(super) active: Arc<Mutex<HashSet<String>>>,
    pub(super) tasks: HashMap<String, SubscriptionTask>,
    /// Bounds concurrent backfills so a reconnect burst does not page every
    /// journal into memory at once.
    pub(super) backfill_permits: Arc<Semaphore>,
    /// The client declared `historyEncryption` in the handshake.
    pub(super) history_encryption: bool,
}

impl WsSubscriptions {
    pub(super) fn new() -> Self {
        Self {
            active: Arc::new(Mutex::new(HashSet::new())),
            tasks: HashMap::new(),
            backfill_permits: Arc::new(Semaphore::new(MAX_WS_CONCURRENT_BACKFILLS)),
            history_encryption: false,
        }
    }

    /// A client that declared `historyEncryption=1`, as every current
    /// client does.
    #[cfg(test)]
    pub(super) fn declared() -> Self {
        let mut subscriptions = Self::new();
        subscriptions.history_encryption = true;
        subscriptions
    }

    pub(super) fn abort_all(self) {
        for task in self.tasks.into_values() {
            task.handle.abort();
        }
    }
}

pub(super) struct SubscriptionTask {
    pub(super) handle: tokio::task::JoinHandle<()>,
    /// Id of the `conversation.subscribe` request the task answers.
    pub(super) request_id: String,
    /// Set once the task queued that request's ack or error response.
    pub(super) answered: Arc<AtomicBool>,
}

/// Where a finished backfill left the subscription.
pub(super) struct BackfillProgress {
    /// Last replayed sequence (the high-water mark unless capped).
    pub(super) next_sequence: u64,
    /// Live delivery continues after this sequence.
    pub(super) high_water: u64,
}

/// Adds `pendingPermissions` (always, on a daemon that keeps them) and
/// `goalSequence` (when the journal holds a goal) to a subscribe result. A
/// failed read leaves them out, as an older daemon would: the client then
/// shows only what its window holds.
pub(super) async fn add_control_state(
    result: &mut Value,
    conversations: &ConversationSupervisor,
    conversation_id: &str,
) {
    match conversations.subscribe_control_state(conversation_id).await {
        Ok((pending, goal)) => {
            result["pendingPermissions"] = json!(pending);
            if let Some(sequence) = goal {
                result["goalSequence"] = json!(sequence);
            }
        }
        Err(error) => {
            warn!(conversation_id, %error, "subscribe control state unavailable");
        }
    }
}

/// Runs one `conversation.subscribe` off the read loop: backfill, then the
/// ack carrying the request id, then live events.
pub(super) struct SubscriptionWorker {
    pub(super) conversations: ConversationSupervisor,
    pub(super) outgoing: mpsc::Sender<Outbound>,
    pub(super) active: Arc<Mutex<HashSet<String>>>,
    pub(super) answered: Arc<AtomicBool>,
    pub(super) owner_id: String,
    pub(super) request_id: String,
    pub(super) conversation_id: String,
    pub(super) after_sequence: Option<u64>,
    pub(super) page_size: usize,
    pub(super) backfill_limit: Option<usize>,
    pub(super) summary: bool,
    /// The conversation is legacy plaintext history (read-only); echoed in
    /// the ack so a client can disable its composer right away.
    pub(super) legacy_plaintext: bool,
}

impl SubscriptionWorker {
    pub(super) async fn run(
        self,
        subscription: ConversationSubscription,
        backfill_permits: Arc<Semaphore>,
    ) {
        let backfill = match backfill_permits.acquire_owned().await {
            Ok(_permit) => self.backfill().await,
            // The semaphore is never closed; treat it like a dead connection.
            Err(_) => Err(AppError::StreamClosed),
        };
        let terminal_frame = match backfill {
            Ok(progress) => {
                let mut ack = json!({
                    "id": self.request_id,
                    "type": "server.result",
                    "payload": {
                        "conversationId": self.conversation_id,
                        "subscribed": true,
                        "nextSequence": progress.next_sequence,
                        "hasMore": progress.next_sequence < progress.high_water,
                        "lastSequence": progress.high_water,
                    },
                });
                if self.legacy_plaintext {
                    ack["payload"]["legacyPlaintext"] = json!(true);
                }
                add_control_state(
                    &mut ack["payload"],
                    &self.conversations,
                    &self.conversation_id,
                )
                .await;
                let delivered = queue_frame(&self.outgoing, ack).await.is_ok();
                self.answered
                    .store(true, std::sync::atomic::Ordering::Release);
                if delivered {
                    self.forward_live(subscription, progress.high_water).await
                } else {
                    None
                }
            }
            Err(error) => {
                drop(subscription);
                Some(error_response(Some(self.request_id.clone()), error))
            }
        };
        // Free the slot before the client can see the failure, so an
        // immediate retry starts a new subscription instead of being
        // deduplicated against this one.
        self.active.lock().await.remove(&self.conversation_id);
        if let Some(frame) = terminal_frame {
            // A failed delivery means the connection is going away.
            let _ = queue_frame(&self.outgoing, frame).await;
        }
        // After a failed backfill the terminal frame was the request's answer.
        self.answered
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Replays the journal through the high-water mark read after the live
    /// receiver was created, so nothing falls between backfill and live.
    async fn backfill(&self) -> Result<BackfillProgress, AppError> {
        let high_water = self
            .conversations
            .get_owned(&self.owner_id, &self.conversation_id)
            .await?
            .last_sequence;
        let mut replay_cursor = self.after_sequence.unwrap_or(0).min(high_water);
        // Backfill stops at the cap; the client pages the rest of the
        // backlog over HTTP from `nextSequence` (reported with `hasMore`).
        let backfill_end = self.backfill_limit.map_or(high_water, |limit| {
            replay_cursor
                .saturating_add(u64::try_from(limit).unwrap_or(u64::MAX))
                .min(high_water)
        });
        // Every socket message stays self-contained and carries the sealed
        // frames it refers to. Past either the total frame budget or the
        // repeated-frame amplification budget, stop early with `hasMore` so
        // the client catches up via HTTP page-level frame deduplication.
        let mut frame_bytes = 0usize;
        let mut repeated_frame_bytes = 0usize;
        let mut seen_frame_ids: HashSet<String> = HashSet::new();
        'pages: while replay_cursor < backfill_end {
            let remaining = usize::try_from(backfill_end - replay_cursor).unwrap_or(usize::MAX);
            let replay = self
                .conversations
                .replay_owned(
                    &self.owner_id,
                    &self.conversation_id,
                    replay_cursor,
                    self.page_size.min(remaining),
                    replay_detail(self.summary),
                )
                .await?;
            let mut encoded_frames = EncodedFrames::new(&replay.frames);
            let mut advanced = false;
            for mut event in replay
                .events
                .into_iter()
                .take_while(|event| event.sequence <= backfill_end)
            {
                let prepared = encoded_frames.prepare(&event)?;
                let carried = prepared.frame_bytes();
                let event_repeated_bytes =
                    encoded_frames.repeated_frame_bytes(&prepared, &seen_frame_ids);
                if frame_bytes > 0
                    && ((carried > 0 && frame_bytes + carried > MAX_WS_BACKFILL_FRAME_BYTES)
                        || (event_repeated_bytes > 0
                            && repeated_frame_bytes + event_repeated_bytes
                                > MAX_WS_BACKFILL_REPEATED_FRAME_BYTES))
                {
                    break 'pages;
                }
                let new_frame_ids: Vec<String> = prepared
                    .frame_ids()
                    .filter(|id| !seen_frame_ids.contains(*id))
                    .map(str::to_owned)
                    .collect();
                crate::conversation::present_event(&mut event, self.summary);
                let message = encoded_frames.encode_prepared("replay", &event, prepared)?;
                frame_bytes += carried;
                repeated_frame_bytes += event_repeated_bytes;
                seen_frame_ids.extend(new_frame_ids);
                replay_cursor = event.sequence;
                advanced = true;
                queue_frame(&self.outgoing, Outbound::Text(message.text))
                    .await
                    .map_err(|_| AppError::StreamClosed)?;
            }
            if !advanced {
                return Err(AppError::Conflict(format!(
                    "conversation {} replay did not reach sequence {backfill_end}",
                    self.conversation_id
                )));
            }
        }
        Ok(BackfillProgress {
            next_sequence: replay_cursor,
            high_water,
        })
    }

    /// Forwards live events until the stream ends. Returns the conversation
    /// scoped error frame to report when gap or lag recovery failed.
    async fn forward_live(
        &self,
        mut receiver: ConversationSubscription,
        high_water: u64,
    ) -> Option<Value> {
        let conversations = &self.conversations;
        let outgoing = &self.outgoing;
        let owner_id = &self.owner_id;
        let conversation_id = &self.conversation_id;
        let page_size = self.page_size;
        let mut delivered_through = high_water;
        loop {
            match receiver.recv().await {
                Ok(event) if event.sequence > delivered_through => {
                    if event.sequence > delivered_through + 1 {
                        let recovery = async {
                            while delivered_through + 1 < event.sequence {
                                let replay = conversations
                                    .replay_owned(
                                        owner_id,
                                        conversation_id,
                                        delivered_through,
                                        page_size,
                                        ReplayDetail::Full,
                                    )
                                    .await?;
                                let mut encoded_frames = EncodedFrames::new(&replay.frames);
                                let previous = delivered_through;
                                for mut missing in replay
                                    .events
                                    .into_iter()
                                    .take_while(|missing| missing.sequence < event.sequence)
                                {
                                    if missing.sequence != delivered_through + 1 {
                                        return Err(AppError::Conflict(
                                            "Conversation replay contains a sequence gap"
                                                .to_owned(),
                                        ));
                                    }
                                    crate::conversation::present_event(&mut missing, false);
                                    let message =
                                        encoded_frames.encode_message("replay", &missing)?;
                                    outgoing
                                        .send(Outbound::Text(message.text))
                                        .await
                                        .map_err(|_| AppError::StreamClosed)?;
                                    delivered_through = missing.sequence;
                                }
                                if previous == delivered_through {
                                    return Err(AppError::Conflict(
                                        "Conversation sequence gap could not be recovered"
                                            .to_owned(),
                                    ));
                                }
                            }
                            Ok::<(), AppError>(())
                        }
                        .await;
                        if let Err(error) = recovery {
                            let mut frame = error_response(None, error);
                            frame["payload"]["conversationId"] = json!(conversation_id);
                            return Some(frame);
                        }
                    }
                    // The published event is the stored record: the same
                    // ciphertext the journal holds goes out unchanged, encoded
                    // once for every subscription.
                    let text = match live_event_text(&event) {
                        Ok(text) => text,
                        Err(error) => {
                            // Not delivered: replay it from the journal like
                            // a lagged event, so the client never has a hole.
                            warn!(
                                conversation_id,
                                sequence = event.sequence,
                                error = %error,
                                "failed to encode live conversation event; replaying it"
                            );
                            match self.recover_lag(&mut delivered_through, 1).await {
                                Ok(()) => continue,
                                Err(LiveExit::Closed) => break,
                                Err(LiveExit::Failed(frame)) => return Some(frame),
                            }
                        }
                    };
                    if outgoing.send(Outbound::Text(text)).await.is_err() {
                        break;
                    }
                    delivered_through = event.sequence;
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    match self.recover_lag(&mut delivered_through, skipped).await {
                        Ok(()) => {}
                        Err(LiveExit::Closed) => break,
                        Err(LiveExit::Failed(frame)) => return Some(frame),
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
        None
    }

    /// Tells the client `skipped` live events were not delivered, then
    /// replays the journal from `delivered_through` up to the current last
    /// sequence.
    async fn recover_lag(&self, delivered_through: &mut u64, skipped: u64) -> Result<(), LiveExit> {
        let conversations = &self.conversations;
        let outgoing = &self.outgoing;
        let owner_id = &self.owner_id;
        let conversation_id = &self.conversation_id;
        let page_size = self.page_size;
        if outgoing
            .send(stream_lagged_frame(conversation_id, skipped).into())
            .await
            .is_err()
        {
            return Err(LiveExit::Closed);
        }
        let mut through = *delivered_through;
        let recovery = async {
            let recovery_high_water = conversations
                .get_owned(owner_id, conversation_id)
                .await?
                .last_sequence;
            while through < recovery_high_water {
                let replay = conversations
                    .replay_owned(
                        owner_id,
                        conversation_id,
                        through,
                        page_size,
                        ReplayDetail::Full,
                    )
                    .await?;
                let mut encoded_frames = EncodedFrames::new(&replay.frames);
                let mut advanced = false;
                for mut event in replay.events.into_iter().take_while(|event| {
                    event.sequence <= recovery_high_water
                }) {
                    through = event.sequence;
                    advanced = true;
                    crate::conversation::present_event(&mut event, false);
                    let message = encoded_frames.encode_message("replay", &event)?;
                    outgoing
                        .send(Outbound::Text(message.text))
                        .await
                        .map_err(|_| AppError::StreamClosed)?;
                }
                if !advanced {
                    return Err(AppError::Conflict(format!(
                        "conversation {conversation_id} replay did not reach sequence {recovery_high_water}"
                    )));
                }
            }
            Ok::<(), AppError>(())
        }
        .await;
        // Events replayed before a failure count as delivered.
        *delivered_through = through;
        recovery.map_err(|error| {
            let mut frame = error_response(None, error);
            frame["payload"]["conversationId"] = json!(conversation_id);
            LiveExit::Failed(frame)
        })
    }
}

/// Why live forwarding stopped early.
pub(super) enum LiveExit {
    /// The connection's outgoing queue is gone.
    Closed,
    /// Recovery failed; the conversation-scoped error frame to report.
    Failed(Value),
}

/// Tells the client a subscription's live stream skipped events that are
/// being replayed from the journal. It has no request id; `conversationId`
/// scopes it so clients do not treat it as a connection-level error.
pub(super) fn stream_lagged_frame(conversation_id: &str, skipped: u64) -> Value {
    json!({
        "type": "server.error",
        "payload": {
            "code": "EVENT_STREAM_LAGGED",
            "message": format!("conversation {conversation_id} stream lagged by {skipped} events; replaying persisted events"),
            "conversationId": conversation_id,
        }
    })
}
