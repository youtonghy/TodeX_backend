//! `/v2/agent-presets` — the agent presets other agents start through the
//! `todex_agents` MCP server (see [`crate::agent_presets`]). Reads need a
//! paired device; writes need a signed device even on loopback: a preset's
//! system prompt steers an agent that runs commands on this host.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, put};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::agent_presets::{
    self, AgentPreset, AgentPresetInput, AgentPresetList, AgentPresetStore,
};
use crate::app_state::AppState;
use crate::error::AppError;

use super::agent_providers::require_signed_device;
use super::v2::require_auth;
use super::websocket::{self, AuthContext};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v2/agent-presets", get(list).post(create))
        .route("/v2/agent-presets/{id}", put(update).delete(delete))
}

const EDIT_ACTION: &str = "editing agent presets";

fn store(state: &AppState) -> AgentPresetStore {
    AgentPresetStore::new(&state.config.data_dir)
}

fn input(body: Value) -> Result<AgentPresetInput, AppError> {
    serde_json::from_value(body)
        .map_err(|error| AppError::InvalidRequest(format!("invalid agent preset: {error}")))
}

async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AgentPresetList>, AppError> {
    require_auth(&state, &headers)?;
    let store = store(&state);
    blocking(move || agent_presets::list(&store))
        .await
        .map(Json)
}

async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<AgentPreset>), AppError> {
    let auth = require_signed_device(&state, &headers, EDIT_ACTION)?;
    let input = input(body)?;
    let store = store(&state);
    let preset = blocking(move || agent_presets::create(&store, input)).await?;
    append_audit(&state, &auth, "create", &preset).await?;
    Ok((StatusCode::CREATED, Json(preset)))
}

async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Result<Json<AgentPreset>, AppError> {
    let auth = require_signed_device(&state, &headers, EDIT_ACTION)?;
    // The preset fields are checked strictly by `input`; `revision` is the
    // one field an update adds.
    let revision = body
        .as_object_mut()
        .and_then(|fields| fields.remove("revision"))
        .and_then(|revision| revision.as_u64())
        .ok_or_else(|| {
            AppError::InvalidRequest("invalid agent preset: revision is required".to_owned())
        })?;
    let input = input(body)?;
    let store = store(&state);
    let preset = blocking(move || agent_presets::update(&store, &id, revision, input)).await?;
    append_audit(&state, &auth, "update", &preset).await?;
    Ok(Json(preset))
}

async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, AppError> {
    let auth = require_signed_device(&state, &headers, EDIT_ACTION)?;
    let store = store(&state);
    let deleted = id.clone();
    blocking(move || agent_presets::delete(&store, &deleted)).await?;
    audit(&state, &auth, "delete", json!({ "id": id })).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn append_audit(
    state: &AppState,
    auth: &AuthContext,
    action: &str,
    preset: &AgentPreset,
) -> Result<(), AppError> {
    audit(
        state,
        auth,
        action,
        json!({
            "id": preset.id,
            "name": preset.name,
            "agent": preset.agent,
            "model": preset.model,
            "reasoningEffort": preset.reasoning_effort,
        }),
    )
    .await
}

async fn audit(
    state: &AppState,
    auth: &AuthContext,
    action: &str,
    values: Value,
) -> Result<(), AppError> {
    let event = crate::event::EventRecord::new(
        "agent_presets.audit",
        None,
        None,
        None,
        json!({
            "principal_id": auth.principal_id,
            "tenant_id": auth.tenant_id,
            "token_id": auth.token_id,
            "action": action,
            "values": values,
        }),
    );
    websocket::append_audit_event(state, &event).await?;
    Ok(())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| AppError::Anyhow(error.into()))?
}
