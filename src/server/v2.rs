mod commands;
mod conversations;
mod dto;
mod git_handlers;
mod providers;
mod subscriptions;
mod workspaces;

#[cfg(test)]
mod tests;

use std::path::Path;

use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, Method, Uri};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::device_auth;
use crate::error::AppError;
use crate::provider::ConversationSupervisor;
use crate::workspace_paths::validate_workspace_directory;

use super::agent_providers;
use super::history_keys;
use super::websocket::{self, AuthContext};

use commands::*;
use conversations::*;
use dto::*;
use git_handlers::*;
use providers::*;
use subscriptions::*;
use workspaces::*;

pub(crate) use workspaces::{is_allowed_browser_target, validate_browser_url};
pub(super) use workspaces::{mime_for_name, ApiJson};

pub fn routes(state: &AppState) -> Router<AppState> {
    // `/v2/version` stays unauthenticated (daemon self-checks and connection
    // cards poll it). Every other route — HTTP and the `/v2/ws` upgrade —
    // requires a paired device signature, verified by `device_auth_middleware`.
    let public = Router::new().route("/v2/version", get(version));
    let authenticated = authenticated_routes().route_layer(axum::middleware::from_fn_with_state(
        state.clone(),
        device_auth::device_auth_middleware,
    ));
    public.merge(authenticated)
}

fn authenticated_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v2/workspaces",
            get(workspaces)
                .put(replace_workspaces)
                .layer(DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route("/v2/workspaces/{workspace_id}", delete(delete_workspace))
        .route(
            "/v2/kanban/tasks",
            get(kanban_tasks).put(replace_kanban_tasks).layer(
                // 500 tasks bounded by a 200-char title and 2k-char description
                // stay well under 2 MiB even fully escaped.
                DefaultBodyLimit::max(4 * 1024 * 1024),
            ),
        )
        .route("/v2/workspace/entries", get(workspace_entries))
        .route(
            "/v2/workspace/directories",
            get(workspace_directories).post(create_workspace_directory),
        )
        .route(
            "/v2/workspace/file",
            get(workspace_file)
                .put(save_workspace_file)
                // Two 1 MiB strings may each expand sixfold when JSON escaped.
                .layer(DefaultBodyLimit::max(
                    12 * MAX_WORKSPACE_TEXT_BYTES + 64 * 1024,
                )),
        )
        .route("/v2/git/scan", get(git_scan))
        .route("/v2/git/run", post(git_run))
        .route("/v2/git/workspace", get(git_workspace))
        .route("/v2/git/pull-request", get(git_pull_request))
        .route("/v2/git/pull-requests", get(git_pull_requests))
        .route("/v2/git/issues", get(git_issues))
        .route("/v2/git/runs", get(git_runs))
        .route("/v2/git/status", get(git_status))
        .route("/v2/git/log", get(git_log))
        .route("/v2/git/diff", get(git_diff))
        .route("/v2/git/operation", post(git_operation))
        .route("/v2/browser/fetch", post(browser_fetch))
        .merge(super::browser_proxy::routes())
        .route("/v2/providers", get(providers))
        .route("/v2/providers/versions", get(provider_versions))
        .route(
            "/v2/providers/{provider}/upgrade",
            post(upgrade_provider_cli),
        )
        .route(
            "/v2/providers/{provider}/install",
            post(install_provider_cli),
        )
        .route(
            "/v2/providers/antigravity/integration",
            delete(remove_antigravity_integration),
        )
        .route(
            "/v2/providers/upgrades/{operation_id}",
            get(provider_upgrade_operation),
        )
        .route("/v2/providers/models", get(provider_models))
        .route("/v2/providers/image-input", get(provider_image_input))
        .route("/v2/providers/commands", get(provider_commands))
        .merge(agent_providers::routes())
        .merge(super::api_keys::routes())
        .merge(super::agent_calling::routes())
        .merge(super::quota::routes())
        .merge(super::history_cleanup::routes())
        .merge(super::native_history::routes())
        .merge(super::cli_settings::routes())
        .merge(super::pi_plugins::routes())
        .merge(super::omp_plugins::routes())
        .merge(super::pi_agent_templates::routes())
        .merge(super::dsh_plugins::routes())
        .merge(super::pi_mcp::routes())
        .merge(super::cli_instructions::routes())
        .merge(super::agent_presets::routes())
        .merge(super::transcription::routes())
        .merge(super::auto_title::routes())
        .merge(super::ssh::routes())
        .merge(super::agent_desktop::routes())
        .merge(super::remote::routes())
        .merge(super::uploads::routes())
        .route(
            "/v2/conversations/{conversation_id}/runtime/stop",
            post(stop_provider_runtime),
        )
        .route(
            "/v2/conversations/{conversation_id}/background-tasks/stop",
            post(stop_background_tasks),
        )
        .route(
            "/v2/conversations/{conversation_id}/warm",
            post(warm_conversation),
        )
        .route("/v2/catalog/skills", get(skills).post(create_skill))
        .route(
            "/v2/catalog/skills/{resource_id}",
            get(skill_resource).put(update_skill).delete(delete_skill),
        )
        .route(
            "/v2/catalog/skills/bundle",
            post(create_skill_bundle).layer(DefaultBodyLimit::max(
                crate::catalog::MAX_SKILL_BUNDLE_REQUEST_BYTES,
            )),
        )
        .route(
            "/v2/catalog/skills/{resource_id}/bundle",
            get(skill_bundle)
                .put(replace_skill_bundle)
                .layer(DefaultBodyLimit::max(
                    crate::catalog::MAX_SKILL_BUNDLE_REQUEST_BYTES,
                )),
        )
        .route("/v2/catalog/mcp", get(mcp).post(create_mcp))
        .route(
            "/v2/catalog/mcp/{resource_id}",
            get(mcp_config).put(update_mcp).delete(delete_mcp),
        )
        .route(
            "/v2/conversations",
            get(list_conversations).post(create_conversation),
        )
        .route(
            "/v2/conversations/{conversation_id}",
            get(get_conversation)
                .patch(update_conversation)
                .delete(delete_conversation),
        )
        .route(
            "/v2/conversations/{conversation_id}/events",
            get(replay_conversation),
        )
        .route(
            "/v2/conversations/{conversation_id}/turns",
            get(conversation_turns),
        )
        .route(
            "/v2/conversations/{conversation_id}/checkpoints",
            get(conversation_checkpoints),
        )
        .route(
            "/v2/conversations/{conversation_id}/checkpoints/{checkpoint_id}/preview",
            get(conversation_checkpoint_preview),
        )
        .route(
            "/v2/conversations/{conversation_id}/prompt",
            post(prompt_conversation),
        )
        .route(
            "/v2/conversations/{conversation_id}/cancel",
            post(cancel_conversation),
        )
        .route(
            "/v2/conversations/{conversation_id}/interrupt",
            post(cancel_conversation),
        )
        .route(
            "/v2/conversations/{conversation_id}/permissions/{permission_id}",
            post(resolve_permission),
        )
        .route("/v2/ws", get(ws))
}

