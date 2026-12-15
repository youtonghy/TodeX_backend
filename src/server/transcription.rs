//! `/v2/transcription/settings` and `POST /v2/transcriptions` — speech to
//! text for the clients' voice input (see [`crate::transcription`]). Changing
//! the settings needs a signed device even on loopback: they decide where
//! recordings and API keys are sent.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::error::AppError;
use crate::transcription::{
    self, Transcript, TranscriptionSettings, TranscriptionView, MAX_AUDIO_BYTES,
};

use super::agent_providers::require_signed_device;
use super::v2::require_auth;
use super::websocket;

/// `/v2/version` `transcription`: these routes exist.
pub(super) const TRANSCRIPTION_VERSION: u8 = 1;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v2/transcription/settings",
            get(read_settings).put(write_settings),
        )
        .route(
            "/v2/transcriptions",
            post(transcribe).layer(DefaultBodyLimit::max(MAX_AUDIO_BYTES)),
        )
}

async fn read_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<TranscriptionView>, AppError> {
    require_auth(&state, &headers)?;
    Ok(Json(load(&state).await?.view()))
}

async fn write_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<TranscriptionView>, AppError> {
    let auth = require_signed_device(&state, &headers, "editing voice input settings")?;
    let input: TranscriptionSettings = serde_json::from_value(body).map_err(|error| {
        AppError::InvalidRequest(format!("invalid voice input settings: {error}"))
    })?;
    let data_dir = state.config.data_dir.clone();
    let saved = blocking(move || transcription::save(&data_dir, input)).await?;
    let event = crate::event::EventRecord::new(
        "transcription.audit",
        None,
        None,
        None,
        json!({
            "principal_id": auth.principal_id,
            "tenant_id": auth.tenant_id,
            "token_id": auth.token_id,
            "action": "update",
            "values": { "provider": saved.provider },
        }),
    );
    websocket::append_audit_event(&state, &event).await?;
    Ok(Json(saved.view()))
}

async fn transcribe(
    State(state): State<AppState>,
    headers: HeaderMap,
    audio: Bytes,
) -> Result<Json<Transcript>, AppError> {
    require_auth(&state, &headers)?;
    let settings = load(&state).await?;
    transcription::transcribe(&settings, audio).await.map(Json)
}

async fn load(state: &AppState) -> Result<TranscriptionSettings, AppError> {
    let data_dir = state.config.data_dir.clone();
    blocking(move || transcription::load(&data_dir)).await
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| AppError::Anyhow(error.into()))?
}
