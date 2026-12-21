use super::*;
use crate::conversation::{ConversationEvent, ConversationManifest, ReplayDetail};
use crate::provider::{CancelOutcome, PermissionDecision};
use crate::server::read_positions;
use std::sync::Arc;

pub(super) async fn warm_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
) -> Result<Json<Value>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let skipped = state
        .conversations
        .warm_owned(&auth.tenant_id, &conversation_id)
        .await?;
    Ok(Json(warm_result(&conversation_id, skipped)))
}

/// The result of `conversation.warm`: `reason` names why it was skipped.
pub(super) fn warm_result(conversation_id: &str, skipped: Option<&str>) -> Value {
    let mut result = json!({ "conversationId": conversation_id, "warmed": skipped.is_none() });
    if let Some(reason) = skipped {
        result["reason"] = json!(reason);
    }
    result
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ListConversationsQuery {
    /// Also list agent-call children (`parentConversationId` set).
    #[serde(default)]
    pub(super) include_children: bool,
}

pub(super) async fn list_conversations(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListConversationsQuery>,
) -> Result<axum::response::Response, AppError> {
    let auth = require_auth(&state, &headers)?;
    let snapshot = state
        .conversations
        .list_owned_snapshot(&auth.tenant_id, query.include_children)
        .await?;
    cached_json_with_etag(&headers, &snapshot.etag, snapshot.body)
}

pub(super) async fn create_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateConversationRequest>,
) -> Result<Json<ConversationManifest>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let manifest = create_requested_conversation(&state, &auth.tenant_id, request).await?;
    Ok(Json(manifest))
}

pub(super) async fn get_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
) -> Result<Json<ConversationManifest>, AppError> {
    let auth = require_auth(&state, &headers)?;
    Ok(Json(
        state
            .conversations
            .get_owned(&auth.tenant_id, &conversation_id)
            .await?,
    ))
}

pub(super) async fn update_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
    Json(request): Json<UpdateConversationRequest>,
) -> Result<Json<ConversationManifest>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let manifest = state
        .conversations
        .update_metadata_owned(
            &auth.tenant_id,
            &conversation_id,
            request.title.map(Some),
            request.archived,
        )
        .await?;
    Ok(Json(manifest))
}

pub(super) async fn delete_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
) -> Result<Json<Value>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let manifest = state
        .conversations
        .delete_owned(&auth.tenant_id, &conversation_id)
        .await?;
    Ok(Json(
        json!({ "conversationId": manifest.id, "deleted": true }),
    ))
}

pub(super) async fn replay_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
    Query(query): Query<ReplayQuery>,
) -> Result<impl IntoResponse, AppError> {
    let auth = require_auth(&state, &headers)?;
    ensure_history_client(
        query
            .history_encryption
            .is_some_and(|version| version >= HISTORY_ENCRYPTION_VERSION),
    )?;
    let summary = summary_detail(query.detail.as_deref())?;
    let detail = replay_detail(summary);
    let limit = query.limit.unwrap_or(200);
    // `beforeSequence` pages backwards through the journal for lazy history
    // loading; `hasMore` then reports whether earlier events remain.
    let mut replay = match query.before_sequence {
        Some(before_sequence) => {
            state
                .conversations
                .replay_before_owned(
                    &auth.tenant_id,
                    &conversation_id,
                    before_sequence,
                    limit,
                    detail,
                )
                .await?
        }
        None => {
            state
                .conversations
                .replay_owned(
                    &auth.tenant_id,
                    &conversation_id,
                    query.after_sequence.unwrap_or(0),
                    limit,
                    detail,
                )
                .await?
        }
    };
    for event in &mut replay.events {
        crate::conversation::present_event(event, summary);
    }
    // History pages (a private conversation's in plaintext) must not land
    // in an HTTP cache.
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(serde_json::to_value(replay)?),
    ))
}

/// Turn outline: every user prompt's sequence, plus a page of those
/// `message.created` events (newest first, returned ascending) so a client
/// can label and jump to turns it has not loaded. Summary detail by default.
pub(super) async fn conversation_checkpoints(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
) -> Result<impl IntoResponse, AppError> {
    let auth = require_auth(&state, &headers)?;
    let checkpoints = state
        .conversations
        .list_checkpoints_owned(&auth.tenant_id, &conversation_id)
        .await?;
    Ok(Json(json!({
        "conversationId": conversation_id,
        "checkpoints": checkpoints,
    })))
}