/// Daemon self-checks and connection cards poll this without a credential,
/// matching the historical `/v1/version` contract. Anonymous callers only learn
/// the name and versions; the data directory and workspace roots need a valid
/// device signature (or, with auth disabled, a request from a local origin).
/// An invalid or replayed signature is treated as anonymous rather than
/// rejected so a probe before pairing still sees the daemon.
pub(super) async fn version(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    forwarded: Option<axum::Extension<crate::listen_addrs::Forwarded>>,
    extensions: axum::http::Extensions,
) -> Json<VersionResponse> {
    let trusted = if state.config.security.enable_auth {
        state
            .device_auth
            .authenticate(&method, uri.path(), uri.query(), &headers, &[])
            .is_ok()
    } else {
        forwarded.is_none() && device_auth::ensure_local_request(&headers, &uri).is_ok()
    };
    let paths = trusted.then(|| VersionPaths {
        data_dir: state.config.data_dir.display().to_string(),
        workspace_root: state.config.primary_workspace_root().display().to_string(),
        workspace_roots: state
            .config
            .workspace_roots
            .iter()
            .map(|root| root.display().to_string())
            .collect(),
        scratch_workspace_root: state.config.scratch_workspace_root().display().to_string(),
        path_mappings: state.config.deployment.path_mappings.clone(),
        private_conversation_storage: crate::private_dirs::root().storage(),
    });
    Json(VersionResponse {
        name: env!("CARGO_PKG_NAME"),
        version: crate::version::APP_VERSION,
        deployment: state.config.deployment.kind.as_str(),
        paths,
        history_encryption: HISTORY_ENCRYPTION_VERSION,
        history_wraps_batch: super::history_keys::HISTORY_WRAPS_BATCH_VERSION,
        list_events: LIST_EVENTS_VERSION,
        terminal_replay: crate::local_terminal::TERMINAL_REPLAY_VERSION,
        terminal_snapshot: crate::local_terminal::TERMINAL_SNAPSHOT_VERSION,
        terminal_flow: crate::local_terminal::TERMINAL_FLOW_VERSION,
        mesh: state.mesh.as_ref().map(|_| super::mesh::MESH_VERSION),
        node_id: state.mesh.as_ref().map(|mesh| mesh.node_id().to_owned()),
        mesh_hub: state.mesh.as_ref().map(|_| true),
        read_sync: super::read_positions::READ_SYNC_VERSION,
        checkpoints: state
            .conversations
            .checkpoints_available()
            .then_some(CHECKPOINTS_VERSION),
        upload_replace: UPLOAD_REPLACE_VERSION,
        upload_link: super::uploads::caller_may_link(&headers, &extensions)
            .then_some(UPLOAD_LINK_VERSION),
        transcription: super::transcription::TRANSCRIPTION_VERSION,
        auto_title: super::auto_title::AUTO_TITLE_VERSION,
    })
}

