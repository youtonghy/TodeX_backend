//! `/v2/auto-title/settings` and `POST /v2/conversations/{id}/auto-title` —
//! automatic conversation title configuration and on-demand regeneration (see
//! [`crate::auto_title`]). Changing settings needs a signed device even on
//! loopback: they decide where prompts and API keys are sent.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::auto_title::{self, AutoTitleSettings, AutoTitleView};
use crate::conversation::ConversationManifest;
use crate::error::AppError;

use super::agent_providers::require_signed_device;
use super::v2::require_auth;
use super::websocket;

/// `/v2/version` `autoTitle`: these routes and `CreateConversationRequest.autoTitle` exist.
pub(super) const AUTO_TITLE_VERSION: u8 = 1;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v2/auto-title/settings",
            get(read_settings).put(write_settings),
        )
        .route(
            "/v2/conversations/{conversation_id}/auto-title",
            post(generate_for_conversation),
        )
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GenerateTitleRequest {
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    reply: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateTitleResponse {
    title: String,
    manifest: ConversationManifest,
}

async fn read_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AutoTitleView>, AppError> {
    require_auth(&state, &headers)?;
    Ok(Json(load(&state).await?.view()))
}

async fn write_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<AutoTitleView>, AppError> {
    let auth = require_signed_device(&state, &headers, "editing auto-title settings")?;
    let input: AutoTitleSettings = serde_json::from_value(body).map_err(|error| {
        AppError::InvalidRequest(format!("invalid auto-title settings: {error}"))
    })?;
    let data_dir = state.config.data_dir.clone();
    let saved = blocking(move || auto_title::save(&data_dir, input)).await?;
    let event = crate::event::EventRecord::new(
        "auto_title.audit",
        None,
        None,
        None,
        json!({
            "principal_id": auth.principal_id,
            "tenant_id": auth.tenant_id,
            "token_id": auth.token_id,
            "action": "update",
            "values": {
                "enabled": saved.enabled,
                "provider": saved.provider,
            },
        }),
    );
    websocket::append_audit_event(&state, &event).await?;
    Ok(Json(saved.view()))
}

async fn generate_for_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(conversation_id): Path<String>,
    body: Option<Json<GenerateTitleRequest>>,
) -> Result<Json<GenerateTitleResponse>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let manifest = state
        .conversations
        .writable_owned(&auth.tenant_id, &conversation_id)
        .await?;
    let request = body.map(|Json(req)| req).unwrap_or_default();
    let prompt = match request
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        Some(text) => text.to_owned(),
        None => {
            // Encrypted device conversations cannot be decrypted by the daemon;
            // callers send the decrypted opening prompt over transport v2.
            extract_unencrypted_first_prompt(&state, &manifest.id)
                .await?
                .ok_or_else(|| {
                    AppError::InvalidRequest(
                        "prompt is required to generate a title for this conversation".to_owned(),
                    )
                })?
        }
    };
    let settings = load(&state).await?;
    let title = auto_title::generate(&settings, &prompt, request.reply.as_deref()).await?;
    let updated = state
        .conversations
        .update_metadata_owned(
            &auth.tenant_id,
            &conversation_id,
            Some(Some(title.clone())),
            None,
        )
        .await?;
    Ok(Json(GenerateTitleResponse {
        title,
        manifest: updated,
    }))
}

async fn extract_unencrypted_first_prompt(
    state: &AppState,
    conversation_id: &str,
) -> Result<Option<String>, AppError> {
    let replay = state
        .conversations
        .store()
        .replay(conversation_id, 0, 32)
        .await?;
    for event in replay.events {
        if event.event_type != "message.created" {
            continue;
        }
        if event.payload.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if let Some(content) = event
            .payload
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Ok(Some(content.to_owned()));
        }
    }
    Ok(None)
}

async fn load(state: &AppState) -> Result<AutoTitleSettings, AppError> {
    let data_dir = state.config.data_dir.clone();
    blocking(move || auto_title::load(&data_dir)).await
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| AppError::Anyhow(error.into()))?
}