pub(super) async fn conversation_checkpoint_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((conversation_id, checkpoint_id)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, AppError> {
    let auth = require_auth(&state, &headers)?;
    let preview = state
        .conversations
        .preview_checkpoint_owned(&auth.tenant_id, &conversation_id, &checkpoint_id)
        .await?;
    Ok(Json(preview))
}

pub(super) async fn conversation_turns(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
    Query(query): Query<TurnsQuery>,
) -> Result<impl IntoResponse, AppError> {
    let auth = require_auth(&state, &headers)?;
    ensure_history_client(
        query
            .history_encryption
            .is_some_and(|version| version >= HISTORY_ENCRYPTION_VERSION),
    )?;
    let summary = summary_detail(Some(query.detail.as_deref().unwrap_or("summary")))?;
    let mut page = state
        .conversations
        .user_messages_owned(
            &auth.tenant_id,
            &conversation_id,
            query.after_sequence.unwrap_or(0),
            query.before_sequence,
            query.limit.unwrap_or(100),
            replay_detail(summary),
        )
        .await?;
    for event in &mut page.events {
        crate::conversation::present_event(event, summary);
    }
    let mut body = json!({
        "conversationId": conversation_id,
        "sequences": page.sequences.as_slice(),
        "events": page.events,
        "hasMore": page.has_more,
        "beforeSequence": page.before_sequence,
    });
    if !page.frames.is_empty() {
        body["frames"] = Value::Object(page.frames);
    }
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(body),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TurnsQuery {
    /// Exclusive lower bound of the page's user messages.
    #[serde(default)]
    pub(super) after_sequence: Option<u64>,
    /// Newest user message of the page: `sequence <= beforeSequence`.
    #[serde(default)]
    pub(super) before_sequence: Option<u64>,
    #[serde(default)]
    pub(super) limit: Option<usize>,
    /// `summary` (default) or `full`.
    #[serde(default)]
    pub(super) detail: Option<String>,
    #[serde(default)]
    pub(super) history_encryption: Option<u8>,
}

pub(super) fn replay_detail(summary: bool) -> ReplayDetail {
    if summary {
        ReplayDetail::Summary
    } else {
        ReplayDetail::Full
    }
}

/// One `conversation.event` frame. A sealed-segment record of an encrypted
/// conversation carries the ciphertext frames it refers to beside it
/// (top-level `frames`, §5.3), since each socket message is decrypted on
/// its own.
/// Wire shape of a `conversation.event` message, serialized straight to text
/// (no intermediate `Value`).
#[derive(Serialize)]
pub(super) struct ConversationEventMessage<'a> {
    #[serde(rename = "type")]
    pub(super) message_type: &'static str,
    pub(super) delivery: &'a str,
    pub(super) payload: &'a ConversationEvent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) frames: Option<&'a serde_json::value::RawValue>,
}

/// A `conversation.event` message ready to queue, plus the bytes of the
/// sealed frames it repeats (the backfill budget counts these).
pub(super) struct EncodedEventMessage {
    pub(super) text: Arc<str>,
    pub(super) frame_bytes: usize,
}

pub(super) fn conversation_event_message(
    delivery: &str,
    event: &ConversationEvent,
    frames: &serde_json::Map<String, Value>,
) -> Result<EncodedEventMessage, AppError> {
    let referenced = crate::conversation::event_frames(event, frames);
    let referenced = if referenced.is_empty() {
        None
    } else {
        Some(serde_json::value::to_raw_value(&referenced)?)
    };
    let text = serde_json::to_string(&ConversationEventMessage {
        message_type: "conversation.event",
        delivery,
        payload: event,
        frames: referenced.as_deref(),
    })?;
    Ok(EncodedEventMessage {
        text: text.into(),
        frame_bytes: referenced.as_ref().map_or(0, |frames| frames.get().len()),
    })
}

/// The live `conversation.event` text for a published event, encoded by the
/// first subscription that forwards it and shared by all others.
pub(super) fn live_event_text(
    event: &crate::conversation::SharedConversationEvent,
) -> Result<Arc<str>, AppError> {
    Ok(event.wire().get_or_encode(|| {
        let mut presented: std::borrow::Cow<'_, ConversationEvent> =
            std::borrow::Cow::Borrowed(event);
        if crate::conversation::full_presentation_changes(event) {
            crate::conversation::present_event(presented.to_mut(), false);
        }
        serde_json::to_string(&ConversationEventMessage {
            message_type: "conversation.event",
            delivery: "live",
            payload: &presented,
            frames: None,
        })
    })?)
}

/// Shared `detail` switch of HTTP event pages and websocket backfill:
/// `full` (default) or `summary`, which folds process-only payloads.
pub(super) fn summary_detail(detail: Option<&str>) -> Result<bool, AppError> {
    match detail.unwrap_or("full") {
        "full" => Ok(false),
        "summary" => Ok(true),
        _ => Err(AppError::InvalidRequest(
            "events detail must be \"full\" or \"summary\"".to_owned(),
        )),
    }
}

pub(super) async fn prompt_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
    Json(request): Json<PromptRequest>,
) -> Result<Json<Value>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let seen = read_positions::sequence_before_send(
        &state.conversations,
        &auth.tenant_id,
        &conversation_id,
    )
    .await;
    let turn_id = state
        .conversations
        .prompt_owned(
            &auth.tenant_id,
            &conversation_id,
            request
                .options
                .into_prompt(request.client_request_id, request.text),
        )
        .await?;
    read_positions::mark_sent(
        &state.conversations,
        &state.events,
        &auth.tenant_id,
        &conversation_id,
        seen,
    )
    .await;
    Ok(Json(
        json!({ "conversationId": conversation_id, "turnId": turn_id }),
    ))
}