/// `/v2/version` `uploadReplace`: `PUT /v2/uploads?replace=true`.
const UPLOAD_REPLACE_VERSION: u8 = 1;

/// `/v2/version` `uploadLink`: `POST /v2/uploads/link`.
const UPLOAD_LINK_VERSION: u8 = 1;

/// `/v2/version` `listEvents`: global `conversation.list.updated` announcements.
const LIST_EVENTS_VERSION: u8 = 1;

/// `/v2/version` `checkpoints`: turn checkpoints, their preview and
/// `conversation.rollback` (docs/API.md, "Checkpoints").
const CHECKPOINTS_VERSION: u8 = 1;

/// Returns `304 Not Modified` when `If-None-Match` matches the serialized JSON
/// body's content ETag, otherwise `200 OK` with `ETag` and the JSON body.
fn json_with_etag<T: Serialize>(
    headers: &HeaderMap,
    value: &T,
) -> Result<axum::response::Response, AppError> {
    use sha2::Digest as _;
    let bytes = serde_json::to_vec(value)?;
    let digest = sha2::Sha256::digest(&bytes);
    let mut etag = String::with_capacity(38);
    etag.push_str("\"v1-");
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut etag, "{byte:02x}");
    }
    etag.push('"');
    cached_json_with_etag(headers, &etag, std::sync::Arc::from(bytes))
}

/// Serves a pre-serialized JSON body and ETag, returning `304 Not Modified`
/// immediately when `If-None-Match` matches.
fn cached_json_with_etag(
    headers: &HeaderMap,
    etag: &str,
    body: std::sync::Arc<[u8]>,
) -> Result<axum::response::Response, AppError> {
    let matched = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|raw| etag_matches(raw, etag));
    let etag_value =
        axum::http::HeaderValue::from_str(etag).map_err(|error| AppError::Anyhow(error.into()))?;
    if matched {
        return axum::response::Response::builder()
            .status(axum::http::StatusCode::NOT_MODIFIED)
            .header(axum::http::header::ETAG, etag_value)
            .body(axum::body::Body::empty())
            .map_err(|error| AppError::Anyhow(error.into()));
    }
    axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .header(axum::http::header::ETAG, etag_value)
        .body(axum::body::Body::from(axum::body::Bytes::from_owner(body)))
        .map_err(|error| AppError::Anyhow(error.into()))
}

fn etag_matches(if_none_match: &str, current: &str) -> bool {
    fn normalize(tag: &str) -> &str {
        let trimmed = tag.trim();
        trimmed.strip_prefix("W/").unwrap_or(trimmed)
    }
    let target = normalize(current);
    if_none_match.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || normalize(candidate) == target
    })
}

pub(super) fn require_auth(state: &AppState, headers: &HeaderMap) -> Result<AuthContext, AppError> {
    device_auth::verified_context(state, headers)
}

fn error_response(id: Option<String>, error: AppError) -> Value {
    let mut payload = json!({ "code": error.code(), "message": error.to_string() });
    if let Some(region) = error.claude_region() {
        payload["region"] = json!(region);
    }
    json!({ "id": id, "type": "server.error", "payload": payload })
}