/// `POST /v2/conversations/{id}/cancel` (and `/interrupt`). The body is
/// optional: empty, or `{"turnId": "..."}` to stop only that turn.
pub(super) async fn cancel_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let request: CancelConversationRequest = if body.trim_ascii().is_empty() {
        CancelConversationRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|error| {
            AppError::InvalidRequest(format!("invalid cancel request body: {error}"))
        })?
    };
    let outcome = state
        .conversations
        .cancel_owned(
            &auth.tenant_id,
            &conversation_id,
            request.turn_id.as_deref(),
        )
        .await?;
    Ok(Json(cancel_result(
        &conversation_id,
        request.turn_id.as_deref(),
        outcome,
    )))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CancelConversationRequest {
    #[serde(default)]
    pub(super) turn_id: Option<String>,
}

/// Cancel result shared by REST and WebSocket. Without a turn id the reply is
/// unchanged from before turn ids existed; with one it says whether that turn
/// was stopped, and otherwise which turn is active (a no-op, not an error).
pub(super) fn cancel_result(
    conversation_id: &str,
    turn_id: Option<&str>,
    outcome: CancelOutcome,
) -> Value {
    match (turn_id, outcome) {
        (None, _) => json!({ "conversationId": conversation_id, "accepted": true }),
        (Some(turn_id), CancelOutcome::Signalled) => json!({
            "conversationId": conversation_id,
            "accepted": true,
            "turnId": turn_id,
            "cancelled": true,
        }),
        (Some(turn_id), CancelOutcome::NotActive { active_turn_id }) => json!({
            "conversationId": conversation_id,
            "accepted": true,
            "turnId": turn_id,
            "cancelled": false,
            "activeTurnId": active_turn_id,
        }),
    }
}

pub(super) async fn resolve_permission(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((conversation_id, permission_id)): AxumPath<(String, String)>,
    Json(decision): Json<PermissionDecision>,
) -> Result<Json<Value>, AppError> {
    let auth = require_auth(&state, &headers)?;
    state
        .conversations
        .resolve_permission_owned(
            &auth.tenant_id,
            &auth.principal_id,
            &conversation_id,
            &permission_id,
            decision,
        )
        .await?;
    Ok(Json(json!({
        "conversationId": conversation_id,
        "permissionId": permission_id,
        "accepted": true,
    })))
}

pub(super) async fn create_requested_conversation(
    state: &AppState,
    owner_id: &str,
    request: CreateConversationRequest,
) -> Result<ConversationManifest, AppError> {
    let provider = match request.provider {
        Some(provider) => provider,
        None => state
            .config
            .agent
            .default_agent
            .parse()
            .map_err(AppError::InvalidRequest)?,
    };
    if request.ephemeral {
        if request.scratch_workspace {
            return Err(AppError::InvalidRequest(
                "a private conversation needs a workspace; scratchWorkspace cannot be private"
                    .to_owned(),
            ));
        }
        let workspace = request.workspace.ok_or_else(|| {
            AppError::InvalidRequest("a private conversation needs a workspace".to_owned())
        })?;
        return state
            .conversations
            .create_private_owned_with_auto_title(
                owner_id,
                provider,
                workspace,
                request.title,
                request.provider_profile,
                request.auto_title,
            )
            .await;
    }
    match (request.scratch_workspace, request.workspace) {
        (true, None) => {
            state
                .conversations
                .create_scratch_owned_with_auto_title(
                    owner_id,
                    provider,
                    request.title,
                    request.provider_profile,
                    request.auto_title,
                )
                .await
        }
        (true, Some(_)) => Err(AppError::InvalidRequest(
            "scratchWorkspace cannot be combined with workspace".to_owned(),
        )),
        (false, Some(workspace)) => {
            state
                .conversations
                .create_owned_with_auto_title(
                    owner_id,
                    provider,
                    workspace,
                    request.title,
                    request.provider_profile,
                    request.auto_title,
                )
                .await
        }
        (false, None) => Err(AppError::InvalidRequest(
            "workspace path is required".to_owned(),
        )),
    }
}
