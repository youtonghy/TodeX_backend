use crate::time::TimestampExt;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::FileType;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::WebSocket;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, Method, Uri};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Mutex, Semaphore};
use tracing::warn;

use crate::app_state::AppState;
use crate::conversation::{
    ConversationEvent, ConversationManifest, ConversationSubscription, ProviderKind, ReplayDetail,
};
use crate::device_auth;
use crate::error::AppError;
use crate::provider::{
    read_current_version, run_install, run_upgrade, AfterPlan, CancelOutcome, CliOperationAction,
    CliUpgradeOperation, CliVersionsResponse, ConversationPrompt, ConversationSupervisor,
    FollowUpAddOutcome, ManagedCli, PermissionDecision, PromptContentRef, PromptSkillRef, Replan,
};
use crate::workspace_paths::{
    canonical_workspace_roots, containing_workspace_root, validate_workspace_directory,
    validate_workspace_directory_text,
};
use crate::workspace_store::{RejectedWorkspace, WorkspaceRecord};

use super::agent_providers;
use super::git;
use super::history_keys;
use super::websocket::{self, AuthContext};
use super::ws::codec::{self as ws_socket_codec, WsTransport};
use super::ws::socket::{self as ws_socket, send_with_deadline, FrameSlots, Outbound, SendFailure};

/// Maximum WebSocket message size for the unified `/v2/ws` socket (8MB).
/// Matches MAX_LEGACY_WS_MESSAGE_BYTES: chat attachments travel as base64
/// data URLs (up to 8 MiB per image) and the legacy plane has no outbound
/// chunking, so a tighter cap would reject source images the v1 plane accepted.
/// Client v2.ts keeps a stricter 4MB guard for `conversation.*` commands.
/// Enforced by the upgrade itself, so a larger message is never buffered; the
/// connection closes with a receive error instead.
const MAX_WS_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_WS_SUBSCRIPTIONS: usize = 128;
/// Subscription backfills run beside the read loop, at most this many at once
/// per connection.
const MAX_WS_CONCURRENT_BACKFILLS: usize = 4;
/// Sealed-frame bytes one subscription backfill may repeat across its
/// messages before it stops early with `hasMore` (history encryption).
const MAX_WS_BACKFILL_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_WS_IN_FLIGHT_OPERATIONS: usize = 16;
/// Lane commands one connection may have queued or running. A client past
/// it is not refused: the read loop waits for room, as it did when every
/// command ran inline.
const MAX_WS_LANE_COMMANDS: usize = 64;
/// Commands one lane may have queued or running. Past it the command is
/// refused at once, so one stuck conversation cannot fill the connection's
/// room and stall its read loop.
const MAX_WS_LANE_DEPTH: usize = 16;
/// Commands and subscription backfill wait at most this long for room in the
/// outgoing queue; a queue that stays full means the send side is stuck.
const WS_QUEUE_SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// How often an open `/v2/ws` connection checks that its device is still
/// paired; a revoked device's connection closes with 4401.
#[cfg(not(test))]
const WS_DEVICE_RECHECK: Duration = Duration::from_secs(5);
#[cfg(test)]
const WS_DEVICE_RECHECK: Duration = Duration::from_millis(50);
/// Teardown lets queued frames drain for this long before aborting the send task.
const WS_SEND_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const BROWSER_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const BROWSER_FETCH_BODY_LIMIT: usize = 2 * 1024 * 1024;
const MAX_WORKSPACE_TEXT_BYTES: usize = 1024 * 1024;
// Serialize compare-and-save across requests, including cancelled HTTP handlers.
static WORKSPACE_FILE_SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Command types handled natively by the v2 dispatcher. Everything else on the
/// socket is a legacy `ClientMessage` (`terminal.*`, `codex.local.*`,
/// `codex.gateway.control`, `codex.mcp.*`, `codex.cloudTask.*`) dispatched
/// through the shared scoped legacy machinery.
fn is_v2_native_command(command_type: &str) -> bool {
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
fn is_agent_desktop_frame(command_type: &str) -> bool {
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
const MAX_BROWSER_WATCHES: usize = 8;

fn is_v2_background_command(command_type: &str) -> bool {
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
fn is_v2_connection_command(command_type: &str) -> bool {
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
struct CommandLanes {
    lanes: HashMap<Option<String>, Lane>,
}

struct Lane {
    /// The most recently queued command; its sender drops when that command
    /// finishes, however it ends.
    tail: oneshot::Receiver<()>,
    /// Commands queued or running on this lane.
    depth: Arc<AtomicUsize>,
}

/// A command's place in its lane, held until the command is done.
struct LaneSlot {
    /// The previous command on the lane, which must finish first.
    predecessor: Option<oneshot::Receiver<()>>,
    depth: Arc<AtomicUsize>,
    _done: oneshot::Sender<()>,
}

impl Drop for LaneSlot {
    fn drop(&mut self) {
        // Before `_done` releases the successor, so a finished lane reads 0.
        self.depth.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl CommandLanes {
    /// Whether `lane` already holds [`MAX_WS_LANE_DEPTH`] commands.
    fn is_full(&self, lane: &Option<String>) -> bool {
        self.lanes.get(lane).is_some_and(|lane| {
            lane.depth.load(std::sync::atomic::Ordering::Acquire) >= MAX_WS_LANE_DEPTH
        })
    }

    /// Queues a command on `lane`. It must await the slot's predecessor, if
    /// any, before running and hold the slot until it is done.
    fn enqueue(&mut self, lane: Option<String>) -> LaneSlot {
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
fn is_v2_cancel_command(command_type: &str) -> bool {
    matches!(
        command_type,
        "conversation.cancel" | "conversation.interrupt" | "conversation.stop"
    )
}

/// What a command run off the read loop needs from its connection.
#[derive(Clone)]
struct LaneContext {
    state: AppState,
    owner_id: String,
    device_id: String,
    /// Weak, so a command still running after the client left does not
    /// hold the send task open during teardown.
    outgoing: mpsc::WeakSender<Outbound>,
    /// Set as soon as the connection starts tearing down: a queued command
    /// that has not started by then never does.
    closed: Arc<AtomicBool>,
    /// Wakes the read loop to tear the connection down when an answer could
    /// not be queued within `queue_timeout`.
    stalled: Arc<tokio::sync::Notify>,
    queue_timeout: Duration,
}

impl LaneContext {
    /// Runs `command` in its own task, after the slot's predecessor if it
    /// has a lane slot, and answers it unless `answer` is false. A panic is
    /// answered as `INTERNAL_ERROR` and still releases the lane.
    fn spawn(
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
fn command_lane(command: &V2Command) -> Option<String> {
    command
        .payload
        .get("conversationId")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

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
        .route("/v2/workspaces", get(workspaces).put(replace_workspaces))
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

async fn skills(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<crate::catalog::SkillCatalog>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(state.catalog.skills(query.provider, workspace).await?))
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
    let matched = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|raw| etag_matches(raw, &etag));
    let etag_value =
        axum::http::HeaderValue::from_str(&etag).map_err(|error| AppError::Anyhow(error.into()))?;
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
        .body(axum::body::Body::from(bytes))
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

pub(super) async fn workspaces(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<axum::response::Response, AppError> {
    let auth = require_auth(&state, &headers)?;
    let snapshot = state.workspaces.snapshot_owned(&auth.tenant_id).await;
    let (workspaces, rejected) =
        partition_available_workspaces(&state.config.workspace_roots, snapshot.workspaces).await?;
    json_with_etag(
        &headers,
        &WorkspacesResponse {
            workspaces,
            updated_at: snapshot.updated_at,
            rejected,
            deleted: deleted_workspaces(snapshot.deleted),
        },
    )
}

/// Revalidates stored workspace records against the filesystem so clients can
/// grey out directories that were removed after they were synced. The roots
/// are resolved once per call, and the whole batch runs on the blocking
/// pool: a slow mount must not stall the async workers.
async fn partition_available_workspaces(
    workspace_roots: &[PathBuf],
    records: Vec<WorkspaceRecord>,
) -> Result<(Vec<WorkspaceRecord>, Vec<RejectedWorkspace>), AppError> {
    let roots = workspace_roots.to_vec();
    tokio::task::spawn_blocking(move || partition_available_workspaces_blocking(&roots, records))
        .await
        .map_err(|error| AppError::Anyhow(error.into()))
}

fn partition_available_workspaces_blocking(
    workspace_roots: &[PathBuf],
    records: Vec<WorkspaceRecord>,
) -> (Vec<WorkspaceRecord>, Vec<RejectedWorkspace>) {
    let canonical_roots = crate::workspace_paths::canonical_workspace_roots(workspace_roots);
    let mut workspaces = Vec::with_capacity(records.len());
    let mut rejected = Vec::new();
    for record in records {
        match crate::workspace_paths::validate_workspace_directory_text_within(
            &canonical_roots,
            &record.path,
        ) {
            Ok(_) => workspaces.push(record),
            Err(error) => rejected.push(RejectedWorkspace {
                id: record.id,
                name: record.name,
                path: record.path,
                code: error.code().to_owned(),
                message: error.to_string(),
            }),
        }
    }
    (workspaces, rejected)
}

pub(super) async fn replace_workspaces(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ReplaceWorkspacesRequest>,
) -> Result<Json<WorkspacesResponse>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let merged = state
        .workspaces
        .merge_owned(&auth.tenant_id, request.workspaces)
        .await?;
    if !merged.rejected.is_empty() {
        warn!(
            rejected_paths = ?merged
                .rejected
                .iter()
                .map(|item| item.path.as_str())
                .collect::<Vec<_>>(),
            "workspace sync skipped invalid workspace records"
        );
    }
    let snapshot = merged.snapshot;
    let deleted = deleted_workspaces(snapshot.deleted);
    let (workspaces, mut rejected) =
        partition_available_workspaces(&state.config.workspace_roots, snapshot.workspaces).await?;
    let mut seen_rejected = rejected
        .iter()
        .map(|item| (item.id.clone(), item.path.clone()))
        .collect::<HashSet<_>>();
    rejected.extend(
        merged
            .rejected
            .into_iter()
            .filter(|item| seen_rejected.insert((item.id.clone(), item.path.clone()))),
    );
    Ok(Json(WorkspacesResponse {
        workspaces,
        updated_at: snapshot.updated_at,
        rejected,
        deleted,
    }))
}

pub(super) async fn delete_workspace(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<Value>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let workspace = state
        .workspaces
        .get_owned(&auth.tenant_id, &workspace_id)
        .await?;
    let workspace_path = PathBuf::from(&workspace.path);
    let cancelled = state
        .conversations
        .cancel_workspace_owned(&auth.tenant_id, &workspace_path)
        .await?;
    let deleted = state
        .workspaces
        .delete_owned(&auth.tenant_id, &workspace_id)
        .await?;
    Ok(Json(json!({
        "workspaceId": workspace_id,
        "deleted": deleted,
        "cancelledTurns": cancelled,
    })))
}

pub(super) async fn kanban_tasks(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<axum::response::Response, AppError> {
    let auth = require_auth(&state, &headers)?;
    let snapshot = state.kanban_tasks.snapshot_owned(&auth.tenant_id).await;
    json_with_etag(
        &headers,
        &KanbanTasksResponse {
            tasks: snapshot.tasks,
            updated_at: snapshot.updated_at,
            time_zone: crate::kanban_scheduler::backend_time_zone(),
        },
    )
}

pub(super) async fn replace_kanban_tasks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ReplaceKanbanTasksRequest>,
) -> Result<Json<KanbanTasksResponse>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let snapshot = state
        .kanban_tasks
        .merge_owned(&auth.tenant_id, request.tasks)
        .await?;
    Ok(Json(KanbanTasksResponse {
        tasks: snapshot.tasks,
        updated_at: snapshot.updated_at,
        time_zone: crate::kanban_scheduler::backend_time_zone(),
    }))
}

pub(super) async fn workspace_entries(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WorkspaceEntriesQuery>,
) -> Result<Json<WorkspaceEntriesResponse>, AppError> {
    require_auth(&state, &headers)?;

    let cwd =
        validate_workspace_directory_text(&state.config.workspace_access_roots(), &query.cwd)?;

    let raw_query = query.query.as_deref().unwrap_or("");
    let relative_query = normalize_relative_query(raw_query)?;
    let roots = canonical_workspace_roots(&state.config.workspace_access_roots());
    let entries = list_workspace_entries(
        &roots,
        &cwd,
        &relative_query,
        raw_query.trim().ends_with('/'),
        query.limit.unwrap_or(40).clamp(1, 100),
    )
    .await?;

    Ok(Json(WorkspaceEntriesResponse { entries }))
}

pub(super) async fn workspace_directories(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WorkspaceDirectoriesQuery>,
) -> Result<Json<WorkspaceDirectoriesResponse>, AppError> {
    require_auth(&state, &headers)?;

    let roots = canonical_workspace_roots(&state.config.workspace_roots);
    let current = match query
        .path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        Some(path) => validate_workspace_directory_text(&state.config.workspace_roots, path)?,
        None => roots
            .first()
            .cloned()
            .ok_or_else(|| AppError::InvalidRequest("workspace root is unavailable".to_owned()))?,
    };
    let limit = query.limit.unwrap_or(100).clamp(1, 300);
    workspace_directories_response(roots, current, limit)
        .await
        .map(Json)
}

/// Creates one directory under a browsable workspace directory and answers
/// with the directory listing of the new folder, like `GET` would.
pub(super) async fn create_workspace_directory(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(request): ApiJson<CreateWorkspaceDirectoryRequest>,
) -> Result<Json<WorkspaceDirectoriesResponse>, AppError> {
    require_auth(&state, &headers)?;

    let parent = validate_workspace_directory_text(&state.config.workspace_roots, &request.parent)?;
    let name = validate_new_directory_name(&request.name)?;
    let target = parent.join(name);
    // A prefix or root component would make `join` replace `parent`.
    if target.parent() != Some(parent.as_path()) {
        return Err(AppError::InvalidRequest(
            "folder name must be a single path component".to_owned(),
        ));
    }
    if let Err(error) = tokio::fs::create_dir(&target).await {
        return Err(create_directory_error(error, name, &target));
    }
    // `parent` is canonical and `name` is a single plain component, so the new
    // directory cannot leave the root; revalidate to return its canonical path,
    // and take the directory back if that still fails.
    let current = match validate_workspace_directory(&state.config.workspace_roots, &target) {
        Ok(current) => current,
        Err(error) => {
            let _ = tokio::fs::remove_dir(&target).await;
            return Err(error);
        }
    };
    let roots = canonical_workspace_roots(&state.config.workspace_roots);
    workspace_directories_response(roots, current, 100)
        .await
        .map(Json)
}

/// The API error for a failed `mkdir` of `target`.
fn create_directory_error(error: std::io::Error, name: &str, target: &Path) -> AppError {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::AlreadyExists => AppError::Conflict(format!("{name} already exists")),
        ErrorKind::PermissionDenied => {
            AppError::Unauthorized(format!("permission denied creating {}", target.display()))
        }
        // The parent went away after it was validated.
        ErrorKind::NotFound => AppError::WorkspacePathNotFound,
        // Too long for the file system, or a name it refuses.
        ErrorKind::InvalidFilename => {
            AppError::InvalidRequest(format!("cannot create a folder named {name}: {error}"))
        }
        ErrorKind::StorageFull => AppError::StorageLow(format!("no space left to create {name}")),
        _ => AppError::Io(error),
    }
}

/// `Json` whose rejections (malformed or mistyped body, missing or wrong
/// content type) answer with the API error envelope (400 INVALID_REQUEST)
/// instead of axum's plain-text 4xx.
pub(super) struct ApiJson<T>(pub(super) T);

impl<S, T> axum::extract::FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned,
{
    type Rejection = AppError;

    async fn from_request(
        request: axum::extract::Request,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        match <Json<T> as axum::extract::FromRequest<S>>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(AppError::InvalidRequest(format!(
                "invalid request body: {rejection}"
            ))),
        }
    }
}

async fn workspace_directories_response(
    roots: Vec<PathBuf>,
    current: PathBuf,
    limit: usize,
) -> Result<WorkspaceDirectoriesResponse, AppError> {
    let containing_root = containing_workspace_root(&roots, &current)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| current.clone());
    let entries = list_workspace_directories(&roots, &current, limit).await?;
    let parent = current
        .parent()
        .filter(|parent| current != containing_root && parent.starts_with(&containing_root))
        .map(|parent| parent.display().to_string());

    Ok(WorkspaceDirectoriesResponse {
        root: containing_root.display().to_string(),
        roots: roots
            .iter()
            .map(|root| root.display().to_string())
            .collect(),
        current: current.display().to_string(),
        parent,
        entries,
    })
}

const MAX_DIRECTORY_NAME_BYTES: usize = 255;

/// A new folder name must be one plain path component that every platform
/// accepts as is: no separators, drive prefixes, wildcards, control or
/// invisible formatting characters, and (on Windows) no device name.
fn validate_new_directory_name(name: &str) -> Result<&str, AppError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::InvalidRequest(
            "folder name is required".to_owned(),
        ));
    }
    if name.len() > MAX_DIRECTORY_NAME_BYTES {
        return Err(AppError::InvalidRequest(
            "folder name is too long".to_owned(),
        ));
    }
    if name.chars().any(|ch| {
        matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control()
    }) {
        return Err(AppError::InvalidRequest(
            r#"folder name cannot contain / \ : * ? " < > | or control characters"#.to_owned(),
        ));
    }
    if name.chars().any(is_format_char) {
        return Err(AppError::InvalidRequest(
            "folder name cannot contain invisible formatting characters".to_owned(),
        ));
    }
    #[cfg(windows)]
    if is_windows_reserved_name(name) {
        return Err(AppError::InvalidRequest(format!(
            "{name} is a reserved name on Windows"
        )));
    }
    // Windows drops a trailing dot, so `foo.` would create `foo`.
    #[cfg(windows)]
    if name.ends_with('.') {
        return Err(AppError::InvalidRequest(
            "folder name cannot end with a dot".to_owned(),
        ));
    }
    // Also rejects `.` and `..`.
    let mut components = Path::new(name).components();
    if !matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    ) {
        return Err(AppError::InvalidRequest(
            "folder name must be a single path component".to_owned(),
        ));
    }
    Ok(name)
}

/// Unicode general category Cf (format): bidi controls, zero-width
/// characters and the like, which render as nothing or reorder the name.
fn is_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// Windows device names (`CON`, `NUL`, `COM1`, ...), which name the device
/// instead of a folder, with or without an extension.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let numbered = |prefix: &str| {
        stem.get(..3)
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            && matches!(
                &stem[3..],
                "1" | "2"
                    | "3"
                    | "4"
                    | "5"
                    | "6"
                    | "7"
                    | "8"
                    | "9"
                    | "\u{B9}"
                    | "\u{B2}"
                    | "\u{B3}"
            )
    };
    ["CON", "PRN", "AUX", "NUL"]
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
        || numbered("COM")
        || numbered("LPT")
}

pub(super) async fn workspace_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WorkspaceFileQuery>,
) -> Result<Json<WorkspaceFileResponse>, AppError> {
    require_auth(&state, &headers)?;
    let path = validate_workspace_file_text(&state.config.workspace_access_roots(), &query.path)?;
    let metadata = tokio::fs::metadata(&path).await?;
    if !metadata.is_file() {
        return Err(AppError::InvalidRequest("path must be a file".to_owned()));
    }
    let name = path
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("file")
        .to_owned();
    let mime_type = mime_for_name(&name);
    let is_image = mime_type.starts_with("image/");
    let max_preview_bytes: u64 = if is_image {
        8 * 1024 * 1024
    } else {
        1024 * 1024
    };
    if metadata.len() > max_preview_bytes {
        return Err(AppError::InvalidRequest(
            "file is too large to preview".to_owned(),
        ));
    }
    // Bound the read as well: a file can grow between metadata and reading.
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    tokio::fs::File::open(&path)
        .await?
        .take(max_preview_bytes + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > max_preview_bytes {
        return Err(AppError::InvalidRequest(
            "file is too large to preview".to_owned(),
        ));
    }
    let data_url =
        is_image.then(|| format!("data:{mime_type};base64,{}", BASE64_STANDARD.encode(&bytes)));
    let size_bytes = bytes.len() as u64;
    // Preview any UTF-8 decodable file as text so source files outside the
    // MIME whitelist (Swift, Kotlin, extension-less scripts, ...) still render.
    let text = if is_image {
        None
    } else {
        String::from_utf8(bytes).ok()
    };
    Ok(Json(WorkspaceFileResponse {
        name,
        path: path.display().to_string(),
        mime_type,
        size_bytes,
        text,
        data_url,
    }))
}

pub(super) async fn save_workspace_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<SaveWorkspaceFileRequest>,
) -> Result<Json<Value>, AppError> {
    require_auth(&state, &headers)?;
    if request.text.len() > MAX_WORKSPACE_TEXT_BYTES
        || request.expected_text.len() > MAX_WORKSPACE_TEXT_BYTES
    {
        return Err(AppError::InvalidRequest(
            "file is too large to edit".to_owned(),
        ));
    }
    let roots = state.config.workspace_access_roots();
    tokio::task::spawn_blocking(move || save_workspace_text(&roots, request))
        .await
        .map_err(|error| AppError::Anyhow(error.into()))??;
    Ok(Json(json!({ "saved": true })))
}

fn save_workspace_text(
    roots: &[PathBuf],
    request: SaveWorkspaceFileRequest,
) -> Result<(), AppError> {
    use std::io::{Read, Write};

    let _guard = WORKSPACE_FILE_SAVE_LOCK
        .lock()
        .map_err(|_| AppError::Conflict("file save lock unavailable".to_owned()))?;
    let path = validate_workspace_file_text(roots, &request.path)?;
    let mime = mime_for_name(
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(""),
    );
    if !mime.starts_with("text/") && mime != "application/json" {
        return Err(AppError::InvalidRequest(
            "file is not editable text".to_owned(),
        ));
    }
    let file = std::fs::File::open(&path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_WORKSPACE_TEXT_BYTES as u64 {
        return Err(AppError::InvalidRequest(
            "file is not editable text or is too large".to_owned(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_WORKSPACE_TEXT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_WORKSPACE_TEXT_BYTES || std::str::from_utf8(&bytes).is_err() {
        return Err(AppError::InvalidRequest(
            "file is not UTF-8 text or is too large".to_owned(),
        ));
    }
    if bytes != request.expected_text.as_bytes() {
        return Err(AppError::Conflict(
            "file changed since it was opened; reload before saving".to_owned(),
        ));
    }
    // Write a sibling first so interrupted writes cannot leave a truncated file.
    let temporary = path.with_file_name(format!(".todex-save-{}", uuid::Uuid::new_v4()));
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = (|| -> Result<(), AppError> {
        output.set_permissions(metadata.permissions())?;
        output.write_all(request.text.as_bytes())?;
        output.sync_all()?;
        // Catch changes by other programs during preparation as well.
        let current_path = validate_workspace_file_text(roots, &request.path)?;
        if current_path != path || std::fs::read(&path)? != bytes {
            return Err(AppError::Conflict(
                "file changed since it was opened; reload before saving".to_owned(),
            ));
        }
        std::fs::rename(&temporary, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

pub(super) async fn git_scan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<super::protocol::GitScanQuery>,
) -> Result<Json<super::protocol::GitScanResponse>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_workspace_directory_text(
        &state.config.workspace_access_roots(),
        &query.workspace_path,
    )?;
    git::scan(&state.config.workspace_access_roots(), &workspace)
        .await
        .map(Json)
}

pub(super) async fn git_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Result<Json<super::protocol::GitRunResponse>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let request: super::protocol::GitRunRequest =
        serde_json::from_value(payload).map_err(|error| {
            AppError::InvalidRequest(format!(
                "invalid git request: {}",
                truncate_git_error(error.to_string(), 256)
            ))
        })?;
    let workspace = validate_workspace_directory_text(
        &state.config.workspace_access_roots(),
        &request.workspace_path,
    )?;
    let result = git::run(
        &state.config.workspace_access_roots(),
        &state.config.data_dir,
        &workspace,
        &request,
    )
    .await;
    let decision = if result.is_ok() {
        "allow"
    } else if matches!(&result, Err(AppError::GitPartialSuccess { .. })) {
        "partial"
    } else {
        "deny"
    };
    let repository = match &result {
        Ok(value) => Some(Path::new(value.repository_path.as_str())),
        Err(AppError::GitPartialSuccess {
            repository_path, ..
        }) => Some(Path::new(repository_path.as_str())),
        _ => None,
    };
    let audit = append_git_audit(
        &state,
        &auth,
        request.action.as_str(),
        &workspace,
        repository,
        decision,
        result.as_ref().err().map(AppError::code).unwrap_or("OK"),
        None,
        result.as_ref().ok().map(|value| value.output.len()),
    )
    .await;
    combine_git_result(result.map(Json), audit)
}

pub(super) async fn git_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<super::protocol::GitScanQuery>,
) -> Result<Json<super::protocol::GitStatusResponse>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_workspace_directory_text(
        &state.config.workspace_access_roots(),
        &query.workspace_path,
    )?;
    git::status::read(&state.config.workspace_access_roots(), &workspace)
        .await
        .map(Json)
}

pub(super) async fn git_log(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<super::protocol::GitLogQuery>,
) -> Result<Json<super::protocol::GitLogResponse>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_workspace_directory_text(
        &state.config.workspace_access_roots(),
        &query.workspace_path,
    )?;
    git::log::read(
        &state.config.workspace_access_roots(),
        &workspace,
        query.skip,
        query.limit,
    )
    .await
    .map(Json)
}

pub(super) async fn git_workspace(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<super::protocol::GitScanQuery>,
) -> Result<Json<super::protocol::GitWorkspaceResponse>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_workspace_directory_text(
        &state.config.workspace_access_roots(),
        &query.workspace_path,
    )?;
    git::workspace::snapshot(&state.config.workspace_access_roots(), &workspace)
        .await
        .map(Json)
}

pub(super) async fn git_diff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<super::protocol::GitDiffQuery>,
) -> Result<Json<super::protocol::GitDiffResponse>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_workspace_directory_text(
        &state.config.workspace_access_roots(),
        &query.workspace_path,
    )?;
    let roots = state.config.workspace_access_roots();
    match query.path.as_deref() {
        Some(path) => git::diff::file(&roots, &workspace, path).await,
        None => git::diff::repository(&roots, &workspace).await,
    }
    .map(Json)
}

pub(super) async fn git_pull_requests(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<super::protocol::GitHubListQuery>,
) -> Result<
    Json<super::protocol::GitHubListResponse<super::protocol::GitHubPullRequestItem>>,
    AppError,
> {
    require_auth(&state, &headers)?;
    let roots = state.config.workspace_access_roots();
    let workspace = validate_workspace_directory_text(&roots, &query.workspace_path)?;
    git::github::pull_requests(&roots, &workspace, &query)
        .await
        .map(Json)
}

pub(super) async fn git_issues(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<super::protocol::GitHubListQuery>,
) -> Result<Json<super::protocol::GitHubListResponse<super::protocol::GitHubIssueItem>>, AppError> {
    require_auth(&state, &headers)?;
    let roots = state.config.workspace_access_roots();
    let workspace = validate_workspace_directory_text(&roots, &query.workspace_path)?;
    git::github::issues(&roots, &workspace, &query)
        .await
        .map(Json)
}

pub(super) async fn git_runs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<super::protocol::GitHubListQuery>,
) -> Result<Json<super::protocol::GitHubListResponse<super::protocol::GitHubRunItem>>, AppError> {
    require_auth(&state, &headers)?;
    let roots = state.config.workspace_access_roots();
    let workspace = validate_workspace_directory_text(&roots, &query.workspace_path)?;
    git::github::runs(&roots, &workspace, &query)
        .await
        .map(Json)
}

pub(super) async fn git_pull_request(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<super::protocol::GitScanQuery>,
) -> Result<Json<super::protocol::GitPullRequestResponse>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_workspace_directory_text(
        &state.config.workspace_access_roots(),
        &query.workspace_path,
    )?;
    git::pull_request::summary(&state.config.workspace_access_roots(), &workspace)
        .await
        .map(Json)
}

pub(super) async fn git_operation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Result<Json<super::protocol::GitOperationResponse>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let request: super::protocol::GitOperationRequest =
        serde_json::from_value(payload).map_err(|error| {
            AppError::InvalidRequest(format!(
                "invalid Git operation: {}",
                truncate_git_error(error.to_string(), 256)
            ))
        })?;
    let workspace = validate_workspace_directory_text(
        &state.config.workspace_access_roots(),
        &request.workspace_path,
    )?;
    // An active Agent may be writing files. Reject instead of changing its checkout
    // beneath it. This is a preflight guard, not a lock against external Git tools.
    let target = match &request.operation {
        super::protocol::GitOperation::RemoveWorktree { path } => Some(
            validate_workspace_directory_text(&state.config.workspace_access_roots(), path)?,
        ),
        _ => None,
    };
    for manifest in state.conversations.list_owned(&auth.tenant_id).await? {
        if matches!(
            manifest.status,
            crate::conversation::ConversationStatus::Running
                | crate::conversation::ConversationStatus::WaitingPermission
        ) {
            let active_path =
                std::fs::canonicalize(&manifest.workspace).unwrap_or(manifest.workspace);
            if active_path.starts_with(&workspace)
                || target
                    .as_ref()
                    .is_some_and(|path| active_path.starts_with(path))
            {
                return Err(AppError::Conflict(
                    "Wait for the active Agent turn to finish before changing Git state".to_owned(),
                ));
            }
        }
    }
    let result = git::workspace::operate(
        &state.config.workspace_access_roots(),
        &state.config.data_dir,
        &workspace,
        &request.operation,
    )
    .await;
    let audit = append_git_audit(
        &state,
        &auth,
        request.operation.action(),
        &workspace,
        Some(&workspace),
        if result.is_ok() { "allow" } else { "deny" },
        result.as_ref().err().map(AppError::code).unwrap_or("OK"),
        None,
        result.as_ref().ok().map(|value| value.output.len()),
    )
    .await;
    combine_git_result(result.map(Json), audit)
}

fn validate_workspace_file_text(roots: &[PathBuf], raw: &str) -> Result<PathBuf, AppError> {
    let path = PathBuf::from(raw.trim());
    if !path.is_absolute() {
        return Err(AppError::InvalidRequest(
            "workspace file path must be absolute".to_owned(),
        ));
    }
    let roots = canonical_workspace_roots(roots);
    let canonical = std::fs::canonicalize(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            AppError::WorkspacePathNotFound
        } else {
            AppError::Io(error)
        }
    })?;
    if containing_workspace_root(&roots, &canonical).is_none() {
        return Err(AppError::WorkspacePathOutsideRoot);
    }
    Ok(canonical)
}

pub(super) async fn browser_fetch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<BrowserFetchRequest>,
) -> Result<Json<BrowserFetchResponse>, AppError> {
    require_auth(&state, &headers)?;
    let url = validate_browser_url(&request.url)?;
    let parsed = reqwest::Url::parse(&url)
        .map_err(|_| AppError::InvalidRequest("browser target is not allowed".to_owned()))?;
    if !is_allowed_browser_target(&parsed) {
        return Err(AppError::InvalidRequest(
            "browser target is not allowed".to_owned(),
        ));
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(BROWSER_FETCH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 3 || !is_allowed_browser_target(attempt.url()) {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|error| AppError::ProviderUnavailable(error.to_string()))?;
    let mut response = client
        .get(parsed)
        .send()
        .await
        .map_err(|error| AppError::ProviderUnavailable(error.to_string()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(AppError::ProviderUnavailable(format!(
            "browser target returned {status}"
        )));
    }
    let final_url = response.url().to_string();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| AppError::ProviderUnavailable(error.to_string()))?
    {
        if body.len().saturating_add(chunk.len()) > BROWSER_FETCH_BODY_LIMIT {
            return Err(AppError::InvalidRequest(format!(
                "browser response exceeds {BROWSER_FETCH_BODY_LIMIT} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Json(BrowserFetchResponse {
        url: final_url,
        status: status.as_u16(),
        content_type,
        body: String::from_utf8_lossy(&body).to_string(),
    }))
}

/// Loopback http(s) without credentials: the only pages the browser
/// preview and agent desktop browsers may load at the top level.
pub(crate) fn is_allowed_browser_target(url: &reqwest::Url) -> bool {
    crate::agent_browser::policy::is_allowed_target(url)
}

pub(crate) fn validate_browser_url(raw: &str) -> Result<String, AppError> {
    crate::agent_browser::policy::validate_url(raw).map_err(AppError::InvalidRequest)
}

pub(super) fn mime_for_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".avif") {
        "image/avif"
    } else if lower.ends_with(".bmp") {
        "image/bmp"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".md") {
        "text/markdown"
    } else if lower.ends_with(".json") {
        "application/json"
    } else if lower.ends_with(".html") {
        "text/html"
    } else if lower.ends_with(".css") {
        "text/css"
    } else if lower.ends_with(".js")
        || lower.ends_with(".ts")
        || lower.ends_with(".rs")
        || lower.ends_with(".go")
        || lower.ends_with(".c")
        || lower.ends_with(".cpp")
        || lower.ends_with(".py")
        || lower.ends_with(".toml")
        || lower.ends_with(".yaml")
        || lower.ends_with(".yml")
        || lower.ends_with(".sh")
        || lower.ends_with(".txt")
        || lower.ends_with(".swift")
        || lower.ends_with(".m")
        || lower.ends_with(".mm")
        || lower.ends_with(".h")
        || lower.ends_with(".hpp")
        || lower.ends_with(".java")
        || lower.ends_with(".kt")
        || lower.ends_with(".kts")
        || lower.ends_with(".rb")
        || lower.ends_with(".php")
        || lower.ends_with(".cs")
        || lower.ends_with(".lua")
        || lower.ends_with(".pl")
        || lower.ends_with(".pm")
        || lower.ends_with(".scala")
        || lower.ends_with(".hs")
        || lower.ends_with(".ml")
        || lower.ends_with(".mli")
        || lower.ends_with(".vim")
        || lower.ends_with(".sql")
        || lower.ends_with(".r")
        || lower.ends_with(".dart")
        || lower.ends_with(".xml")
        || lower.ends_with(".plist")
        || lower.ends_with(".diff")
        || lower.ends_with(".patch")
    {
        "text/plain"
    } else {
        "application/octet-stream"
    }
    .to_owned()
}

/// Lists entries under `cwd` matching the query. Directory entries are read
/// without following symlinks; a queried directory path may pass through a
/// symlink, so it is listed only when its canonical target stays inside one of
/// the canonical workspace `roots` (as `/v2/workspace/directories` requires).
async fn list_workspace_entries(
    roots: &[PathBuf],
    cwd: &Path,
    relative_query: &Path,
    trailing_slash_query: bool,
    limit: usize,
) -> Result<Vec<WorkspaceEntry>, AppError> {
    let query_text = slash_path(relative_query);
    if query_text.is_empty() {
        return list_direct_workspace_entries(roots, cwd, Path::new(""), "", limit).await;
    }

    let include_hidden = query_includes_hidden_path(&query_text);
    if trailing_slash_query {
        let directory = cwd.join(relative_query);
        if !directory.exists() || !directory.is_dir() {
            return Ok(vec![]);
        }
        return list_direct_workspace_entries(roots, cwd, relative_query, "", limit).await;
    }

    let mut entries = Vec::new();
    let mut queue = VecDeque::from([PathBuf::new()]);
    let query = query_text.to_ascii_lowercase();
    if canonical_listing_directory(roots, cwd).await?.is_none() {
        return Ok(vec![]);
    }
    // Only real directories (never symlinks) are queued below, so every
    // directory visited stays under the checked `cwd`.
    while let Some(directory_query) = queue.pop_front() {
        let directory = cwd.join(&directory_query);
        let mut read_dir = match tokio::fs::read_dir(&directory).await {
            Ok(read_dir) => read_dir,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(error) => return Err(error.into()),
        };

        while let Some(entry) = read_dir.next_entry().await? {
            let file_name = entry.file_name().to_string_lossy().to_string();
            if file_name.is_empty() || (!include_hidden && file_name.starts_with('.')) {
                continue;
            }

            let file_type = entry.file_type().await?;
            if !file_type.is_dir() && !file_type.is_file() {
                continue;
            }

            let relative_path = directory_query.join(&file_name);
            let relative_path_text = slash_path(&relative_path);
            if relative_path_text
                .to_ascii_lowercase()
                .contains(query.as_str())
            {
                entries.push(workspace_entry(
                    file_name.clone(),
                    &relative_path,
                    &file_type,
                ));
            }

            if file_type.is_dir()
                && should_descend_workspace_directory(&file_name, include_hidden, query.as_str())
            {
                queue.push_back(relative_path);
            }
        }
    }

    sort_workspace_entries(&mut entries);
    entries.truncate(limit);
    Ok(entries)
}

async fn list_direct_workspace_entries(
    roots: &[PathBuf],
    cwd: &Path,
    directory_query: &Path,
    filter: &str,
    limit: usize,
) -> Result<Vec<WorkspaceEntry>, AppError> {
    let Some(directory) = canonical_listing_directory(roots, &cwd.join(directory_query)).await?
    else {
        return Ok(vec![]);
    };

    let mut entries = Vec::new();
    let filter = filter.to_ascii_lowercase();
    let include_hidden = filter.starts_with('.');
    let mut read_dir = tokio::fs::read_dir(&directory).await?;
    while let Some(entry) = read_dir.next_entry().await? {
        let file_name = entry.file_name().to_string_lossy().to_string();
        if file_name.is_empty() || (!include_hidden && file_name.starts_with('.')) {
            continue;
        }
        if !filter.is_empty() && !file_name.to_ascii_lowercase().contains(&filter) {
            continue;
        }

        let file_type = entry.file_type().await?;
        if !file_type.is_dir() && !file_type.is_file() {
            continue;
        }

        let relative_path = directory_query.join(&file_name);
        entries.push(workspace_entry(file_name, &relative_path, &file_type));
    }

    sort_workspace_entries(&mut entries);
    entries.truncate(limit);
    Ok(entries)
}

/// The canonical form of `directory` when it is an existing directory inside
/// one of the canonical workspace `roots`; `None` when it is missing, not a
/// directory, or resolves (through a symlink) outside every root.
async fn canonical_listing_directory(
    roots: &[PathBuf],
    directory: &Path,
) -> Result<Option<PathBuf>, AppError> {
    let canonical = match tokio::fs::canonicalize(directory).await {
        Ok(canonical) => canonical,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::NotADirectory
                    | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error.into()),
    };
    if containing_workspace_root(roots, &canonical).is_none() || !canonical.is_dir() {
        return Ok(None);
    }
    Ok(Some(canonical))
}

async fn list_workspace_directories(
    roots: &[PathBuf],
    current: &Path,
    limit: usize,
) -> Result<Vec<WorkspaceDirectory>, AppError> {
    let current = tokio::fs::canonicalize(current).await?;
    let mut entries = Vec::new();
    let mut read_dir = tokio::fs::read_dir(&current).await?;
    while let Some(entry) = read_dir.next_entry().await? {
        let file_name = entry.file_name().to_string_lossy().to_string();
        if file_name.is_empty() || file_name.starts_with('.') {
            continue;
        }

        let path = entry.path();
        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_dir() {
            continue;
        }

        let canonical = match tokio::fs::canonicalize(&path).await {
            Ok(canonical) if containing_workspace_root(roots, &canonical).is_some() => canonical,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        entries.push(WorkspaceDirectory {
            name: file_name,
            path: canonical.display().to_string(),
            kind: WorkspaceEntryKind::Directory,
        });
    }

    entries.sort_by(|left, right| {
        left.name
            .to_ascii_lowercase()
            .cmp(&right.name.to_ascii_lowercase())
    });
    entries.truncate(limit);
    Ok(entries)
}

fn workspace_entry(name: String, relative_path: &Path, file_type: &FileType) -> WorkspaceEntry {
    let mut path = slash_path(relative_path);
    let kind = if file_type.is_dir() {
        path.push('/');
        WorkspaceEntryKind::Directory
    } else {
        WorkspaceEntryKind::File
    };
    WorkspaceEntry { name, path, kind }
}

fn sort_workspace_entries(entries: &mut [WorkspaceEntry]) {
    entries.sort_by(|left, right| match (&left.kind, &right.kind) {
        (WorkspaceEntryKind::Directory, WorkspaceEntryKind::File) => Ordering::Less,
        (WorkspaceEntryKind::File, WorkspaceEntryKind::Directory) => Ordering::Greater,
        _ => left
            .path
            .to_ascii_lowercase()
            .cmp(&right.path.to_ascii_lowercase()),
    });
}

fn query_includes_hidden_path(query: &str) -> bool {
    query
        .split('/')
        .any(|part| part.starts_with('.') && part.len() > 1)
}

fn should_descend_workspace_directory(name: &str, include_hidden: bool, query: &str) -> bool {
    if name.starts_with('.') && !include_hidden {
        return false;
    }

    const LARGE_DIRECTORY_NAMES: &[&str] = &[
        "node_modules",
        "target",
        "dist",
        "build",
        ".git",
        ".expo",
        ".next",
    ];
    !LARGE_DIRECTORY_NAMES
        .iter()
        .any(|large_name| name == *large_name && !query.contains(large_name))
}

fn normalize_relative_query(raw: &str) -> Result<PathBuf, AppError> {
    let trimmed = raw.trim().trim_start_matches("./");
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(AppError::InvalidRequest(
            "absolute mention paths are not allowed".to_string(),
        ));
    }

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AppError::InvalidRequest(
                    "mention path cannot escape the workspace".to_string(),
                ));
            }
        }
    }
    Ok(normalized)
}

fn slash_path(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn skill_resource(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(resource_id): AxumPath<String>,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<crate::catalog::SkillResource>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(
        state
            .catalog
            .skill_resource(query.provider, workspace, &resource_id)
            .await?,
    ))
}

async fn mcp(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<crate::catalog::McpCatalog>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(state.catalog.mcp(query.provider, workspace).await?))
}

async fn mcp_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(resource_id): AxumPath<String>,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<crate::catalog::McpServerConfig>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(
        state
            .catalog
            .mcp_config(query.provider, workspace, &resource_id)
            .await?,
    ))
}

async fn delete_mcp(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(resource_id): AxumPath<String>,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<crate::catalog::McpServerDeletion>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(
        state
            .catalog
            .delete_mcp(query.provider, workspace, &resource_id)
            .await?,
    ))
}

async fn create_mcp(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CatalogQuery>,
    Json(request): Json<CreateMcpRequest>,
) -> Result<Json<crate::catalog::McpServerConfig>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(
        state
            .catalog
            .create_mcp(
                query.provider,
                workspace,
                request.scope,
                request.name,
                request.config,
            )
            .await?,
    ))
}

async fn update_mcp(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(resource_id): AxumPath<String>,
    Query(query): Query<CatalogQuery>,
    Json(request): Json<UpdateMcpRequest>,
) -> Result<Json<crate::catalog::McpServerConfig>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(
        state
            .catalog
            .update_mcp(
                query.provider,
                workspace,
                &resource_id,
                request.name,
                request.config,
            )
            .await?,
    ))
}

async fn create_skill(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CatalogQuery>,
    Json(request): Json<CreateSkillRequest>,
) -> Result<Json<crate::catalog::SkillDescriptor>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(
        state
            .catalog
            .create_skill(
                query.provider,
                workspace,
                &request.source,
                &request.name,
                request.content,
            )
            .await?,
    ))
}

async fn update_skill(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(resource_id): AxumPath<String>,
    Query(query): Query<CatalogQuery>,
    Json(request): Json<UpdateSkillRequest>,
) -> Result<Json<crate::catalog::SkillDescriptor>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(
        state
            .catalog
            .update_skill(query.provider, workspace, &resource_id, request.content)
            .await?,
    ))
}

async fn delete_skill(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(resource_id): AxumPath<String>,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<crate::catalog::SkillDeletion>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(
        state
            .catalog
            .delete_skill(query.provider, workspace, &resource_id)
            .await?,
    ))
}

async fn skill_bundle(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(resource_id): AxumPath<String>,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<crate::catalog::SkillBundle>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(
        state
            .catalog
            .skill_bundle(query.provider, workspace, &resource_id)
            .await?,
    ))
}

async fn replace_skill_bundle(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(resource_id): AxumPath<String>,
    Query(query): Query<CatalogQuery>,
    Json(request): Json<ReplaceSkillBundleRequest>,
) -> Result<Json<crate::catalog::SkillDescriptor>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(
        state
            .catalog
            .replace_skill_bundle(query.provider, workspace, &resource_id, request.files)
            .await?,
    ))
}

async fn create_skill_bundle(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CatalogQuery>,
    Json(request): Json<CreateSkillBundleRequest>,
) -> Result<Json<crate::catalog::SkillDescriptor>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(
        state
            .catalog
            .create_skill_bundle(
                query.provider,
                workspace,
                &request.source,
                &request.name,
                request.files,
            )
            .await?,
    ))
}

fn validate_catalog_workspace(state: &AppState, workspace: &str) -> Result<PathBuf, AppError> {
    validate_workspace_directory_text(&state.catalog.config().workspace_access_roots(), workspace)
}

async fn providers(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    require_auth(&state, &headers)?;
    let providers = state.conversations.providers_snapshot().await;
    Ok(Json(json!({ "providers": providers })))
}

#[derive(Deserialize)]
struct ProviderVersionsQuery {
    /// Re-read each CLI's latest release instead of the cached one.
    #[serde(default)]
    refresh: bool,
}

/// A CLI being installed or upgraded keeps its last row; the others are
/// probed as usual.
/// How long an install or upgrade waits for starts and probes of its CLI
/// (bounded by the 12 s version probe) before reporting it busy.
const CLI_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

async fn provider_versions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ProviderVersionsQuery>,
) -> Result<Json<CliVersionsResponse>, AppError> {
    require_auth(&state, &headers)?;
    Ok(Json(
        state
            .cli_manager
            .versions(&state.config, query.refresh)
            .await,
    ))
}

async fn upgrade_provider_cli(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(provider): AxumPath<ManagedCli>,
) -> Result<Json<CliUpgradeOperation>, AppError> {
    start_cli_operation(state, headers, provider, CliOperationAction::Upgrade).await
}

async fn install_provider_cli(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(provider): AxumPath<ManagedCli>,
) -> Result<Json<CliUpgradeOperation>, AppError> {
    start_cli_operation(state, headers, provider, CliOperationAction::Install).await
}

/// Removes TodeX's approval hook and MCP entries from the Antigravity global
/// config. The next Antigravity turn TodeX runs installs them again.
async fn remove_antigravity_integration(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    require_auth(&state, &headers)?;
    if state
        .conversations
        .has_active_turns_for_cli(ManagedCli::Antigravity)
    {
        return Err(AppError::Conflict(
            "finish active Antigravity turns before removing TodeX's hook".to_owned(),
        ));
    }
    let removed = tokio::task::spawn_blocking(|| {
        crate::provider::antigravity::remove_integration(
            &crate::provider::antigravity::integration_dir(),
        )
    })
    .await
    .map_err(|error| AppError::Anyhow(error.into()))??;
    Ok(Json(json!({ "removed": removed })))
}

/// Install and upgrade share the per-CLI operation, the CLI's lock and the
/// audit trail; they differ in the precondition and the command. Different
/// CLIs install and upgrade concurrently.
async fn start_cli_operation(
    state: AppState,
    headers: HeaderMap,
    provider: ManagedCli,
    action: CliOperationAction,
) -> Result<Json<CliUpgradeOperation>, AppError> {
    let auth = require_auth(&state, &headers)?;
    if !state.config.security.enable_auth {
        return Err(AppError::Unauthorized(
            "CLI installs and upgrades require device authentication".to_owned(),
        ));
    }
    if provider.managed_by_image(&state.config) {
        append_cli_audit(
            &state,
            &auth,
            provider,
            action,
            None,
            "deny",
            Some("CLI_MANAGED_BY_IMAGE"),
        )
        .await?;
        return Err(AppError::CliManagedByImage(format!(
            "{} ships with the container image; update the image instead",
            provider.name()
        )));
    }
    // Held for the whole run: starts of this CLI wait, other Agents do not.
    let execution_guard = match state
        .cli_manager
        .locks()
        .write_within(provider, CLI_LOCK_WAIT)
        .await
    {
        Some(guard) => guard,
        None => {
            append_cli_audit(
                &state,
                &auth,
                provider,
                action,
                None,
                "deny",
                Some("CLI_EXECUTION_BUSY"),
            )
            .await?;
            return Err(AppError::Conflict(format!(
                "{} is busy starting; try again",
                provider.name()
            )));
        }
    };
    if state.conversations.has_active_turns_for_cli(provider)
        || (provider == ManagedCli::Codex && state.codex_local_adapters.has_active_adapters())
    {
        append_cli_audit(
            &state,
            &auth,
            provider,
            action,
            None,
            "deny",
            Some("AGENT_ACTIVE"),
        )
        .await?;
        return Err(AppError::Conflict(format!(
            "finish active {} tasks before upgrading it",
            provider.name()
        )));
    }
    let current = read_current_version(&state.config, provider).await;
    let previous_version = match (action, current) {
        (CliOperationAction::Upgrade, Ok(version)) => version,
        (CliOperationAction::Install, Err(_)) => None,
        (CliOperationAction::Install, Ok(_)) => {
            append_cli_audit(
                &state,
                &auth,
                provider,
                action,
                None,
                "deny",
                Some("CLI_ALREADY_INSTALLED"),
            )
            .await?;
            return Err(AppError::Conflict(format!(
                "{} is already installed",
                provider.name()
            )));
        }
        (CliOperationAction::Upgrade, Err(error)) => {
            append_cli_audit(
                &state,
                &auth,
                provider,
                action,
                None,
                "deny",
                Some("CLI_UNAVAILABLE"),
            )
            .await?;
            return Err(error);
        }
    };
    let operation = match state
        .cli_manager
        .begin_operation(provider, action, previous_version)
        .await
    {
        Ok(operation) => operation,
        Err(error) => {
            append_cli_audit(
                &state,
                &auth,
                provider,
                action,
                None,
                "deny",
                Some("UPGRADE_IN_PROGRESS"),
            )
            .await?;
            return Err(error);
        }
    };
    if let Err(error) = append_cli_audit(
        &state,
        &auth,
        provider,
        action,
        Some(&operation.id),
        "attempt",
        None,
    )
    .await
    {
        state
            .cli_manager
            .complete_operation(
                &operation.id,
                Err(AppError::ProviderUnavailable(
                    "CLI operation cancelled because the audit record could not be persisted"
                        .to_owned(),
                )),
            )
            .await;
        return Err(error);
    }

    let background_state = state.clone();
    let background_auth = auth.clone();
    let operation_id = operation.id.clone();
    tokio::spawn(async move {
        let _execution_guard = execution_guard;
        let result = match action {
            CliOperationAction::Install => run_install(&background_state.config, provider).await,
            CliOperationAction::Upgrade => run_upgrade(&background_state.config, provider).await,
        };
        let decision = if result.is_ok() { "success" } else { "failure" };
        let reason = result.as_ref().err().map(ToString::to_string);
        if let Some(completed) = background_state
            .cli_manager
            .complete_operation(&operation_id, result)
            .await
        {
            append_cli_audit(
                &background_state,
                &background_auth,
                completed.provider,
                completed.action,
                Some(&completed.id),
                decision,
                reason.as_ref().map(|_| match completed.action {
                    CliOperationAction::Install => "CLI_INSTALL_FAILED",
                    CliOperationAction::Upgrade => "CLI_UPGRADE_FAILED",
                }),
            )
            .await
            .unwrap_or_else(|error| {
                warn!(error = %error, "failed to persist final CLI upgrade audit event");
            });
        }
    });
    Ok(Json(operation))
}

async fn provider_upgrade_operation(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(operation_id): AxumPath<String>,
) -> Result<Json<CliUpgradeOperation>, AppError> {
    require_auth(&state, &headers)?;
    state
        .cli_manager
        .operation(&operation_id)
        .await
        .map(Json)
        .ok_or_else(|| AppError::NotFound("CLI upgrade operation not found".to_owned()))
}

async fn append_cli_audit(
    state: &AppState,
    auth: &AuthContext,
    provider: ManagedCli,
    action: CliOperationAction,
    operation_id: Option<&str>,
    decision: &str,
    reason: Option<&str>,
) -> Result<(), AppError> {
    let event = crate::event::EventRecord::new(
        "cli.upgrade.audit",
        None,
        None,
        None,
        json!({
            "principal_id": auth.principal_id,
            "tenant_id": auth.tenant_id,
            "token_id": auth.token_id,
            "operation_id": operation_id,
            "provider": provider,
            "action": action,
            "decision": decision,
            "reason": reason,
        }),
    );
    websocket::append_audit_event(state, &event).await?;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderModelsQuery {
    provider: ProviderKind,
    workspace: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderCommandsQuery {
    provider: Option<ProviderKind>,
    workspace: Option<String>,
    conversation_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderImageInputQuery {
    provider: ProviderKind,
    workspace: String,
    profile: Option<String>,
    model: Option<String>,
}

async fn provider_image_input(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ProviderImageInputQuery>,
) -> Result<Json<crate::provider::types::ProviderImageInputCapability>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_workspace_directory_text(
        &state.config.workspace_access_roots(),
        &query.workspace,
    )?;
    Ok(Json(
        state
            .conversations
            .image_input_live(
                query.provider,
                &workspace,
                query.profile.as_deref(),
                query.model.as_deref(),
            )
            .await?,
    ))
}

async fn provider_models(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ProviderModelsQuery>,
) -> Result<Json<Value>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_workspace_directory_text(
        &state.config.workspace_access_roots(),
        &query.workspace,
    )?;
    let models = state
        .conversations
        .models_live(query.provider, &workspace)
        .await?;
    Ok(Json(
        json!({ "provider": query.provider, "models": models, "source": "provider-discovery", "fetchedAt": jiff::Timestamp::now().to_rfc3339() }),
    ))
}

async fn provider_commands(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ProviderCommandsQuery>,
) -> Result<Json<Value>, AppError> {
    let auth = require_auth(&state, &headers)?;
    if let Some(conversation_id) = query.conversation_id {
        // The authorized manifest is the sole authority for provider/workspace.
        let catalog = state
            .conversations
            .conversation_commands_owned(&auth.tenant_id, &conversation_id)
            .await?;
        return Ok(Json(catalog));
    }
    let provider = query.provider.ok_or_else(|| {
        AppError::InvalidRequest("provider is required without conversationId".to_owned())
    })?;
    let workspace_text = query.workspace.ok_or_else(|| {
        AppError::InvalidRequest("workspace is required without conversationId".to_owned())
    })?;
    let workspace =
        validate_workspace_directory_text(&state.config.workspace_access_roots(), &workspace_text)?;
    let commands = state
        .conversations
        .commands_live(provider, &workspace)
        .await?;
    Ok(Json(json!({
        "provider": provider,
        "commands": commands,
        "source": "provider-discovery",
        "catalogSource": "discovery",
        "fetchedAt": jiff::Timestamp::now().to_rfc3339(),
    })))
}

async fn stop_provider_runtime(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
) -> Result<Json<Value>, AppError> {
    let auth = require_auth(&state, &headers)?;
    Ok(Json(
        state
            .conversations
            .stop_runtime_owned(&auth.tenant_id, &conversation_id)
            .await?,
    ))
}

async fn stop_background_tasks(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
) -> Result<Json<Value>, AppError> {
    let auth = require_auth(&state, &headers)?;
    Ok(Json(
        state
            .conversations
            .stop_background_tasks_owned(&auth.tenant_id, &conversation_id)
            .await?,
    ))
}

async fn warm_conversation(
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
fn warm_result(conversation_id: &str, skipped: Option<&str>) -> Value {
    let mut result = json!({ "conversationId": conversation_id, "warmed": skipped.is_none() });
    if let Some(reason) = skipped {
        result["reason"] = json!(reason);
    }
    result
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListConversationsQuery {
    /// Also list agent-call children (`parentConversationId` set).
    #[serde(default)]
    include_children: bool,
}

async fn list_conversations(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListConversationsQuery>,
) -> Result<axum::response::Response, AppError> {
    let auth = require_auth(&state, &headers)?;
    let mut conversations = state.conversations.list_owned(&auth.tenant_id).await?;
    if !query.include_children {
        conversations.retain(|manifest| manifest.parent_conversation_id.is_none());
    }
    json_with_etag(&headers, &json!({ "conversations": conversations }))
}

async fn create_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateConversationRequest>,
) -> Result<Json<ConversationManifest>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let manifest = create_requested_conversation(&state, &auth.tenant_id, request).await?;
    Ok(Json(manifest))
}

async fn get_conversation(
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

async fn update_conversation(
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

async fn delete_conversation(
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

async fn replay_conversation(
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
async fn conversation_checkpoints(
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

async fn conversation_checkpoint_preview(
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

async fn conversation_turns(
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
struct TurnsQuery {
    /// Exclusive lower bound of the page's user messages.
    #[serde(default)]
    after_sequence: Option<u64>,
    /// Newest user message of the page: `sequence <= beforeSequence`.
    #[serde(default)]
    before_sequence: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
    /// `summary` (default) or `full`.
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    history_encryption: Option<u8>,
}

fn replay_detail(summary: bool) -> ReplayDetail {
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
struct ConversationEventMessage<'a> {
    #[serde(rename = "type")]
    message_type: &'static str,
    delivery: &'a str,
    payload: &'a ConversationEvent,
    #[serde(skip_serializing_if = "Option::is_none")]
    frames: Option<&'a serde_json::value::RawValue>,
}

/// A `conversation.event` message ready to queue, plus the bytes of the
/// sealed frames it repeats (the backfill budget counts these).
struct EncodedEventMessage {
    text: Arc<str>,
    frame_bytes: usize,
}

fn conversation_event_message(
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
fn live_event_text(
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
fn summary_detail(detail: Option<&str>) -> Result<bool, AppError> {
    match detail.unwrap_or("full") {
        "full" => Ok(false),
        "summary" => Ok(true),
        _ => Err(AppError::InvalidRequest(
            "events detail must be \"full\" or \"summary\"".to_owned(),
        )),
    }
}

async fn prompt_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(conversation_id): AxumPath<String>,
    Json(request): Json<PromptRequest>,
) -> Result<Json<Value>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let seen =
        super::read_positions::sequence_before_send(&state, &auth.tenant_id, &conversation_id)
            .await;
    let turn_id = state
        .conversations
        .prompt_owned(
            &auth.tenant_id,
            &conversation_id,
            ConversationPrompt {
                client_request_id: request.client_request_id,
                text: request.text,
                model: request.model,
                reasoning_effort: request.reasoning_effort,
                permission_mode: request.permission_mode,
                work_mode: request.work_mode,
                permission_profile: request.permission_profile,
                sandbox_mode: request.sandbox_mode,
                approval_policy: request.approval_policy,
                skills: prompt_skills(request.skills),
                content: request.content,
                after_plan: request.after_plan,
                replan: request.replan,
            },
        )
        .await?;
    super::read_positions::mark_sent(&state, &auth.tenant_id, &conversation_id, seen).await;
    Ok(Json(
        json!({ "conversationId": conversation_id, "turnId": turn_id }),
    ))
}

/// `POST /v2/conversations/{id}/cancel` (and `/interrupt`). The body is
/// optional: empty, or `{"turnId": "..."}` to stop only that turn.
async fn cancel_conversation(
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
struct CancelConversationRequest {
    #[serde(default)]
    turn_id: Option<String>,
}

/// Cancel result shared by REST and WebSocket. Without a turn id the reply is
/// unchanged from before turn ids existed; with one it says whether that turn
/// was stopped, and otherwise which turn is active (a no-op, not an error).
fn cancel_result(conversation_id: &str, turn_id: Option<&str>, outcome: CancelOutcome) -> Value {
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

async fn resolve_permission(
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

async fn ws(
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
const HISTORY_ENCRYPTION_VERSION: u8 = 1;

/// Whether the client declared `historyEncryption=1` (or later) in the query
/// of the `/v2/ws` handshake (covered by the device signature) or of an HTTP
/// history request.
fn declares_history_encryption(query: Option<&str>) -> bool {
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
fn ensure_history_client(declared: bool) -> Result<(), AppError> {
    if declared {
        return Ok(());
    }
    Err(AppError::ClientUpgradeRequired(
        "conversation history is end-to-end encrypted; update this client".to_owned(),
    ))
}

/// Queues a frame for the send task. The read loop tears the connection down
/// on failure instead of blocking behind a peer that stopped reading.
async fn queue_frame(
    outgoing: &mpsc::Sender<Outbound>,
    message: impl Into<Outbound>,
) -> Result<(), SendFailure> {
    queue_frame_within(WS_QUEUE_SEND_TIMEOUT, outgoing, message).await
}

async fn queue_frame_within(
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

async fn handle_socket(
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
        super::mesh::PresenceGuard::open(&state, &auth.principal_id).await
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
async fn handle_agent_desktop_frame(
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
struct WsSubscriptions {
    /// Conversation ids with a live or still-backfilling subscription. An id is
    /// reserved before its backfill starts, so a duplicate subscribe arriving
    /// during the backfill is deduplicated.
    active: Arc<Mutex<HashSet<String>>>,
    tasks: HashMap<String, SubscriptionTask>,
    /// Bounds concurrent backfills so a reconnect burst does not page every
    /// journal into memory at once.
    backfill_permits: Arc<Semaphore>,
    /// The client declared `historyEncryption` in the handshake.
    history_encryption: bool,
}

impl WsSubscriptions {
    fn new() -> Self {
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
    fn declared() -> Self {
        let mut subscriptions = Self::new();
        subscriptions.history_encryption = true;
        subscriptions
    }

    fn abort_all(self) {
        for task in self.tasks.into_values() {
            task.handle.abort();
        }
    }
}

struct SubscriptionTask {
    handle: tokio::task::JoinHandle<()>,
    /// Id of the `conversation.subscribe` request the task answers.
    request_id: String,
    /// Set once the task queued that request's ack or error response.
    answered: Arc<AtomicBool>,
}

/// Where a finished backfill left the subscription.
struct BackfillProgress {
    /// Last replayed sequence (the high-water mark unless capped).
    next_sequence: u64,
    /// Live delivery continues after this sequence.
    high_water: u64,
}

/// Adds `pendingPermissions` (always, on a daemon that keeps them) and
/// `goalSequence` (when the journal holds a goal) to a subscribe result. A
/// failed read leaves them out, as an older daemon would: the client then
/// shows only what its window holds.
async fn add_control_state(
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
struct SubscriptionWorker {
    conversations: ConversationSupervisor,
    outgoing: mpsc::Sender<Outbound>,
    active: Arc<Mutex<HashSet<String>>>,
    answered: Arc<AtomicBool>,
    owner_id: String,
    request_id: String,
    conversation_id: String,
    after_sequence: Option<u64>,
    page_size: usize,
    backfill_limit: Option<usize>,
    summary: bool,
    /// The conversation is legacy plaintext history (read-only); echoed in
    /// the ack so a client can disable its composer right away.
    legacy_plaintext: bool,
}

impl SubscriptionWorker {
    async fn run(self, subscription: ConversationSubscription, backfill_permits: Arc<Semaphore>) {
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
        // Every socket message carries the sealed frames it refers to, so
        // encrypted sealed history repeats them; past this budget the rest
        // is left to HTTP pages (`hasMore`), which send each frame once.
        let mut frame_bytes = 0usize;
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
            let mut advanced = false;
            for mut event in replay
                .events
                .into_iter()
                .take_while(|event| event.sequence <= backfill_end)
            {
                crate::conversation::present_event(&mut event, self.summary);
                let message = conversation_event_message("replay", &event, &replay.frames)?;
                let carried = message.frame_bytes;
                if carried > 0
                    && frame_bytes > 0
                    && frame_bytes + carried > MAX_WS_BACKFILL_FRAME_BYTES
                {
                    break 'pages;
                }
                frame_bytes += carried;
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
                                    let message = conversation_event_message(
                                        "replay",
                                        &missing,
                                        &replay.frames,
                                    )?;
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
                let mut advanced = false;
                for mut event in replay.events.into_iter().take_while(|event| {
                    event.sequence <= recovery_high_water
                }) {
                    through = event.sequence;
                    advanced = true;
                    crate::conversation::present_event(&mut event, false);
                    let message =
                        conversation_event_message("replay", &event, &replay.frames)?;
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
enum LiveExit {
    /// The connection's outgoing queue is gone.
    Closed,
    /// Recovery failed; the conversation-scoped error frame to report.
    Failed(Value),
}

/// Tells the client a subscription's live stream skipped events that are
/// being replayed from the journal. It has no request id; `conversationId`
/// scopes it so clients do not treat it as a connection-level error.
fn stream_lagged_frame(conversation_id: &str, skipped: u64) -> Value {
    json!({
        "type": "server.error",
        "payload": {
            "code": "EVENT_STREAM_LAGGED",
            "message": format!("conversation {conversation_id} stream lagged by {skipped} events; replaying persisted events"),
            "conversationId": conversation_id,
        }
    })
}

async fn dispatch_command(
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
fn command_result(id: String, result: Result<Value, AppError>) -> Value {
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
async fn start_subscription(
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

async fn dispatch_command_inner(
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
async fn dispatch_lane_command(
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
            if text.trim().is_empty() && request.skills.is_empty() && request.content.is_empty() {
                return Err(AppError::InvalidRequest(
                    "conversation.prompt requires text, content, or skills".to_owned(),
                ));
            }
            let seen = super::read_positions::sequence_before_send(
                state,
                owner_id,
                &request.conversation_id,
            )
            .await;
            let turn_id = state
                .conversations
                .prompt_owned(
                    owner_id,
                    &request.conversation_id,
                    ConversationPrompt {
                        client_request_id: Some(command.id.clone()),
                        text,
                        model: request.model,
                        reasoning_effort: request.reasoning_effort,
                        permission_mode: request.permission_mode,
                        work_mode: request.work_mode,
                        permission_profile: request.permission_profile,
                        sandbox_mode: request.sandbox_mode,
                        approval_policy: request.approval_policy,
                        skills: prompt_skills(request.skills),
                        content: request.content,
                        after_plan: request.after_plan,
                        replan: request.replan,
                    },
                )
                .await?;
            super::read_positions::mark_sent(state, owner_id, &request.conversation_id, seen).await;
            Ok(json!({ "conversationId": request.conversation_id, "turnId": turn_id }))
        }
        "conversation.queue.add" => {
            let request: WsConversationRequest = Deserialize::deserialize(&command.payload)?;
            let item_id = request
                .item_id
                .clone()
                .unwrap_or_else(|| command.id.clone());
            let seen = super::read_positions::sequence_before_send(
                state,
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
                    ConversationPrompt {
                        client_request_id: Some(item_id.clone()),
                        text: request.text.unwrap_or_default(),
                        model: request.model,
                        reasoning_effort: request.reasoning_effort,
                        permission_mode: request.permission_mode,
                        work_mode: request.work_mode,
                        permission_profile: request.permission_profile,
                        sandbox_mode: request.sandbox_mode,
                        approval_policy: request.approval_policy,
                        skills: prompt_skills(request.skills),
                        content: request.content,
                        after_plan: request.after_plan,
                        replan: request.replan,
                    },
                    request.front,
                    request.paused,
                )
                .await?;
            super::read_positions::mark_sent(state, owner_id, &request.conversation_id, seen).await;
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
            super::read_positions::command(state, owner_id, &command.payload).await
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
            let turn_id = state
                .conversations
                .retry_owned(
                    owner_id,
                    &request.conversation_id,
                    Some(command.id.clone()),
                    // An e2e client returns the decrypted `retryRequest` as
                    // `text` + `content`; `prompt` is the older text-only form.
                    request.prompt.or_else(|| request.text.clone()),
                    request.text.is_some().then_some(request.content),
                )
                .await?;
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
        command_type if super::mesh::is_mesh_command(command_type) => {
            super::mesh::dispatch(state, command_type, &command.payload).await
        }
        other => Err(AppError::Unsupported(format!(
            "v2 websocket command {other}"
        ))),
    }
}

async fn dispatch_mcp_command_response(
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
async fn dispatch_warm(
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

async fn dispatch_provider_control(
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
    state
        .conversations
        .control_owned(
            owner_id,
            &request.conversation_id,
            &request.expected_turn_id,
            &command.id,
            request.control,
        )
        .await
}

async fn dispatch_mcp_command(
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

fn prompt_skills(skills: Vec<PromptSkillRequest>) -> Vec<PromptSkillRef> {
    skills
        .into_iter()
        .map(|skill| PromptSkillRef {
            resource_id: skill.resource_id,
            name: skill.name,
        })
        .collect()
}

pub(super) fn require_auth(state: &AppState, headers: &HeaderMap) -> Result<AuthContext, AppError> {
    device_auth::verified_context(state, headers)
}

#[expect(
    clippy::too_many_arguments,
    reason = "one argument per field of the audit record"
)]
async fn append_git_audit(
    state: &AppState,
    auth: &AuthContext,
    action: &str,
    workspace: &Path,
    repository: Option<&Path>,
    decision: &str,
    reason_code: &str,
    repository_count: Option<usize>,
    output_bytes: Option<usize>,
) -> Result<(), AppError> {
    let event = crate::event::EventRecord::new(
        "git.audit",
        None,
        None,
        None,
        json!({
            "request_id": format!("git_{}", uuid::Uuid::new_v4().simple()),
            "principal_id": auth.principal_id.as_str(),
            "tenant_id": auth.tenant_id.as_str(),
            "token_id": auth.token_id.as_str(),
            "action": action,
            "decision": decision,
            "reason_code": reason_code,
            "target_kind": "repository",
            "workspace_path": workspace.display().to_string(),
            "repository_path": repository.map(|path| path.display().to_string()),
            "repository_count": repository_count,
            "output_bytes": output_bytes,
            "protocol": "git.v2",
        }),
    );
    websocket::append_audit_event(state, &event).await?;
    Ok(())
}

fn combine_git_result<T>(
    operation: Result<T, AppError>,
    audit: Result<(), AppError>,
) -> Result<T, AppError> {
    match (operation, audit) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(value), Err(audit_error)) => {
            warn!(audit_error = %audit_error, "Git operation completed but audit persistence failed");
            Ok(value)
        }
        (Err(operation_error), Ok(())) => Err(operation_error),
        (Err(operation_error), Err(audit_error)) => {
            warn!(
                operation_error = %operation_error,
                audit_error = %audit_error,
                "failed to persist Git audit event"
            );
            Err(operation_error)
        }
    }
}

fn truncate_git_error(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn error_response(id: Option<String>, error: AppError) -> Value {
    let mut payload = json!({ "code": error.code(), "message": error.to_string() });
    if let Some(region) = error.claude_region() {
        payload["region"] = json!(region);
    }
    json!({ "id": id, "type": "server.error", "payload": payload })
}

#[derive(Debug, Serialize)]
pub(super) struct VersionResponse {
    name: &'static str,
    version: &'static str,
    /// `"host"` or `"container"`; public, so a client can show how to
    /// approve pairing before it is paired.
    deployment: &'static str,
    /// Omitted for anonymous callers.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    paths: Option<VersionPaths>,
    /// History crypto version this backend speaks; clients declare theirs
    /// with `historyEncryption` on `/v2/ws` and history requests.
    #[serde(rename = "historyEncryption")]
    history_encryption: u8,
    /// Multi-conversation `history.keys.wrapsBatch` WS command supported.
    #[serde(rename = "historyWrapsBatch")]
    history_wraps_batch: u8,
    /// Global `conversation.list.updated` WS push events supported.
    #[serde(rename = "listEvents")]
    list_events: u8,
    /// Terminal output carries a per-terminal `seq` and `terminal.attach`
    /// replays the retained tail; absent on backends that predate it.
    #[serde(rename = "terminalReplay")]
    terminal_replay: u8,
    /// Attach sends a screen snapshot when it cannot continue from `since`.
    #[serde(rename = "terminalSnapshot")]
    terminal_snapshot: u8,
    /// Device groups (docs/mesh-v1.md); absent without device auth.
    #[serde(skip_serializing_if = "Option::is_none")]
    mesh: Option<u8>,
    /// This node's group node id, with `mesh`; a relay checks it before
    /// forwarding to an address (docs/mesh-v1.md "Relay").
    #[serde(rename = "nodeId", skip_serializing_if = "Option::is_none")]
    node_id: Option<String>,
    /// With `mesh`: this node can be a group hub (docs/mesh-v1.md "Hub").
    #[serde(rename = "meshHub", skip_serializing_if = "Option::is_none")]
    mesh_hub: Option<bool>,
    /// Conversations carry a shared `readSequence` moved by
    /// `conversation.read` and announced by the `conversation.read` event.
    #[serde(rename = "readSync")]
    read_sync: u8,
    /// Workspace checkpoints are taken after each turn and can be rolled
    /// back to; absent when the server has them turned off.
    #[serde(skip_serializing_if = "Option::is_none")]
    checkpoints: Option<u8>,
    /// `PUT /v2/uploads?replace=true` replaces an upload's content in place.
    #[serde(rename = "uploadReplace")]
    upload_replace: u8,
    /// This caller runs on the daemon's machine and may register its files
    /// with `POST /v2/uploads/link`; absent for any other caller.
    #[serde(rename = "uploadLink", skip_serializing_if = "Option::is_none")]
    upload_link: Option<u8>,
    /// Voice input: `/v2/transcription/settings` and `/v2/transcriptions`.
    transcription: u8,
    /// Automatic conversation titles: `/v2/auto-title/settings`,
    /// `POST /v2/conversations/{id}/auto-title` and `autoTitle` on create.
    #[serde(rename = "autoTitle")]
    auto_title: u8,
}

#[derive(Debug, Serialize)]
pub(super) struct VersionPaths {
    data_dir: String,
    workspace_root: String,
    workspace_roots: Vec<String>,
    /// Parent of the per-conversation folders of conversations started
    /// without a workspace; usable for discovery before the first one.
    scratch_workspace_root: String,
    /// Client paths and their backend paths (`TODEX_AGENTD_PATH_MAPPINGS`).
    #[serde(rename = "pathMappings", skip_serializing_if = "Vec::is_empty")]
    path_mappings: Vec<crate::config::PathMapping>,
    /// Where private conversations' folders live: `"memory"` (a RAM
    /// filesystem) or `"disk"` (the temp directory fallback), so a client
    /// can warn before starting one.
    #[serde(rename = "privateConversationStorage")]
    private_conversation_storage: &'static str,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplaceWorkspacesRequest {
    workspaces: Vec<WorkspaceRecord>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspacesResponse {
    workspaces: Vec<WorkspaceRecord>,
    updated_at: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rejected: Vec<RejectedWorkspace>,
    /// Workspaces deleted on this backend; always present (possibly empty) so
    /// clients can tell a backend that reports deletions from an older one.
    deleted: Vec<DeletedWorkspace>,
}

/// A deleted workspace as clients see it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DeletedWorkspace {
    id: String,
    path: String,
    deleted_at: u64,
}

fn deleted_workspaces(
    tombstones: Vec<crate::workspace_store::WorkspaceTombstone>,
) -> Vec<DeletedWorkspace> {
    tombstones
        .into_iter()
        .map(|tombstone| DeletedWorkspace {
            id: tombstone.id,
            path: tombstone.path,
            deleted_at: tombstone.deleted_at,
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplaceKanbanTasksRequest {
    tasks: Vec<crate::kanban_store::KanbanTaskRecord>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct KanbanTasksResponse {
    tasks: Vec<crate::kanban_store::KanbanTaskRecord>,
    updated_at: u64,
    /// Zone task schedules' wall-clock `at` is interpreted in.
    time_zone: crate::kanban_scheduler::BackendTimeZone,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceEntriesQuery {
    cwd: String,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceDirectoriesQuery {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CreateWorkspaceDirectoryRequest {
    parent: String,
    name: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkspaceFileQuery {
    path: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SaveWorkspaceFileRequest {
    path: String,
    text: String,
    expected_text: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceFileResponse {
    name: String,
    path: String,
    mime_type: String,
    size_bytes: u64,
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct BrowserFetchRequest {
    url: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BrowserFetchResponse {
    url: String,
    status: u16,
    content_type: String,
    body: String,
}

#[derive(Debug, Serialize)]
pub(super) struct WorkspaceEntriesResponse {
    entries: Vec<WorkspaceEntry>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceDirectoriesResponse {
    root: String,
    roots: Vec<String>,
    current: String,
    parent: Option<String>,
    entries: Vec<WorkspaceDirectory>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum WorkspaceEntryKind {
    Directory,
    File,
}

#[derive(Debug, Serialize)]
struct WorkspaceEntry {
    name: String,
    path: String,
    kind: WorkspaceEntryKind,
}

#[derive(Debug, Serialize)]
struct WorkspaceDirectory {
    name: String,
    path: String,
    kind: WorkspaceEntryKind,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateConversationRequest {
    #[serde(default)]
    provider: Option<ProviderKind>,
    #[serde(default)]
    workspace: Option<PathBuf>,
    /// Start without a workspace: the daemon creates a folder for the
    /// conversation under `<data_dir>/workspace`. Excludes `workspace`.
    #[serde(default)]
    scratch_workspace: bool,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    provider_profile: Option<String>,
    /// Private (RAM-only) conversation; needs `workspace` and a provider
    /// listing `privateConversations`.
    #[serde(default)]
    ephemeral: bool,
    /// When `true`, the initial title is a placeholder that may be replaced
    /// automatically by a provider-native or model-generated title.
    #[serde(default)]
    auto_title: bool,
}

async fn create_requested_conversation(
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateConversationRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    archived: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplayQuery {
    #[serde(default)]
    after_sequence: Option<u64>,
    /// Inclusive upper bound for reverse pagination: returns the newest events
    /// with `sequence <= beforeSequence`. Wins over `afterSequence`.
    #[serde(default)]
    before_sequence: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
    /// `summary` folds process-only events (tool calls, reasoning, status and
    /// progress chatter) down to classification metadata; clients fetch the
    /// full payloads for a sequence range on demand.
    #[serde(default)]
    detail: Option<String>,
    /// History crypto version the client can decrypt (spec §5.4).
    #[serde(default)]
    history_encryption: Option<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptSkillRequest {
    resource_id: String,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptRequest {
    #[serde(default)]
    client_request_id: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    skills: Vec<PromptSkillRequest>,
    #[serde(default)]
    content: Vec<PromptContentRef>,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    work_mode: Option<String>,
    #[serde(default)]
    permission_profile: Option<String>,
    #[serde(default)]
    sandbox_mode: Option<String>,
    #[serde(default)]
    approval_policy: Option<String>,
    /// Plan-mode Claude prompts: the settings to switch to once the plan is approved.
    #[serde(default)]
    after_plan: Option<AfterPlan>,
    /// Implement-mode Claude prompts: the plan settings Claude switches to if
    /// it enters Plan mode on its own.
    #[serde(default)]
    replan: Option<Replan>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogQuery {
    provider: ProviderKind,
    workspace: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateMcpRequest {
    scope: crate::catalog::CatalogScope,
    name: String,
    config: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateMcpRequest {
    name: String,
    config: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateSkillRequest {
    source: String,
    name: String,
    content: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateSkillRequest {
    content: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplaceSkillBundleRequest {
    files: Vec<crate::catalog::SkillBundleFile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateSkillBundleRequest {
    source: String,
    name: String,
    files: Vec<crate::catalog::SkillBundleFile>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2Command {
    id: String,
    #[serde(rename = "type")]
    command_type: String,
    #[serde(default)]
    payload: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscribeRequest {
    conversation_id: String,
    #[serde(default)]
    after_sequence: Option<u64>,
    /// Replay page size, not a cap.
    #[serde(default)]
    limit: Option<usize>,
    /// `full` (default) or `summary`, folding backfilled process events like
    /// the HTTP `detail=summary`. Live events and gap recovery stay full.
    #[serde(default)]
    detail: Option<String>,
    /// Maximum number of backfilled events. Omitted replays through the
    /// high-water mark.
    #[serde(default)]
    backfill_limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnsubscribeRequest {
    conversation_id: String,
}

/// `conversation.schedule`: `at` is an RFC 3339 instant, or `null` to cancel.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleRequest {
    conversation_id: String,
    at: Option<jiff::Timestamp>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionResumeRequest {
    #[serde(default)]
    session_cursors: std::collections::BTreeMap<String, u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WsConversationRequest {
    conversation_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    skills: Vec<PromptSkillRequest>,
    #[serde(default)]
    content: Vec<PromptContentRef>,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    work_mode: Option<String>,
    #[serde(default)]
    permission_profile: Option<String>,
    #[serde(default)]
    sandbox_mode: Option<String>,
    #[serde(default)]
    approval_policy: Option<String>,
    /// Plan-mode Claude prompts: the settings to switch to once the plan is approved.
    #[serde(default)]
    after_plan: Option<AfterPlan>,
    /// Implement-mode Claude prompts: the plan settings Claude switches to if
    /// it enters Plan mode on its own.
    #[serde(default)]
    replan: Option<Replan>,
    /// Follow-up queue item id (`conversation.queue.*`); defaults to the command id.
    #[serde(default)]
    item_id: Option<String>,
    /// `conversation.queue.add`: place the item ahead of the others.
    #[serde(default)]
    front: bool,
    /// `conversation.queue.add`: queue the item and pause the queue (reason
    /// `user`) instead of starting it.
    #[serde(default)]
    paused: bool,
    /// `conversation.retry` under history encryption: the decrypted text of
    /// the request being retried.
    #[serde(default)]
    prompt: Option<String>,
    /// `conversation.cancel` / `interrupt` / `stop`: stop only this turn.
    #[serde(default)]
    turn_id: Option<String>,
    /// `conversation.fork`: keep only the history through this finished
    /// turn, where the provider's `forkAt` control action allows it.
    #[serde(default)]
    through_turn_id: Option<String>,
    /// `conversation.compact`: instructions for the summary, where the
    /// provider's `compactInstructions` capability allows them.
    #[serde(default)]
    instructions: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WsMcpRequest {
    conversation_id: String,
    #[serde(default)]
    resource_id: Option<String>,
    #[serde(default)]
    tool_name: Option<String>,
    #[serde(default)]
    arguments: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WsPermissionRequest {
    conversation_id: String,
    permission_id: String,
    decision: PermissionDecision,
}

#[cfg(test)]
mod tests {
    use axum::extract::ws::Message;
    use std::collections::BTreeMap;
    use std::fs;
    #[cfg(unix)]
    use std::process::Command as StdCommand;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::config::{AgentConfig, Config, PairingEncryption, SecurityConfig};
    use crate::conversation::{ConversationEventHub, ConversationStore};
    use crate::device_auth::test_support::TestDevice;

    #[cfg(unix)]
    #[tokio::test]
    async fn private_create_needs_a_workspace_and_echoes_ephemeral() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("todex-v2-private-{}", uuid::Uuid::new_v4()));
        let workspace = root.join("workspaces").join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let codex = root.join("codex");
        std::fs::write(&codex, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = Config {
            data_dir: root.join("data"),
            workspace_roots: vec![root.join("workspaces")],
            ..Config::default()
        };
        config.agent.codex_bin = codex.display().to_string();
        let state = AppState::new_for_tests(config).await.unwrap();
        let request =
            |body: Value| -> CreateConversationRequest { serde_json::from_value(body).unwrap() };
        for body in [
            json!({"provider": "codex", "scratchWorkspace": true, "ephemeral": true}),
            json!({"provider": "codex", "ephemeral": true}),
            json!({"provider": "grok-build", "workspace": workspace, "ephemeral": true}),
        ] {
            let error = create_requested_conversation(&state, "local", request(body.clone()))
                .await
                .unwrap_err();
            assert_eq!(error.code(), "INVALID_REQUEST", "{body}: {error}");
        }
        let manifest = create_requested_conversation(
            &state,
            "local",
            request(json!({"provider": "codex", "workspace": workspace, "ephemeral": true})),
        )
        .await
        .unwrap();
        assert_eq!(serde_json::to_value(&manifest).unwrap()["ephemeral"], true);
        let normal = create_requested_conversation(
            &state,
            "local",
            request(json!({"provider": "codex", "workspace": workspace})),
        )
        .await
        .unwrap();
        assert!(serde_json::to_value(&normal)
            .unwrap()
            .get("ephemeral")
            .is_none());
        state
            .conversations
            .delete_owned("local", &manifest.id)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    /// A websocket half whose peer never drains: every send stays pending.
    struct StalledSink;

    impl futures_util::Sink<Message> for StalledSink {
        type Error = axum::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn start_send(self: std::pin::Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
            unreachable!("poll_ready never admits an item")
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }
    }

    #[tokio::test]
    async fn socket_send_to_a_stalled_peer_hits_the_deadline() {
        let mut sink = StalledSink;
        let result = send_with_deadline(
            Duration::from_millis(20),
            sink.send(Message::Ping(Default::default())),
        )
        .await;
        assert_eq!(result, Err(SendFailure::Stalled));
    }

    #[tokio::test]
    async fn queue_send_distinguishes_a_full_queue_from_a_closed_one() {
        let (outgoing, receiver) = mpsc::channel::<Outbound>(1);
        send_with_deadline(Duration::from_millis(20), outgoing.send(json!(1).into()))
            .await
            .unwrap();
        let full =
            send_with_deadline(Duration::from_millis(20), outgoing.send(json!(2).into())).await;
        assert_eq!(full, Err(SendFailure::Stalled));
        drop(receiver);
        let closed =
            send_with_deadline(Duration::from_millis(20), outgoing.send(json!(3).into())).await;
        assert_eq!(closed, Err(SendFailure::Closed));
    }

    /// Enroll a deterministic test device against the state's data directory.
    /// The authenticator reloads the registry file when it changes on disk, so
    /// enrolling after `AppState::new` is enough.
    fn enroll(data_dir: &Path) -> TestDevice {
        let device = TestDevice::new(11);
        device.enroll(data_dir);
        device
    }

    #[tokio::test]
    async fn conversation_list_leaves_agent_call_children_out_unless_asked() {
        let root = std::env::temp_dir().join(format!("todex-v2-children-{}", Uuid::new_v4()));
        let workspace = root.join("workspaces").join("project");
        fs::create_dir_all(&workspace).unwrap();
        let workspace = fs::canonicalize(workspace).unwrap();
        let mut config = Config {
            data_dir: root.join("data"),
            workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
            ..Config::default()
        };
        config.security.enable_auth = true;
        config.agent.codex_bin = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let state = AppState::new_for_tests(config).await.unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());
        let parent = state
            .conversations
            .create_owned("local", ProviderKind::Codex, workspace.clone(), None, None)
            .await
            .unwrap();
        let child = state
            .conversations
            .create_child_owned(
                "local",
                ProviderKind::Codex,
                workspace,
                None,
                None,
                &parent.id,
                None,
            )
            .await
            .unwrap();
        let get = |uri: String| {
            let app = app.clone();
            let request = signed_request(&device, "GET", &uri, "");
            async move {
                let response = app.oneshot(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body: Value =
                    serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                        .unwrap();
                body
            }
        };
        let ids = |body: &Value| {
            body["conversations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|manifest| manifest["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let listed = get("/v2/conversations".to_owned()).await;
        assert_eq!(ids(&listed), std::slice::from_ref(&parent.id));
        assert!(listed["conversations"][0]
            .get("parentConversationId")
            .is_none());
        let all = get("/v2/conversations?includeChildren=true".to_owned()).await;
        let mut all_ids = ids(&all);
        all_ids.sort();
        let mut expected = vec![parent.id.clone(), child.id.clone()];
        expected.sort();
        assert_eq!(all_ids, expected);
        let listed_child = all["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|manifest| manifest["id"] == child.id.as_str())
            .unwrap();
        assert_eq!(listed_child["parentConversationId"], parent.id.as_str());
        // A child is still reachable by id.
        let fetched = get(format!("/v2/conversations/{}", child.id)).await;
        assert_eq!(fetched["parentConversationId"], parent.id.as_str());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn container_deployment_publishes_mappings_and_refuses_image_cli_changes() {
        let root = std::env::temp_dir().join(format!("todex-v2-container-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspace");
        fs::create_dir_all(&workspace_root).unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut config = Config {
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root.clone()],
            deployment: crate::config::DeploymentConfig {
                kind: crate::config::Deployment::Container,
                advertise_url: Some("http://127.0.0.1:7345".to_owned()),
                image_cli_dirs: vec![executable.parent().unwrap().to_path_buf()],
                path_mappings: vec![crate::config::PathMapping {
                    host_path: r"C:\Users\me\code".to_owned(),
                    backend_path: workspace_root.join("code").display().to_string(),
                }],
            },
            ..Config::default()
        };
        config.agent.codex_bin = executable.display().to_string();
        let state = AppState::new_for_tests(config).await.unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state);
        let read = |response: axum::response::Response| async move {
            let status = response.status();
            let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        };

        let (_, anonymous) = read(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/v2/version")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(anonymous["deployment"], "container");
        assert!(anonymous.get("pathMappings").is_none());
        assert!(anonymous.get("data_dir").is_none());

        let (_, signed) = read(
            app.clone()
                .oneshot(signed_request(&device, "GET", "/v2/version", ""))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(signed["deployment"], "container");
        assert_eq!(
            signed["pathMappings"],
            json!([{
                "hostPath": r"C:\Users\me\code",
                "backendPath": workspace_root.join("code").display().to_string(),
            }])
        );

        for action in ["upgrade", "install"] {
            let uri = format!("/v2/providers/codex/{action}");
            let (status, body) = read(
                app.clone()
                    .oneshot(signed_request(&device, "POST", &uri, ""))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{action}: {body}");
            assert_eq!(body["code"], "CLI_MANAGED_BY_IMAGE", "{action}");
        }
        let _ = fs::remove_dir_all(root);
    }

    fn signed_request(device: &TestDevice, method: &str, uri: &str, body: &str) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        for (name, value) in device.sign(method, uri, body.as_bytes()) {
            builder = builder.header(name, value);
        }
        builder.body(Body::from(body.to_owned())).unwrap()
    }

    /// Buffer an already-built request body and attach a device signature.
    /// Keeps the existing builder-style test bodies intact.
    async fn resign(device: &TestDevice, request: Request<Body>) -> Request<Body> {
        let (parts, body) = request.into_parts();
        let bytes = to_bytes(body, 32 * 1024 * 1024).await.unwrap();
        let mut request = Request::from_parts(parts, Body::from(bytes.clone()));
        let uri = request.uri().to_string();
        let method = request.method().as_str().to_owned();
        for (name, value) in device.sign(&method, &uri, &bytes) {
            request.headers_mut().insert(name, value.parse().unwrap());
        }
        request
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_workspace_operations_require_auth_and_idle_agent() {
        let root = std::env::temp_dir().join(format!("todex-v2-git-workspace-{}", Uuid::new_v4()));
        let workspace = root.join("workspaces/project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".into(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![root.join("workspaces")],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".into(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: vec![],
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let app = crate::server::loopback_test_router(state.clone());
        let device = enroll(&root.join("data"));
        let request = |device: Option<&TestDevice>, operation: Value| {
            let body = json!({"workspacePath":workspace, "operation":operation}).to_string();
            match device {
                Some(device) => signed_request(device, "POST", "/v2/git/operation", &body),
                None => Request::builder()
                    .method("POST")
                    .uri("/v2/git/operation")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            }
        };
        let auth = Some(&device);
        let init = json!({"action":"init"});
        assert_eq!(
            app.clone()
                .oneshot(request(None, init.clone()))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(request(auth, json!({"action":"init", "command":"unsafe"})))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            app.clone()
                .oneshot(request(auth, init))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let read_uri = format!("/v2/git/workspace?workspacePath={}", workspace.display());
        assert_eq!(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri(&read_uri)
                        .body(Body::empty())
                        .unwrap()
                )
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let snapshot = app
            .clone()
            .oneshot(signed_request(&device, "GET", &read_uri, ""))
            .await
            .unwrap();
        assert_eq!(snapshot.status(), StatusCode::OK);
        let payload: Value =
            serde_json::from_slice(&to_bytes(snapshot.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(payload["initialized"], true);
        assert_eq!(payload["branches"], json!([]));
        let status_uri = format!("/v2/git/status?workspacePath={}", workspace.display());
        assert_eq!(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri(&status_uri)
                        .body(Body::empty())
                        .unwrap()
                )
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let status = app
            .clone()
            .oneshot(signed_request(&device, "GET", &status_uri, ""))
            .await
            .unwrap();
        assert_eq!(status.status(), StatusCode::OK);
        let status: Value =
            serde_json::from_slice(&to_bytes(status.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(status["initialized"], true);
        assert_eq!(status["worktreeKind"], "main");
        assert_eq!(status["changedFiles"], 0);
        assert_eq!(status["additions"], 0);
        assert_eq!(status["deletions"], 0);
        assert_eq!(status["statsTruncated"], false);
        assert_eq!(status["upstream"], Value::Null);
        assert_eq!(status["ahead"], Value::Null);
        assert_eq!(status["behind"], Value::Null);
        let log_uri = format!(
            "/v2/git/log?workspacePath={}&skip=0&limit=5",
            workspace.display()
        );
        assert_eq!(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri(&log_uri)
                        .body(Body::empty())
                        .unwrap()
                )
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let log = app
            .clone()
            .oneshot(signed_request(&device, "GET", &log_uri, ""))
            .await
            .unwrap();
        assert_eq!(log.status(), StatusCode::OK);
        let log: Value =
            serde_json::from_slice(&to_bytes(log.into_body(), 1024 * 1024).await.unwrap()).unwrap();
        assert_eq!(log["initialized"], true);
        assert_eq!(log["commits"], json!([]));
        assert_eq!(log["hasMore"], false);
        let bad_limit = format!("/v2/git/log?workspacePath={}&limit=0", workspace.display());
        assert_eq!(
            app.clone()
                .oneshot(signed_request(&device, "GET", &bad_limit, ""))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );

        let mut manifest = crate::conversation::ConversationManifest::new(
            ProviderKind::Pi,
            fs::canonicalize(&workspace).unwrap(),
            None,
            None,
        );
        manifest.status = crate::conversation::ConversationStatus::Running;
        ConversationStore::new(state.config.data_dir.clone())
            .await
            .unwrap()
            .create(manifest)
            .await
            .unwrap();
        assert_eq!(
            app.clone()
                .oneshot(request(auth, json!({"action":"push"})))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        let outside = app
            .oneshot(signed_request(
                &device,
                "GET",
                &format!("/v2/git/workspace?workspacePath={}", root.display()),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(outside.status(), StatusCode::FORBIDDEN);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn browser_url_allowlist_accepts_only_loopback_hosts() {
        for url in [
            "http://localhost",
            "http://127.0.0.1:5173",
            "http://[::1]:3000",
        ] {
            let parsed = reqwest::Url::parse(&validate_browser_url(url).unwrap()).unwrap();
            assert!(
                is_allowed_browser_target(&parsed),
                "expected allowed URL: {url}"
            );
        }
        for url in [
            "https://example.com",
            "http://192.168.1.2",
            "http://localhost.evil",
        ] {
            let parsed = reqwest::Url::parse(&validate_browser_url(url).unwrap()).unwrap();
            assert!(
                !is_allowed_browser_target(&parsed),
                "expected blocked URL: {url}"
            );
        }
    }

    #[tokio::test]
    async fn v2_http_requires_auth_and_persists_an_owned_conversation() {
        let root = std::env::temp_dir().join(format!("todex-v2-http-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());

        let unauthenticated = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v2/providers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
        for (method, uri) in [
            ("GET", "/v2/ssh/hosts"),
            ("POST", "/v2/ssh/hosts/web/test"),
            ("POST", "/v2/ssh/keys/id_ed25519/deploy"),
            ("PUT", "/v2/ssh/hosts/web/agent-access"),
            ("GET", "/v2/ssh/settings"),
            ("PUT", "/v2/ssh/settings"),
            ("GET", "/v2/ssh/agent-output-filter"),
            ("GET", "/v2/ssh/agent-local"),
            ("PUT", "/v2/ssh/agent-local"),
            ("GET", "/v2/ssh/agent-approval"),
            ("PUT", "/v2/ssh/agent-approval"),
            ("PUT", "/v2/ssh/agent-output-filter"),
            ("POST", "/v2/ftp/sites"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }

        let settings = app
            .clone()
            .oneshot(signed_request(&device, "GET", "/v2/ssh/settings", ""))
            .await
            .unwrap();
        assert_eq!(settings.status(), StatusCode::OK);
        let settings_body = to_bytes(settings.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&settings_body).unwrap(),
            json!({
                "serverAliveEnabled": false,
                "serverAliveInterval": 15,
                "serverAliveCountMax": 3,
                "acceptNewHostKeys": true,
            })
        );
        // A body from a client without the host key setting keeps it on.
        let enabled =
            r#"{"serverAliveEnabled":true,"serverAliveInterval":20,"serverAliveCountMax":4}"#;
        let saved = app
            .clone()
            .oneshot(signed_request(&device, "PUT", "/v2/ssh/settings", enabled))
            .await
            .unwrap();
        assert_eq!(saved.status(), StatusCode::OK);
        let defaults = std::fs::read_to_string(root.join("data/ssh/defaults.conf")).unwrap();
        assert!(defaults.contains("ServerAliveInterval 20\n  ServerAliveCountMax 4\n"));
        let out_of_range =
            r#"{"serverAliveEnabled":true,"serverAliveInterval":1,"serverAliveCountMax":4}"#;
        let rejected = app
            .clone()
            .oneshot(signed_request(
                &device,
                "PUT",
                "/v2/ssh/settings",
                out_of_range,
            ))
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

        let filter = app
            .clone()
            .oneshot(signed_request(
                &device,
                "GET",
                "/v2/ssh/agent-output-filter",
                "",
            ))
            .await
            .unwrap();
        assert_eq!(filter.status(), StatusCode::OK);
        let all_on = json!({
            "enabled": true,
            "categories": {
                "privateKey": true, "publicKey": true, "credential": true,
                "bankCard": true, "idCard": true, "proxyCredential": true,
                "urlToken": false, "highEntropy": false, "uuid": false,
                "email": false, "phone": false, "publicIp": false,
            },
            "customKeys": [],
        });
        assert_eq!(
            serde_json::from_slice::<Value>(&to_bytes(filter.into_body(), 4096).await.unwrap())
                .unwrap(),
            all_on
        );
        let mut changed = all_on.clone();
        changed["categories"]["publicKey"] = json!(false);
        changed["categories"]["uuid"] = json!(true);
        changed["customKeys"] = json!(["router_pin"]);
        let saved = app
            .clone()
            .oneshot(signed_request(
                &device,
                "PUT",
                "/v2/ssh/agent-output-filter",
                &changed.to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(saved.status(), StatusCode::OK);
        let store: Value =
            serde_json::from_slice(&std::fs::read(root.join("data/ssh/store.json")).unwrap())
                .unwrap();
        assert_eq!(store["agentOutputFilter"], changed);
        // A client that predates the newer switches keeps them as saved.
        let old_client = json!({
            "enabled": true,
            "categories": {
                "privateKey": true, "publicKey": true, "credential": true,
                "bankCard": true, "idCard": true,
            },
        });
        let merged = app
            .clone()
            .oneshot(signed_request(
                &device,
                "PUT",
                "/v2/ssh/agent-output-filter",
                &old_client.to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(merged.status(), StatusCode::OK);
        let merged: Value =
            serde_json::from_slice(&to_bytes(merged.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(merged["categories"]["publicKey"], true);
        assert_eq!(merged["categories"]["uuid"], true);
        assert_eq!(merged["customKeys"], json!(["router_pin"]));
        for invalid in [
            r#"{"enabled":true}"#.to_owned(),
            json!({ "enabled": true, "categories": all_on["categories"], "extra": 1 }).to_string(),
            json!({ "enabled": true, "categories": { "future": true } }).to_string(),
            json!({ "enabled": true, "categories": {}, "customKeys": ["has space"] }).to_string(),
        ] {
            let rejected = app
                .clone()
                .oneshot(signed_request(
                    &device,
                    "PUT",
                    "/v2/ssh/agent-output-filter",
                    &invalid,
                ))
                .await
                .unwrap();
            assert_eq!(rejected.status(), StatusCode::BAD_REQUEST, "{invalid}");
        }

        for (method, body, status, expected) in [
            ("GET", "", StatusCode::OK, json!({ "enabled": false })),
            (
                "PUT",
                r#"{"enabled":true}"#,
                StatusCode::OK,
                json!({ "enabled": true }),
            ),
            ("GET", "", StatusCode::OK, json!({ "enabled": true })),
            (
                "PUT",
                r#"{"enabled":true,"x":1}"#,
                StatusCode::BAD_REQUEST,
                Value::Null,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(signed_request(&device, method, "/v2/ssh/agent-local", body))
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{method} {body}");
            if status == StatusCode::OK {
                let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
            }
        }

        for (method, body, status, expected) in [
            (
                "GET",
                "",
                StatusCode::OK,
                json!({ "enabled": true, "scope": "host" }),
            ),
            (
                "PUT",
                r#"{"enabled":true,"scope":"command"}"#,
                StatusCode::OK,
                json!({ "enabled": true, "scope": "command" }),
            ),
            (
                "GET",
                "",
                StatusCode::OK,
                json!({ "enabled": true, "scope": "command" }),
            ),
            (
                "PUT",
                r#"{"enabled":false}"#,
                StatusCode::BAD_REQUEST,
                Value::Null,
            ),
            (
                "PUT",
                r#"{"enabled":true,"scope":"server"}"#,
                StatusCode::BAD_REQUEST,
                Value::Null,
            ),
            (
                "PUT",
                r#"{"enabled":false,"scope":"host","x":1}"#,
                StatusCode::BAD_REQUEST,
                Value::Null,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(signed_request(
                    &device,
                    method,
                    "/v2/ssh/agent-approval",
                    body,
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{method} {body}");
            if status == StatusCode::OK {
                let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
            }
        }

        let providers = app
            .clone()
            .oneshot(signed_request(&device, "GET", "/v2/providers", ""))
            .await
            .unwrap();
        assert_eq!(providers.status(), StatusCode::OK);
        let providers_body = to_bytes(providers.into_body(), 1024 * 1024).await.unwrap();
        let providers_json: Value = serde_json::from_slice(&providers_body).unwrap();
        let codex_actions = providers_json["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["id"] == "codex")
            .unwrap()["capabilities"]["controlActions"]
            .as_array()
            .unwrap();
        for action in ["cancel", "interrupt", "followUp", "retry"] {
            assert!(
                codex_actions.iter().any(|value| value == action),
                "missing {action}"
            );
        }

        assert!(codex_actions.iter().any(|value| value == "fork"));
        assert!(codex_actions.iter().any(|value| value == "compact"));
        assert!(!codex_actions.iter().any(|value| value == "resume"));
        for provider in providers_json["providers"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|provider| provider["id"] != "codex")
        {
            let actions = provider["capabilities"]["controlActions"]
                .as_array()
                .unwrap();
            assert!(!actions.iter().any(|value| value == "resume"));
            let id = provider["id"].as_str().unwrap();
            assert_eq!(
                actions.iter().any(|value| value == "fork"),
                matches!(id, "claude-code" | "grok-build" | "pi" | "opencode" | "omp")
            );
            assert_eq!(actions.iter().any(|value| value == "compact"), id == "pi");
        }

        let pi_capabilities = &providers_json["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["id"] == "pi")
            .unwrap()["capabilities"];
        assert_eq!(pi_capabilities["runtimeStop"], true);
        assert_eq!(pi_capabilities["sessionCommands"], true);
        assert_eq!(pi_capabilities["extensionMessages"], true);
        assert!(pi_capabilities["extensionUi"]
            .as_array()
            .unwrap()
            .iter()
            .any(|method| method == "set_editor_text"));

        let create = app
            .clone()
            .oneshot(signed_request(
                &device,
                "POST",
                "/v2/conversations",
                &json!({
                    "provider": "codex",
                    "workspace": workspace,
                    "title": "HTTP fixture",
                })
                .to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(create.status(), StatusCode::OK);
        let created: ConversationManifest =
            serde_json::from_slice(&to_bytes(create.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(created.owner_id, "local");
        let commands = app.clone().oneshot(signed_request(
            &device,
            "GET",
            &format!("/v2/providers/commands?conversationId={}&provider=pi&workspace=/untrusted-spoof", created.id),
            "",
        )).await.unwrap();
        assert_eq!(commands.status(), StatusCode::OK);
        let catalog: Value =
            serde_json::from_slice(&to_bytes(commands.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(catalog["provider"], "codex");
        assert_eq!(catalog["conversationId"], created.id);
        assert_eq!(catalog["catalogSource"], "discovery");
        assert!(!catalog["commands"].as_array().unwrap().is_empty());
        let foreign = state
            .conversations
            .create_owned(
                "other-owner",
                ProviderKind::Pi,
                created.workspace.clone(),
                None,
                None,
            )
            .await
            .unwrap();
        for (method, uri) in [
            (
                "GET",
                format!("/v2/providers/commands?conversationId={}", foreign.id),
            ),
            (
                "POST",
                format!("/v2/conversations/{}/runtime/stop", foreign.id),
            ),
            (
                "POST",
                format!("/v2/conversations/{}/background-tasks/stop", foreign.id),
            ),
        ] {
            let denied = app
                .clone()
                .oneshot(signed_request(&device, method, &uri, ""))
                .await
                .unwrap();
            assert_eq!(denied.status(), StatusCode::NOT_FOUND);
        }
        let pi = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Pi,
                created.workspace.clone(),
                None,
                None,
            )
            .await
            .unwrap();
        let stopped = app
            .clone()
            .oneshot(signed_request(
                &device,
                "POST",
                &format!("/v2/conversations/{}/runtime/stop", pi.id),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(stopped.status(), StatusCode::OK);
        // Only providers that can stop background tasks take the request.
        let unsupported = app
            .clone()
            .oneshot(signed_request(
                &device,
                "POST",
                &format!("/v2/conversations/{}/background-tasks/stop", created.id),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(unsupported.status(), StatusCode::NOT_IMPLEMENTED);

        let replay = app
            .oneshot(signed_request(
                &device,
                "GET",
                &format!(
                    "/v2/conversations/{}/events?historyEncryption=1",
                    created.id
                ),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);

        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_turns_list_user_messages_and_page_their_events() {
        let root = std::env::temp_dir().join(format!("todex-v2-turns-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());
        let manifest = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Codex,
                workspace,
                Some("Reverse replay fixture".to_owned()),
                None,
            )
            .await
            .unwrap();
        let store = ConversationStore::new(state.config.data_dir.clone())
            .await
            .unwrap();
        for index in 1..=8 {
            store
                .append(&manifest.id, "fixture.event", json!({ "index": index }))
                .await
                .unwrap();
        }

        let mut prompts = Vec::new();
        for index in 1..=9u64 {
            let (event_type, payload) = if index % 3 == 1 {
                (
                    "message.created",
                    json!({ "role": "user", "content": format!("prompt {index}") }),
                )
            } else {
                ("fixture.event", json!({ "index": index }))
            };
            let event = store
                .append(&manifest.id, event_type, payload)
                .await
                .unwrap();
            if event_type == "message.created" {
                prompts.push(event.sequence);
            }
        }
        let [first, second, third] = prompts[..] else {
            panic!("three prompts")
        };
        let get = |query: String| {
            let app = app.clone();
            let device = &device;
            let path = format!(
                "/v2/conversations/{}/turns?historyEncryption=1{query}",
                manifest.id
            );
            async move {
                let response = app
                    .oneshot(signed_request(device, "GET", &path, ""))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                serde_json::from_slice::<Value>(
                    &to_bytes(response.into_body(), 1024 * 1024).await.unwrap(),
                )
                .unwrap()
            }
        };
        let sequences_of = |body: &Value| {
            body["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|event| event["sequence"].as_u64().unwrap())
                .collect::<Vec<_>>()
        };

        let newest = get("&limit=2".to_owned()).await;
        assert_eq!(newest["sequences"], json!(prompts));
        assert_eq!(sequences_of(&newest), vec![second, third]);
        assert_eq!(newest["events"][1]["type"], "message.created");
        assert_eq!(newest["hasMore"], true);
        assert_eq!(newest["beforeSequence"], second - 1);

        let rest = get(format!("&beforeSequence={}&limit=2", second - 1)).await;
        assert_eq!(sequences_of(&rest), vec![first]);
        assert_eq!(rest["hasMore"], false);

        // Only prompts after the ones a client already holds.
        let since = get(format!("&afterSequence={second}")).await;
        assert_eq!(sequences_of(&since), vec![third]);
        assert_eq!(since["hasMore"], false);
        assert_eq!(since["sequences"], json!(prompts));

        let response = app
            .clone()
            .oneshot(signed_request(
                &device,
                "GET",
                &format!("/v2/conversations/{}/turns", manifest.id),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);

        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_events_before_sequence_pages_backward() {
        let root = std::env::temp_dir().join(format!("todex-v2-events-before-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());
        let manifest = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Codex,
                workspace,
                Some("Reverse replay fixture".to_owned()),
                None,
            )
            .await
            .unwrap();
        let store = ConversationStore::new(state.config.data_dir.clone())
            .await
            .unwrap();
        for index in 1..=8 {
            store
                .append(&manifest.id, "fixture.event", json!({ "index": index }))
                .await
                .unwrap();
        }

        let response = app
            .clone()
            .oneshot(signed_request(
                &device,
                "GET",
                &format!(
                    "/v2/conversations/{}/events?historyEncryption=1&beforeSequence=8&limit=3",
                    manifest.id
                ),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        let events = body["events"].as_array().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["sequence"], 6);
        assert_eq!(events[2]["sequence"], 8);
        assert_eq!(body["hasMore"], true);

        let head = app
            .oneshot(signed_request(
                &device,
                "GET",
                &format!(
                    "/v2/conversations/{}/events?historyEncryption=1&beforeSequence=5&limit=10",
                    manifest.id
                ),
                "",
            ))
            .await
            .unwrap();
        let head_body: Value =
            serde_json::from_slice(&to_bytes(head.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(head_body["events"].as_array().unwrap().len(), 5);
        assert_eq!(head_body["hasMore"], false);

        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_subscription_replays_through_high_water_and_clamps_future_cursors() {
        let root = std::env::temp_dir().join(format!("todex-v2-replay-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let store = ConversationStore::new(state.config.data_dir.clone())
            .await
            .unwrap();
        let hub = ConversationEventHub::default();
        state.conversations =
            ConversationSupervisor::new(state.config.clone(), store.clone(), hub.clone());
        state.conversation_hub = hub.clone();
        let manifest = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Codex,
                workspace,
                Some("Replay fixture".to_owned()),
                None,
            )
            .await
            .unwrap();
        for index in 1..=3 {
            store
                .append(&manifest.id, "fixture.event", json!({ "index": index }))
                .await
                .unwrap();
        }

        let (outgoing, mut events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();
        let (replayed, ack) = subscribe_and_collect(
            &state,
            &outgoing,
            &mut events,
            &mut subscriptions,
            "subscribe-1",
            json!({
                "conversationId": manifest.id,
                "afterSequence": 0,
                "limit": 1,
            }),
        )
        .await;
        assert_eq!(ack["type"], "server.result");
        assert_eq!(ack["payload"]["nextSequence"], 4);
        assert_eq!(ack["payload"]["hasMore"], false);

        let mut sequences = Vec::new();
        for event in &replayed {
            assert_eq!(event["delivery"], "replay");
            sequences.push(event["payload"]["sequence"].as_u64().unwrap());
        }
        assert_eq!(sequences, vec![1, 2, 3, 4]);
        subscriptions.abort_all();

        let (future_outgoing, mut future_events) = mpsc::channel(16);
        let mut future_subscriptions = WsSubscriptions::declared();
        let (replayed, ack) = subscribe_and_collect(
            &state,
            &future_outgoing,
            &mut future_events,
            &mut future_subscriptions,
            "subscribe-future",
            json!({
                "conversationId": manifest.id,
                "afterSequence": 10_000,
            }),
        )
        .await;
        assert!(replayed.is_empty());
        assert_eq!(ack["payload"]["nextSequence"], 4);
        assert!(matches!(
            future_events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        let live = store
            .append(&manifest.id, "fixture.live", json!({}))
            .await
            .unwrap();
        hub.publish(live);
        let received = tokio::time::timeout(Duration::from_secs(1), future_events.recv())
            .await
            .expect("future-cursor subscription should receive a live event")
            .expect("future-cursor subscription channel should remain open")
            .into_value();
        assert_eq!(received["payload"]["sequence"], 5);
        assert_eq!(received["delivery"], "live");
        // A late publisher must not make a persisted predecessor disappear.
        let sixth = store
            .append(&manifest.id, "fixture.live", json!({}))
            .await
            .unwrap();
        let seventh = store
            .append(&manifest.id, "fixture.live", json!({}))
            .await
            .unwrap();
        hub.publish(seventh);
        hub.publish(sixth);
        for expected in [6, 7] {
            let received = tokio::time::timeout(Duration::from_secs(1), future_events.recv())
                .await
                .unwrap()
                .unwrap()
                .into_value();
            assert_eq!(received["payload"]["sequence"], expected);
            assert_eq!(
                received["delivery"],
                if expected == 6 { "replay" } else { "live" }
            );
        }
        future_subscriptions.abort_all();
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_subscription_backfill_honors_summary_detail_and_cap() {
        let root = std::env::temp_dir().join(format!("todex-v2-backfill-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let store = ConversationStore::new(state.config.data_dir.clone())
            .await
            .unwrap();
        let hub = ConversationEventHub::default();
        state.conversations =
            ConversationSupervisor::new(state.config.clone(), store.clone(), hub.clone());
        state.conversation_hub = hub.clone();
        let manifest = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Codex,
                workspace,
                Some("Backfill fixture".to_owned()),
                None,
            )
            .await
            .unwrap();
        let tool_event = |index: u64| {
            json!({
                "turnId": "turn-1",
                "block": {"id": format!("call-{index}"), "category": "tool", "phase": "completed", "turnId": "turn-1"},
                "toolCallId": format!("call-{index}"),
                "result": "x".repeat(4096),
            })
        };
        for index in 1..=5 {
            store
                .append(&manifest.id, "provider.event", tool_event(index))
                .await
                .unwrap();
        }
        let (outgoing, mut events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();

        let (_, invalid) = subscribe_and_collect(
            &state,
            &outgoing,
            &mut events,
            &mut subscriptions,
            "bad-detail",
            json!({"conversationId": manifest.id, "detail": "compact"}),
        )
        .await;
        assert_eq!(invalid["type"], "server.error");
        assert_eq!(invalid["payload"]["code"], "INVALID_REQUEST");

        let (replayed, ack) = subscribe_and_collect(
            &state,
            &outgoing,
            &mut events,
            &mut subscriptions,
            "capped",
            json!({
                "conversationId": manifest.id,
                // Sequence 1 is `conversation.created`.
                "afterSequence": 1,
                "limit": 2,
                "detail": "summary",
                "backfillLimit": 3,
            }),
        )
        .await;
        let result = &ack["payload"];
        assert_eq!(result["nextSequence"], 4);
        assert_eq!(result["hasMore"], true);
        assert_eq!(result["lastSequence"], 6);
        assert_eq!(replayed.len(), 3);
        for (event, expected) in replayed.iter().zip(2..=4) {
            assert_eq!(event["delivery"], "replay");
            assert_eq!(event["payload"]["sequence"], expected);
            assert_eq!(event["payload"]["payload"]["detailStub"], true);
            assert!(event["payload"]["payload"].get("result").is_none());
        }
        assert!(events.try_recv().is_err(), "backfill must stop at the cap");

        // Live delivery resumes after the high-water mark; the capped range is
        // left to HTTP paging instead of being replayed as a gap.
        let live = store
            .append(&manifest.id, "provider.event", tool_event(6))
            .await
            .unwrap();
        hub.publish(live);
        let received = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap()
            .into_value();
        assert_eq!(received["delivery"], "live");
        assert_eq!(received["payload"]["sequence"], 7);
        assert_eq!(received["payload"]["payload"]["result"], "x".repeat(4096));
        subscriptions.abort_all();

        // A cap covering the backlog behaves like an uncapped subscription.
        let (outgoing, mut events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();
        let (replayed, ack) = subscribe_and_collect(
            &state,
            &outgoing,
            &mut events,
            &mut subscriptions,
            "covered",
            json!({"conversationId": manifest.id, "afterSequence": 5, "backfillLimit": 10}),
        )
        .await;
        assert_eq!(ack["payload"]["nextSequence"], 7);
        assert_eq!(ack["payload"]["hasMore"], false);
        assert_eq!(replayed.len(), 2);
        for (event, expected) in replayed.iter().zip([6, 7]) {
            assert_eq!(event["payload"]["sequence"], expected);
            assert_eq!(event["payload"]["payload"]["result"], "x".repeat(4096));
        }
        subscriptions.abort_all();
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_http_responses_are_gzipped_without_breaking_signatures_or_websockets() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let root = std::env::temp_dir().join(format!("todex-v2-gzip-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let store = ConversationStore::new(state.config.data_dir.clone())
            .await
            .unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());
        let manifest = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Codex,
                workspace,
                Some("Gzip fixture".to_owned()),
                None,
            )
            .await
            .unwrap();
        for index in 1..=20 {
            store
                .append(
                    &manifest.id,
                    "fixture.event",
                    json!({ "index": index, "text": "history ".repeat(64) }),
                )
                .await
                .unwrap();
        }
        let uri = format!(
            "/v2/conversations/{}/events?historyEncryption=1&afterSequence=0&limit=200",
            manifest.id
        );
        let mut request = signed_request(&device, "GET", &uri, "");
        request
            .headers_mut()
            .insert("accept-encoding", "gzip".parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-encoding"], "gzip");
        let compressed = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(&compressed[..2], &[0x1f, 0x8b]);

        let plain = app
            .clone()
            .oneshot(signed_request(&device, "GET", &uri, ""))
            .await
            .unwrap();
        assert!(plain.headers().get("content-encoding").is_none());
        let plain = to_bytes(plain.into_body(), 1024 * 1024).await.unwrap();
        let body: Value = serde_json::from_slice(&plain).unwrap();
        // `conversation.created` plus the fixtures.
        assert_eq!(body["events"].as_array().unwrap().len(), 21);
        assert!(compressed.len() * 4 < plain.len());

        let mut small = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        small
            .headers_mut()
            .insert("accept-encoding", "gzip".parse().unwrap());
        let small = app.clone().oneshot(small).await.unwrap();
        assert!(small.headers().get("content-encoding").is_none());

        // Browsers send Accept-Encoding on the upgrade request as well.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let mut upgrade = format!("ws://{addr}/v2/ws?{}", device.sign_query("/v2/ws"))
            .into_client_request()
            .unwrap();
        upgrade
            .headers_mut()
            .insert("accept-encoding", "gzip, deflate".parse().unwrap());
        let (mut ws, response) = tokio_tungstenite::connect_async(upgrade)
            .await
            .expect("websocket upgrade with accept-encoding");
        assert!(response.headers().get("content-encoding").is_none());
        ws.send(WsMessage::Text(
            json!({ "id": "ping-1", "type": "server.ping", "payload": {} })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let ping = wait_for_ws_message(&mut ws, |message| {
            message["id"] == "ping-1" && message["type"] == "server.result"
        })
        .await;
        assert_eq!(ping["payload"]["pong"], true);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_unsubscribe_releases_the_subscription_slot() {
        let root = std::env::temp_dir().join(format!("todex-v2-unsub-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let store = ConversationStore::new(state.config.data_dir.clone())
            .await
            .unwrap();
        let hub = ConversationEventHub::default();
        state.conversations =
            ConversationSupervisor::new(state.config.clone(), store.clone(), hub.clone());
        state.conversation_hub = hub.clone();
        let manifest = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Codex,
                workspace,
                Some("Unsubscribe fixture".to_owned()),
                None,
            )
            .await
            .unwrap();

        let (outgoing, mut events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        let (_, subscribed) = subscribe_and_collect(
            &state,
            &outgoing,
            &mut events,
            &mut subscriptions,
            "sub",
            json!({ "conversationId": manifest.id }),
        )
        .await;
        assert_eq!(subscribed["payload"]["subscribed"], true);
        assert_eq!(subscriptions.tasks.len(), 1);

        let result = dispatch_command_inner(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            &V2Command {
                id: "unsub".to_owned(),
                command_type: "conversation.unsubscribe".to_owned(),
                payload: json!({ "conversationId": manifest.id }),
            },
        )
        .await
        .unwrap();
        assert_eq!(result["unsubscribed"], true);
        assert!(subscriptions.active.lock().await.is_empty());
        assert!(subscriptions.tasks.is_empty());
        assert!(
            !hub.has_channel(&manifest.id),
            "unsubscribe reclaims the channel"
        );

        // Unsubscribing an absent conversation is idempotent, and the freed
        // slot accepts a fresh subscription.
        let repeated = dispatch_command_inner(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            &V2Command {
                id: "unsub-again".to_owned(),
                command_type: "conversation.unsubscribe".to_owned(),
                payload: json!({ "conversationId": manifest.id }),
            },
        )
        .await
        .unwrap();
        assert_eq!(repeated["unsubscribed"], false);

        let (_, resubscribed) = subscribe_and_collect(
            &state,
            &outgoing,
            &mut events,
            &mut subscriptions,
            "resub",
            json!({ "conversationId": manifest.id }),
        )
        .await;
        assert_eq!(resubscribed["payload"]["subscribed"], true);
        subscriptions.abort_all();
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_follow_up_queue_commands_route_to_the_backend_queue() {
        let root = std::env::temp_dir().join(format!("todex-v2-queue-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let manifest = state
            .conversations
            .create_owned("local", ProviderKind::ClaudeCode, workspace, None, None)
            .await
            .unwrap();
        let (outgoing, _events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        macro_rules! run {
            ($id:expr, $type:expr, $payload:expr $(,)?) => {{
                assert!(is_v2_native_command($type));
                dispatch_command_inner(
                    &state,
                    &outgoing,
                    &mut subscriptions,
                    &event_scope,
                    "local",
                    "local",
                    &V2Command {
                        id: $id.to_owned(),
                        command_type: $type.to_owned(),
                        payload: $payload,
                    },
                )
                .await
            }};
        }
        let listed = run!(
            "list",
            "conversation.queue.list",
            json!({ "conversationId": manifest.id }),
        )
        .unwrap();
        assert_eq!(listed["conversationId"], manifest.id);
        assert_eq!(listed["queue"]["items"], json!([]));
        assert_eq!(listed["queue"]["paused"], false);
        let cleared = run!(
            "clear",
            "conversation.queue.clear",
            json!({ "conversationId": manifest.id }),
        )
        .unwrap();
        assert_eq!(cleared["queue"]["items"], json!([]));
        let missing_id = run!(
            "remove",
            "conversation.queue.remove",
            json!({ "conversationId": manifest.id }),
        )
        .unwrap_err();
        assert_eq!(missing_id.code(), "INVALID_REQUEST");
        let absent = run!(
            "remove-absent",
            "conversation.queue.remove",
            json!({ "conversationId": manifest.id, "itemId": "absent" }),
        )
        .unwrap_err();
        assert_eq!(absent.code(), "NOT_FOUND");

        let added = run!(
            "add",
            "conversation.queue.add",
            json!({
                "conversationId": manifest.id,
                "itemId": "held",
                "text": "candidate",
                "paused": true,
                "content": [{ "type": "image", "data": "aGk=", "mimeType": "image/png" }],
                "skills": [],
            }),
        )
        .unwrap();
        assert_eq!(added["status"], "queued");
        let listed = run!(
            "list-held",
            "conversation.queue.list",
            json!({ "conversationId": manifest.id }),
        )
        .unwrap();
        assert_eq!(listed["queue"]["paused"], true);
        assert_eq!(listed["queue"]["pauseReason"], "user");
        assert_eq!(listed["queue"]["items"][0]["id"], "held");
        let paused = run!(
            "pause",
            "conversation.queue.pause",
            json!({ "conversationId": manifest.id }),
        )
        .unwrap();
        assert_eq!(paused["conversationId"], manifest.id);
        assert_eq!(paused["queue"]["pauseReason"], "user");

        let missing_take_id = run!(
            "take-no-id",
            "conversation.queue.take",
            json!({ "conversationId": manifest.id }),
        )
        .unwrap_err();
        assert_eq!(missing_take_id.code(), "INVALID_REQUEST");
        let taken = run!(
            "take",
            "conversation.queue.take",
            json!({ "conversationId": manifest.id, "itemId": "held" }),
        )
        .unwrap();
        assert_eq!(taken["conversationId"], manifest.id);
        assert_eq!(taken["itemId"], "held");
        assert_eq!(taken["item"]["text"], "candidate");
        assert_eq!(
            taken["item"]["content"],
            json!([{ "type": "image", "data": "aGk=", "mimeType": "image/png" }])
        );
        assert_eq!(taken["queue"]["items"], json!([]));
        assert_eq!(taken["queue"]["paused"], false);
        let taken_again = run!(
            "take-again",
            "conversation.queue.take",
            json!({ "conversationId": manifest.id, "itemId": "held" }),
        )
        .unwrap_err();
        assert_eq!(taken_again.code(), "NOT_FOUND");

        // Read positions: the add above marked the conversation read up to
        // where it stood, and its queue events came after.
        let last = state
            .conversations
            .get(&manifest.id)
            .await
            .unwrap()
            .last_sequence;
        let mut announcements = state.events.subscribe();
        let read = run!(
            "read",
            "conversation.read",
            json!({ "conversationId": manifest.id, "sequence": last + 10 }),
        )
        .unwrap();
        assert_eq!(read["conversationId"], manifest.id);
        assert_eq!(read["readSequence"], last);
        let stored = state.conversations.get(&manifest.id).await.unwrap();
        assert_eq!(stored.read_sequence, Some(last));
        assert_eq!(serde_json::to_value(&stored).unwrap()["readSequence"], last);
        let mut read_events = || {
            let mut found = Vec::new();
            while let Ok(event) = announcements.try_recv() {
                if event.event_type == "conversation.read" {
                    found.push(event.payload.clone());
                }
            }
            found
        };
        assert_eq!(
            read_events(),
            vec![json!({ "conversationId": manifest.id, "readSequence": last })]
        );
        // Already there: nothing is written or announced.
        run!(
            "read-again",
            "conversation.read",
            json!({ "conversationId": manifest.id }),
        )
        .unwrap();
        assert!(read_events().is_empty());
        let fresh = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::ClaudeCode,
                root.join("workspaces").join("project"),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(fresh.read_sequence, None);
        let first = run!(
            "read-fresh",
            "conversation.read",
            json!({ "conversationId": fresh.id }),
        )
        .unwrap();
        assert_eq!(first["readSequence"], fresh.last_sequence);
        assert_eq!(
            read_events(),
            vec![json!({ "conversationId": fresh.id, "readSequence": fresh.last_sequence })]
        );
        let unknown = run!(
            "read-unknown",
            "conversation.read",
            json!({ "conversationId": Uuid::new_v4().to_string() }),
        )
        .unwrap_err();
        assert_eq!(unknown.code(), "NOT_FOUND");

        let at = (jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1)).to_rfc3339();
        let scheduled = run!(
            "schedule",
            "conversation.schedule",
            json!({ "conversationId": manifest.id, "at": at }),
        )
        .unwrap();
        assert_eq!(scheduled["conversationId"], manifest.id);
        assert_eq!(scheduled["queue"]["paused"], true);
        assert_eq!(scheduled["queue"]["pauseReason"], "scheduled");
        assert!(scheduled["schedule"]["at"].is_string());
        assert!(scheduled["schedule"].get("interrupted").is_none());
        let stored = state.conversations.get(&manifest.id).await.unwrap();
        assert_eq!(
            serde_json::to_value(&stored).unwrap()["schedule"],
            scheduled["schedule"]
        );
        let refused = run!(
            "prompt-scheduled",
            "conversation.prompt",
            json!({ "conversationId": manifest.id, "text": "now" }),
        )
        .unwrap_err();
        assert_eq!(refused.code(), "INVALID_REQUEST");
        let past = run!(
            "schedule-past",
            "conversation.schedule",
            json!({ "conversationId": manifest.id, "at": "2020-01-01T00:00:00Z" }),
        )
        .unwrap_err();
        assert_eq!(past.code(), "INVALID_REQUEST");
        let cancelled = run!(
            "unschedule",
            "conversation.schedule",
            json!({ "conversationId": manifest.id, "at": null }),
        )
        .unwrap();
        assert_eq!(cancelled["schedule"], Value::Null);
        assert_eq!(cancelled["queue"]["paused"], false);
        let stored = state.conversations.get(&manifest.id).await.unwrap();
        assert!(serde_json::to_value(&stored)
            .unwrap()
            .get("schedule")
            .is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_subscribe_beyond_limit_is_rejected() {
        let root = std::env::temp_dir().join(format!("todex-v2-sublimit-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let store = ConversationStore::new(state.config.data_dir.clone())
            .await
            .unwrap();
        let hub = ConversationEventHub::default();
        state.conversations =
            ConversationSupervisor::new(state.config.clone(), store.clone(), hub.clone());
        state.conversation_hub = hub.clone();
        let manifest = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Codex,
                workspace,
                Some("Limit fixture".to_owned()),
                None,
            )
            .await
            .unwrap();

        let (outgoing, _events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();
        subscriptions
            .active
            .lock()
            .await
            .extend((0..MAX_WS_SUBSCRIPTIONS).map(|index| format!("occupied-{index}")));
        let error = start_subscription(
            &state,
            &outgoing,
            &mut subscriptions,
            "local",
            &V2Command {
                id: "over-limit".to_owned(),
                command_type: "conversation.subscribe".to_owned(),
                payload: json!({ "conversationId": manifest.id }),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), "INVALID_REQUEST");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn recursive_workspace_entries_match_nested_paths() {
        let root = make_temp_workspace("recursive-match");
        fs::create_dir_all(root.join("src/server")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("src/server/routes.rs"), "").unwrap();
        fs::write(root.join("docs/routes.md"), "").unwrap();
        fs::write(root.join("README.md"), "").unwrap();

        let entries = list_workspace_entries(
            std::slice::from_ref(&root),
            &root,
            Path::new("routes"),
            false,
            20,
        )
        .await
        .unwrap();
        let paths = entry_paths(&entries);

        assert_eq!(paths, vec!["docs/routes.md", "src/server/routes.rs"]);

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_entries_do_not_follow_symlinks_out_of_the_root() {
        let base = fs::canonicalize(make_temp_workspace("entries-symlink")).unwrap();
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(outside.join("secret")).unwrap();
        fs::write(outside.join("secret/key.pem"), "").unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        std::os::unix::fs::symlink(root.join("src"), root.join("inside")).unwrap();
        let roots = [root.clone()];

        for query in ["escape", "escape/secret"] {
            let entries = list_workspace_entries(&roots, &root, Path::new(query), true, 20)
                .await
                .unwrap();
            assert!(entries.is_empty(), "{query}: {:?}", entry_paths(&entries));
        }
        let entries = list_workspace_entries(&roots, &root, Path::new("key"), false, 20)
            .await
            .unwrap();
        assert!(entries.is_empty(), "{:?}", entry_paths(&entries));
        // A symlink that stays inside the root still lists.
        let entries = list_workspace_entries(&roots, &root, Path::new("inside"), true, 20)
            .await
            .unwrap();
        assert_eq!(entry_paths(&entries), vec!["inside/lib.rs"]);
        // A cwd that itself resolves outside the roots lists nothing.
        let entries =
            list_workspace_entries(&roots, &root.join("escape"), Path::new(""), false, 20)
                .await
                .unwrap();
        assert!(entries.is_empty());

        let _ = fs::remove_dir_all(base);
    }

    #[tokio::test]
    async fn recursive_workspace_entries_hide_hidden_paths_until_requested() {
        let root = make_temp_workspace("hidden-match");
        fs::create_dir_all(root.join(".config")).unwrap();
        fs::write(root.join(".config/settings.json"), "").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/settings.json"), "").unwrap();

        let visible = list_workspace_entries(
            std::slice::from_ref(&root),
            &root,
            Path::new("settings"),
            false,
            20,
        )
        .await
        .unwrap();
        assert_eq!(entry_paths(&visible), vec!["src/settings.json"]);

        let hidden = list_workspace_entries(
            std::slice::from_ref(&root),
            &root,
            Path::new(".config"),
            false,
            20,
        )
        .await
        .unwrap();
        assert_eq!(
            entry_paths(&hidden),
            vec![".config/", ".config/settings.json"]
        );

        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn scratch_workspace_conversations_get_their_own_folder() {
        let root = std::env::temp_dir().join(format!("todex-v2-scratch-{}", Uuid::new_v4()));
        let workspace_root = root.join("projects");
        let project = workspace_root.join("app");
        fs::create_dir_all(&project).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root.clone()],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());
        let scratch_root = fs::canonicalize(root.join("data").join("workspace")).unwrap();

        let version = app
            .clone()
            .oneshot(signed_request(&device, "GET", "/v2/version", ""))
            .await
            .unwrap();
        let version_json: Value =
            serde_json::from_slice(&to_bytes(version.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(
            version_json["workspace_roots"],
            json!([workspace_root.display().to_string()])
        );
        // No mappings configured: the field is omitted.
        assert!(version_json.get("pathMappings").is_none());
        assert_eq!(version_json["deployment"], "host");
        assert_eq!(
            version_json["scratch_workspace_root"],
            root.join("data").join("workspace").display().to_string()
        );

        let mut folders = Vec::new();
        for _ in 0..2 {
            let create = app
                .clone()
                .oneshot(signed_request(
                    &device,
                    "POST",
                    "/v2/conversations",
                    &json!({ "provider": "codex", "scratchWorkspace": true }).to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(create.status(), StatusCode::OK);
            let created: ConversationManifest =
                serde_json::from_slice(&to_bytes(create.into_body(), 1024 * 1024).await.unwrap())
                    .unwrap();
            assert!(created.scratch_workspace);
            assert_eq!(created.workspace, scratch_root.join(&created.id));
            assert!(created.workspace.is_dir());
            folders.push(created.workspace);
        }
        assert_ne!(folders[0], folders[1]);

        for body in [
            json!({ "provider": "codex", "scratchWorkspace": true, "workspace": project }),
            json!({ "provider": "codex" }),
        ] {
            let rejected = app
                .clone()
                .oneshot(signed_request(
                    &device,
                    "POST",
                    "/v2/conversations",
                    &body.to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        }

        let regular = state
            .conversations
            .create_owned("local", ProviderKind::Codex, project.clone(), None, None)
            .await
            .unwrap();
        assert!(!regular.scratch_workspace);

        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn multiple_workspace_roots_accept_workspaces_under_any_root() {
        let root = std::env::temp_dir().join(format!("todex-v2-multi-root-{}", Uuid::new_v4()));
        let primary = root.join("primary");
        let secondary = root.join("secondary");
        let extra = root.join("extra");
        let workspace_a = primary.join("app-a");
        let workspace_b = secondary.join("app-b");
        let outside = root.join("outside").join("app");
        fs::create_dir_all(&workspace_a).unwrap();
        fs::create_dir_all(&workspace_b).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![primary.clone(), secondary.clone(), extra.clone()],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state);

        let version = app
            .clone()
            .oneshot(signed_request(&device, "GET", "/v2/version", ""))
            .await
            .unwrap();
        assert_eq!(version.status(), StatusCode::OK);
        let version_json: Value =
            serde_json::from_slice(&to_bytes(version.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(
            version_json["workspace_root"],
            primary.display().to_string()
        );
        assert_eq!(
            version_json["workspace_roots"],
            json!([
                primary.display().to_string(),
                secondary.display().to_string(),
                extra.display().to_string(),
            ])
        );

        let workspace_entry = |name: &str, path: &Path| {
            json!({
                "id": format!("client-{name}"),
                "name": name,
                "path": path.display().to_string(),
                "sessionId": "session",
                "tenantId": "local",
                "threadId": "",
                "model": "gpt-5",
                "reasoningEffort": null,
                "approvalPolicy": "on-request",
                "sandboxMode": "workspace-write",
                "serviceTier": null,
                "localAdapterState": "idle",
                "createdAt": 1,
                "updatedAt": 1
            })
        };
        let payload = json!({
            "workspaces": [
                workspace_entry("a", &workspace_a),
                workspace_entry("b", &workspace_b),
                workspace_entry("outside", &outside),
            ]
        })
        .to_string();
        let response = app
            .clone()
            .oneshot(signed_request(&device, "PUT", "/v2/workspaces", &payload))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(body["workspaces"].as_array().unwrap().len(), 2);
        assert_eq!(body["rejected"].as_array().unwrap().len(), 1);
        assert_eq!(body["rejected"][0]["name"], "outside");
        assert_eq!(body["rejected"][0]["code"], "WORKSPACE_PATH_OUTSIDE_ROOT");

        let directories_uri = format!("/v2/workspace/directories?path={}", secondary.display());
        let directories = app
            .clone()
            .oneshot(signed_request(&device, "GET", &directories_uri, ""))
            .await
            .unwrap();
        assert_eq!(directories.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &to_bytes(directories.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let canonical_secondary = fs::canonicalize(&secondary).unwrap();
        let canonical_primary = fs::canonicalize(&primary).unwrap();
        let canonical_extra = fs::canonicalize(&extra).unwrap();
        assert_eq!(body["root"], canonical_secondary.display().to_string());
        assert_eq!(body["current"], canonical_secondary.display().to_string());
        assert_eq!(body["parent"], Value::Null);
        assert_eq!(
            body["roots"],
            json!([
                canonical_primary.display().to_string(),
                canonical_secondary.display().to_string(),
                canonical_extra.display().to_string(),
            ])
        );
        let names: Vec<&str> = body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .collect();
        assert_eq!(names, vec!["app-b"]);

        let directories = app
            .clone()
            .oneshot(signed_request(
                &device,
                "GET",
                "/v2/workspace/directories",
                "",
            ))
            .await
            .unwrap();
        assert_eq!(directories.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &to_bytes(directories.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["current"], canonical_primary.display().to_string());

        let create_directory = |parent: &Path, name: &str| {
            let payload =
                json!({ "parent": parent.display().to_string(), "name": name }).to_string();
            signed_request(&device, "POST", "/v2/workspace/directories", &payload)
        };
        let created = app
            .clone()
            .oneshot(create_directory(&secondary, " new-app "))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(created.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        let new_app = canonical_secondary.join("new-app");
        assert!(new_app.is_dir());
        assert_eq!(body["current"], new_app.display().to_string());
        assert_eq!(body["root"], canonical_secondary.display().to_string());
        assert_eq!(body["parent"], canonical_secondary.display().to_string());

        for (parent, name, status) in [
            (&secondary, "new-app", StatusCode::CONFLICT),
            (&secondary, "..", StatusCode::BAD_REQUEST),
            (&secondary, "a/b", StatusCode::BAD_REQUEST),
            (&secondary, "  ", StatusCode::BAD_REQUEST),
            (&outside, "escape", StatusCode::FORBIDDEN),
        ] {
            let response = app
                .clone()
                .oneshot(create_directory(parent, name))
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{name:?} under {parent:?}");
        }
        assert!(!outside.join("escape").exists());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn new_directory_name_must_be_one_component() {
        assert_eq!(validate_new_directory_name(" demo ").unwrap(), "demo");
        // Hidden folders stay allowed (listings skip them).
        for name in [".hidden", "a.b", "日本語", "café"] {
            assert_eq!(validate_new_directory_name(name).unwrap(), name);
        }
        for name in ["", "  ", ".", "..", " .. "] {
            assert!(validate_new_directory_name(name).is_err(), "{name:?}");
        }
        // Separators, drive prefixes and Windows wildcards, everywhere.
        for name in [
            "a/b",
            "a\\b",
            "C:evil",
            "D:x",
            "a:b",
            "a*b",
            "a?b",
            "a\"b",
            "a<b",
            "a>b",
            "a|b",
            "/abs",
            "\\\\server\\share",
        ] {
            assert!(validate_new_directory_name(name).is_err(), "{name:?}");
        }
        // Control and invisible formatting characters.
        for name in [
            "a\nb",
            "a\tb",
            "a\u{0}b",
            "a\u{7f}b",
            "a\u{85}b",
            "a\u{202E}b",
            "a\u{202A}b",
            "a\u{2066}b",
            "a\u{2069}b",
            "a\u{200B}b",
            "a\u{200D}b",
            "a\u{200F}b",
            "\u{FEFF}a",
            "a\u{AD}b",
            "a\u{E0041}b",
        ] {
            assert!(validate_new_directory_name(name).is_err(), "{name:?}");
        }
        // 255 bytes after trimming, counted in bytes, not characters.
        assert!(validate_new_directory_name(&"x".repeat(255)).is_ok());
        assert!(validate_new_directory_name(&format!("  {}  ", "x".repeat(255))).is_ok());
        assert!(validate_new_directory_name(&"x".repeat(256)).is_err());
        assert!(validate_new_directory_name(&"€".repeat(85)).is_ok());
        assert!(validate_new_directory_name(&"€".repeat(86)).is_err());
    }

    #[test]
    fn windows_reserved_names_include_extensions_and_superscripts() {
        for name in [
            "CON",
            "con",
            "Prn",
            "aux",
            "NUL",
            "nul.txt",
            "NUL.tar.gz",
            "COM1",
            "com9",
            "LPT1",
            "lpt9",
            "COM¹",
            "LPT³",
            "con .txt",
        ] {
            assert!(is_windows_reserved_name(name), "{name:?}");
        }
        for name in [
            "CONSOLE", "nulls", "COM0", "COM10", "LPT", "com", "xCON", "a.CON", "COM⁴",
        ] {
            assert!(!is_windows_reserved_name(name), "{name:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn new_directory_name_rejects_windows_only_names() {
        for name in ["C:evil", "D:x", "CON", "nul.txt", "foo.", "foo.."] {
            assert!(validate_new_directory_name(name).is_err(), "{name:?}");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn new_directory_name_keeps_names_only_windows_refuses() {
        for name in ["CON", "nul.txt", "foo."] {
            assert_eq!(validate_new_directory_name(name).unwrap(), name);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn create_workspace_directory_is_atomic_and_never_follows_a_symlink() {
        let root = std::env::temp_dir().join(format!("todex-v2-mkdir-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state);
        let parent = fs::canonicalize(root.join("workspaces/project")).unwrap();
        let create = |name: &str| {
            let payload =
                json!({ "parent": parent.display().to_string(), "name": name }).to_string();
            app.clone().oneshot(signed_request(
                &device,
                "POST",
                "/v2/workspace/directories",
                &payload,
            ))
        };

        // Two requests for one name race: exactly one creates it.
        let (first, second) = tokio::join!(create("race"), create("race"));
        let mut statuses = [first.unwrap().status(), second.unwrap().status()];
        statuses.sort();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
        assert!(parent.join("race").is_dir());

        // A dangling symlink at the name is an existing entry, not a path to
        // create through.
        #[cfg(unix)]
        {
            let target = root.join("outside-target");
            std::os::unix::fs::symlink(&target, parent.join("link")).unwrap();
            let response = create("link").await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert!(!target.exists());
            assert!(fs::symlink_metadata(parent.join("link"))
                .unwrap()
                .file_type()
                .is_symlink());
        }
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn create_workspace_directory_answers_every_failure_with_the_error_envelope() {
        let root = std::env::temp_dir().join(format!("todex-v2-mkdir-errors-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state);
        let project = fs::canonicalize(root.join("workspaces/project")).unwrap();
        let parent = project.display().to_string();
        let uri = "/v2/workspace/directories";
        async fn check(response: axum::response::Response, status: StatusCode, code: &str) {
            assert_eq!(response.status(), status);
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await.unwrap())
                    .unwrap();
            assert_eq!(body["code"], code, "{body}");
            assert!(body["message"].is_string(), "{body}");
        }

        // Malformed bodies.
        for body in [
            json!({ "parent": parent }).to_string(),
            json!({ "parent": parent, "name": 1 }).to_string(),
            json!({ "parent": parent, "name": "x", "extra": true }).to_string(),
            "{".to_owned(),
        ] {
            let response = app
                .clone()
                .oneshot(signed_request(&device, "POST", uri, &body))
                .await
                .unwrap();
            check(response, StatusCode::BAD_REQUEST, "INVALID_REQUEST").await;
        }
        let body = json!({ "parent": parent, "name": "typed" }).to_string();
        for content_type in [Some("text/plain"), None] {
            let mut request = Request::builder().method("POST").uri(uri);
            if let Some(content_type) = content_type {
                request = request.header("content-type", content_type);
            }
            let request = resign(&device, request.body(Body::from(body.clone())).unwrap()).await;
            let response = app.clone().oneshot(request).await.unwrap();
            check(response, StatusCode::BAD_REQUEST, "INVALID_REQUEST").await;
        }
        assert!(!project.join("typed").exists());

        let create = |parent: &Path, name: &str| {
            let payload =
                json!({ "parent": parent.display().to_string(), "name": name }).to_string();
            app.clone()
                .oneshot(signed_request(&device, "POST", uri, &payload))
        };
        // A parent that is missing, or is a file.
        let response = create(&project.join("missing"), "x").await.unwrap();
        check(response, StatusCode::NOT_FOUND, "WORKSPACE_PATH_NOT_FOUND").await;
        fs::write(project.join("file"), "").unwrap();
        let response = create(&project.join("file"), "x").await.unwrap();
        check(response, StatusCode::BAD_REQUEST, "INVALID_REQUEST").await;

        // A parent the daemon may not write to (root ignores the mode).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = project.join("locked");
            fs::create_dir(&locked).unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
            if fs::create_dir(locked.join("probe")).is_err() {
                let response = create(&locked, "x").await.unwrap();
                check(response, StatusCode::FORBIDDEN, "UNAUTHORIZED").await;
                assert!(!locked.join("x").exists());
            }
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn create_directory_errors_map_to_api_errors() {
        use std::io::{Error, ErrorKind};
        let target = Path::new("/w/x");
        for (error, code) in [
            (Error::from(ErrorKind::AlreadyExists), "CONFLICT"),
            (Error::from(ErrorKind::PermissionDenied), "UNAUTHORIZED"),
            (Error::from(ErrorKind::NotFound), "WORKSPACE_PATH_NOT_FOUND"),
            (Error::from(ErrorKind::InvalidFilename), "INVALID_REQUEST"),
            (Error::from(ErrorKind::StorageFull), "STORAGE_LOW"),
            (Error::from(ErrorKind::Other), "IO_ERROR"),
        ] {
            assert_eq!(create_directory_error(error, "x", target).code(), code);
        }
        // What the OS reports for a name or path that is too long.
        #[cfg(unix)]
        assert_eq!(
            create_directory_error(Error::from_raw_os_error(libc::ENAMETOOLONG), "x", target)
                .code(),
            "INVALID_REQUEST"
        );
    }

    #[tokio::test]
    async fn workspace_directories_lists_only_directories_under_root() {
        let root = make_temp_workspace("directory-browser");
        fs::create_dir_all(root.join("app")).unwrap();
        fs::create_dir_all(root.join("backend")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::write(root.join("README.md"), "").unwrap();

        let entries = list_workspace_directories(
            &canonical_workspace_roots(std::slice::from_ref(&root)),
            &root,
            20,
        )
        .await
        .unwrap();
        let paths = entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();

        assert_eq!(paths, vec!["app", "backend"]);
        assert!(entries
            .iter()
            .all(|entry| entry.kind == WorkspaceEntryKind::Directory));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn workspace_directories_skip_symlink_escape() {
        let root = make_temp_workspace("directory-browser-symlink");
        let outside = make_temp_workspace("directory-browser-outside");
        fs::create_dir_all(root.join("safe")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();

        let entries = list_workspace_directories(
            &canonical_workspace_roots(std::slice::from_ref(&root)),
            &root,
            20,
        )
        .await
        .unwrap();
        let names = entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();

        assert_eq!(names, vec!["safe"]);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[tokio::test]
    async fn v2_http_resources_cover_version_workspaces_files_and_browser_guards() {
        let root = std::env::temp_dir().join(format!("todex-v2-http-res-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::write(workspace.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(workspace.join("README.md"), "# readme").unwrap();
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "nope").unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state);

        // `/v2/version` mirrors the unauthenticated daemon self-check contract.
        let version = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v2/version")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(version.status(), StatusCode::OK);
        let version_body = to_bytes(version.into_body(), 1024 * 1024).await.unwrap();
        let version_json: serde_json::Value = serde_json::from_slice(&version_body).unwrap();
        assert_eq!(version_json["name"], "todex-agentd");
        assert_eq!(
            version_json["historyEncryption"],
            HISTORY_ENCRYPTION_VERSION
        );
        // A host daemon says so to anyone.
        assert_eq!(version_json["deployment"], "host");
        // Paths are only for authenticated callers.
        for field in [
            "data_dir",
            "workspace_root",
            "workspace_roots",
            "pathMappings",
        ] {
            assert!(version_json.get(field).is_none(), "{field} leaked");
        }

        // Workspace endpoints require a paired device signature.
        let unauthenticated = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v2/workspaces")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

        let workspace_payload = json!({
            "workspaces": [{
                "id": "client-generated",
                "name": "project",
                "path": workspace.display().to_string(),
                "sessionId": "session-project",
                "tenantId": "local",
                "threadId": "",
                "model": "gpt-5",
                "reasoningEffort": null,
                "approvalPolicy": "on-request",
                "sandboxMode": "workspace-write",
                "serviceTier": null,
                "localAdapterState": "idle",
                "createdAt": 1,
                "updatedAt": 1
            }]
        })
        .to_string();
        let replaced = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("PUT")
                        .uri("/v2/workspaces")
                        .header("content-type", "application/json")
                        .body(Body::from(workspace_payload.clone()))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(replaced.status(), StatusCode::OK);
        let replaced_body = to_bytes(replaced.into_body(), 1024 * 1024).await.unwrap();
        let replaced_json: Value = serde_json::from_slice(&replaced_body).unwrap();
        let workspace_id = replaced_json["workspaces"][0]["id"].as_str().unwrap();

        // Workspaces carry no trust state any more.
        let trust = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .uri(format!("/v2/workspaces/{workspace_id}/trust"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(trust.status(), StatusCode::NOT_FOUND);

        let entries = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .uri(format!(
                            "/v2/workspace/entries?cwd={}&query=main",
                            workspace.display()
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(entries.status(), StatusCode::OK);
        let entries_body = to_bytes(entries.into_body(), 1024 * 1024).await.unwrap();
        let entries_json: serde_json::Value = serde_json::from_slice(&entries_body).unwrap();
        assert_eq!(entries_json["entries"][0]["path"], "src/main.rs");

        let directories = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .uri(format!(
                            "/v2/workspace/directories?path={}",
                            workspace.display()
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(directories.status(), StatusCode::OK);

        let file = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .uri(format!(
                            "/v2/workspace/file?path={}",
                            workspace.join("README.md").display()
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(file.status(), StatusCode::OK);
        let file_body = to_bytes(file.into_body(), 1024 * 1024).await.unwrap();
        let file_json: serde_json::Value = serde_json::from_slice(&file_body).unwrap();
        assert_eq!(file_json["mimeType"], "text/markdown");
        assert_eq!(file_json["text"], "# readme");
        assert!(file_json.get("dataUrl").is_none());

        for (name, text) in [
            ("notes.txt", "plain notes"),
            ("Sources/App.swift", "struct App {}"),
            ("script.rb", "puts 'hi'"),
        ] {
            let path = workspace.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, text).unwrap();
            let response = app
                .clone()
                .oneshot(
                    resign(
                        &device,
                        Request::builder()
                            .uri(format!("/v2/workspace/file?path={}", path.display()))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await,
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["mimeType"], "text/plain");
            assert_eq!(value["text"], text);
        }

        let preview_request = |path: &Path, authenticated: bool| {
            let uri = format!("/v2/workspace/file?path={}", path.display());
            if authenticated {
                signed_request(&device, "GET", &uri, "")
            } else {
                Request::builder().uri(uri).body(Body::empty()).unwrap()
            }
        };
        for (name, mime, bytes) in [
            ("preview.png", "image/png", b"\x89PNG\r\n\x1a\n".as_slice()),
            (
                "preview.svg",
                "image/svg+xml",
                b"<svg xmlns='http://www.w3.org/2000/svg'/>".as_slice(),
            ),
        ] {
            let path = workspace.join(name);
            fs::write(&path, bytes).unwrap();
            let response = app
                .clone()
                .oneshot(preview_request(&path, true))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["mimeType"], mime);
            assert_eq!(
                value["dataUrl"],
                format!("data:{mime};base64,{}", BASE64_STANDARD.encode(bytes))
            );
            assert!(value["text"].is_null());
            let unauthorized = app
                .clone()
                .oneshot(preview_request(&path, false))
                .await
                .unwrap();
            assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        }
        let outside_image = outside.join("preview.png");
        fs::write(&outside_image, b"image").unwrap();
        let escaped_image = app
            .clone()
            .oneshot(preview_request(&outside_image, true))
            .await
            .unwrap();
        assert_eq!(escaped_image.status(), StatusCode::FORBIDDEN);
        let large_image = workspace.join("large-preview.png");
        fs::File::create(&large_image)
            .unwrap()
            .set_len(8 * 1024 * 1024 + 1)
            .unwrap();
        let oversized_image = app
            .clone()
            .oneshot(preview_request(&large_image, true))
            .await
            .unwrap();
        assert_eq!(oversized_image.status(), StatusCode::BAD_REQUEST);
        let large_text = workspace.join("large-preview.md");
        fs::File::create(&large_text)
            .unwrap()
            .set_len(1024 * 1024 + 1)
            .unwrap();
        let oversized_text = app
            .clone()
            .oneshot(preview_request(&large_text, true))
            .await
            .unwrap();
        assert_eq!(oversized_text.status(), StatusCode::BAD_REQUEST);

        // Source files whose extension is not in the MIME whitelist still
        // preview as text, while non-UTF-8 payloads stay unpreviewable.
        let brewfile = workspace.join("Brewfile");
        fs::write(&brewfile, "brew \"ripgrep\"\n").unwrap();
        let brewfile_response = app
            .clone()
            .oneshot(preview_request(&brewfile, true))
            .await
            .unwrap();
        assert_eq!(brewfile_response.status(), StatusCode::OK);
        let brewfile_body = to_bytes(brewfile_response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let brewfile_json: serde_json::Value = serde_json::from_slice(&brewfile_body).unwrap();
        assert_eq!(brewfile_json["mimeType"], "application/octet-stream");
        assert_eq!(brewfile_json["text"], "brew \"ripgrep\"\n");
        let binary = workspace.join("preview.bin");
        fs::write(&binary, [0x00u8, 0x9f, 0x92, 0x96, 0xff]).unwrap();
        let binary_response = app
            .clone()
            .oneshot(preview_request(&binary, true))
            .await
            .unwrap();
        assert_eq!(binary_response.status(), StatusCode::OK);
        let binary_body = to_bytes(binary_response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let binary_json: serde_json::Value = serde_json::from_slice(&binary_body).unwrap();
        assert!(binary_json["text"].is_null());

        let save_request = |path: &Path, text: &str, expected: &str, authenticated: bool| {
            let body = json!({
                "path": path, "text": text, "expectedText": expected,
            })
            .to_string();
            if authenticated {
                signed_request(&device, "PUT", "/v2/workspace/file", &body)
            } else {
                Request::builder()
                    .method("PUT")
                    .uri("/v2/workspace/file")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap()
            }
        };
        let readme = workspace.join("README.md");
        let unauthorized = app
            .clone()
            .oneshot(save_request(&readme, "new", "# readme", false))
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(fs::read_to_string(&readme).unwrap(), "# readme");

        let outside_file = outside.join("secret.txt");
        let escaped_save = app
            .clone()
            .oneshot(save_request(&outside_file, "changed", "nope", true))
            .await
            .unwrap();
        assert_eq!(escaped_save.status(), StatusCode::FORBIDDEN);
        assert_eq!(fs::read_to_string(&outside_file).unwrap(), "nope");
        #[cfg(unix)]
        {
            let link = workspace.join("escape.md");
            std::os::unix::fs::symlink(&outside_file, &link).unwrap();
            let escaped_link = app
                .clone()
                .oneshot(save_request(&link, "changed", "nope", true))
                .await
                .unwrap();
            assert_eq!(escaped_link.status(), StatusCode::FORBIDDEN);
        }
        let missing_save = app
            .clone()
            .oneshot(save_request(&workspace.join("new.md"), "new", "", true))
            .await
            .unwrap();
        assert_eq!(missing_save.status(), StatusCode::NOT_FOUND);
        assert!(!workspace.join("new.md").exists());

        let saved = app
            .clone()
            .oneshot(save_request(&readme, "# edited 中文", "# readme", true))
            .await
            .unwrap();
        assert_eq!(saved.status(), StatusCode::OK);
        let saved_body = to_bytes(saved.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&saved_body).unwrap(),
            json!({ "saved": true })
        );
        assert_eq!(fs::read_to_string(&readme).unwrap(), "# edited 中文");
        let stale = app
            .clone()
            .oneshot(save_request(&readme, "stale", "# readme", true))
            .await
            .unwrap();
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        assert_eq!(fs::read_to_string(&readme).unwrap(), "# edited 中文");

        let (first, second) = tokio::join!(
            app.clone()
                .oneshot(save_request(&readme, "first", "# edited 中文", true)),
            app.clone()
                .oneshot(save_request(&readme, "second", "# edited 中文", true)),
        );
        let statuses = [first.unwrap().status(), second.unwrap().status()];
        assert!(statuses.contains(&StatusCode::OK));
        assert!(statuses.contains(&StatusCode::CONFLICT));
        assert!(["first", "second"].contains(&fs::read_to_string(&readme).unwrap().as_str()));

        let invalid = workspace.join("invalid.md");
        fs::write(&invalid, [0xff]).unwrap();
        let invalid_save = app
            .clone()
            .oneshot(save_request(&invalid, "valid", "�", true))
            .await
            .unwrap();
        assert_eq!(invalid_save.status(), StatusCode::BAD_REQUEST);
        assert_eq!(fs::read(&invalid).unwrap(), [0xff]);
        let binary = workspace.join("image.png");
        fs::write(&binary, "binary").unwrap();
        let binary_save = app
            .clone()
            .oneshot(save_request(&binary, "text", "binary", true))
            .await
            .unwrap();
        assert_eq!(binary_save.status(), StatusCode::BAD_REQUEST);

        let large = "x".repeat(MAX_WORKSPACE_TEXT_BYTES + 1);
        let too_large = app
            .clone()
            .oneshot(save_request(&readme, &large, "first", true))
            .await
            .unwrap();
        assert_eq!(too_large.status(), StatusCode::BAD_REQUEST);
        fs::write(&invalid, &large).unwrap();
        let large_existing = app
            .clone()
            .oneshot(save_request(&invalid, "small", "", true))
            .await
            .unwrap();
        assert_eq!(large_existing.status(), StatusCode::BAD_REQUEST);
        // Escaped JSON with two full-size strings must survive the body limit.
        let boundary = "\n".repeat(MAX_WORKSPACE_TEXT_BYTES);
        fs::write(&invalid, &boundary).unwrap();
        let boundary_save = app
            .clone()
            .oneshot(save_request(&invalid, &boundary, &boundary, true))
            .await
            .unwrap();
        assert_eq!(boundary_save.status(), StatusCode::OK);

        let escaped = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .uri(format!(
                            "/v2/workspace/file?path={}",
                            outside.join("secret.txt").display()
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(escaped.status(), StatusCode::FORBIDDEN);

        let missing = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .uri(format!(
                            "/v2/workspace/file?path={}",
                            workspace.join("missing.rs").display()
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let browser_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let browser_address = browser_listener.local_addr().unwrap();
        let browser_server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let (mut stream, _) = browser_listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            let body = b"<h1>loopback</h1>";
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
        });
        let fetched_browser = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("POST")
                        .uri("/v2/browser/fetch")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({ "url": format!("http://{browser_address}/") }).to_string(),
                        ))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        browser_server.await.unwrap();
        assert_eq!(fetched_browser.status(), StatusCode::OK);
        let browser_body = to_bytes(fetched_browser.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let browser_json: serde_json::Value = serde_json::from_slice(&browser_body).unwrap();
        assert_eq!(browser_json["status"], 200);
        assert_eq!(browser_json["contentType"], "text/html; charset=utf-8");
        assert_eq!(browser_json["body"], "<h1>loopback</h1>");

        let redirect_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_address = redirect_listener.local_addr().unwrap();
        let redirect_server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let (mut stream, _) = redirect_listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: https://example.com/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let blocked_redirect = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("POST")
                        .uri("/v2/browser/fetch")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({ "url": format!("http://{redirect_address}/") }).to_string(),
                        ))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        redirect_server.await.unwrap();
        assert_eq!(blocked_redirect.status(), StatusCode::SERVICE_UNAVAILABLE);

        let blocked_browser = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("POST")
                        .uri("/v2/browser/fetch")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({ "url": "http://169.254.169.254/latest/meta-data" }).to_string(),
                        ))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(blocked_browser.status(), StatusCode::BAD_REQUEST);

        let _ = fs::remove_dir_all(root);
    }

    /// A loopback upstream for `/v2/browser/proxy`: one request per
    /// connection, answered by path. `/echo` returns the raw request it
    /// received with two `Set-Cookie` headers; `/redirect` a 302; anything
    /// else a 404.
    async fn spawn_proxy_upstream() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    let head_end = loop {
                        let read = stream.read(&mut buffer).await.unwrap();
                        if read == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..read]);
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            break end + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&request[..head_end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .map(|value| value.trim().parse::<usize>().unwrap())
                        .unwrap_or(0);
                    while request.len() < head_end + length {
                        let read = stream.read(&mut buffer).await.unwrap();
                        assert_ne!(read, 0, "request body ended early");
                        request.extend_from_slice(&buffer[..read]);
                    }
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let response = if path.starts_with("/echo") {
                        let mut response = format!(
                            "HTTP/1.1 201 Created\r\nContent-Type: text/plain\r\nContent-Encoding: identity\r\nSet-Cookie: a=1; Path=/\r\nSet-Cookie: b=2; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            request.len()
                        )
                        .into_bytes();
                        response.extend_from_slice(&request);
                        response
                    } else if path.starts_with("/redirect") {
                        b"HTTP/1.1 302 Found\r\nLocation: /echo\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                    } else {
                        b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\nmissing".to_vec()
                    };
                    stream.write_all(&response).await.unwrap();
                    let _ = stream.shutdown().await;
                });
            }
        });
        (address, server)
    }

    fn proxied_headers(response: &axum::response::Response) -> Vec<(String, String)> {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let encoded = response
            .headers()
            .get("x-todex-proxy-headers")
            .expect("x-todex-proxy-headers")
            .to_str()
            .unwrap();
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).unwrap()).unwrap()
    }

    fn proxied_status(response: &axum::response::Response) -> &str {
        response
            .headers()
            .get("x-todex-proxy-status")
            .expect("x-todex-proxy-status")
            .to_str()
            .unwrap()
    }

    async fn error_code(response: axum::response::Response) -> (StatusCode, Value) {
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn v2_browser_proxy_forwards_loopback_requests_and_streams_the_answer() {
        let root = std::env::temp_dir().join(format!("todex-v2-browser-proxy-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state);
        let (upstream, server) = spawn_proxy_upstream().await;
        let proxy = |payload: Value| {
            signed_request(&device, "POST", "/v2/browser/proxy", &payload.to_string())
        };

        // GET: page headers pass through, connection/host/TodeX headers do
        // not, and repeated response headers stay separate pairs.
        let response = app
            .clone()
            .oneshot(proxy(json!({
                "method": "GET",
                "url": format!("http://{upstream}/echo?t=1"),
                "headers": [
                    ["cookie", "session=abc"],
                    ["accept", "*/*"],
                    ["if-none-match", "\"v1\""],
                    ["origin", format!("http://{upstream}")],
                    ["host", "evil.example"],
                    ["connection", "x-secret"],
                    ["x-todex-device-id", "spoofed"],
                    ["content-length", "99"],
                ],
            })))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(proxied_status(&response), "201");
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
        let headers = proxied_headers(&response);
        let set_cookies: Vec<&str> = headers
            .iter()
            .filter(|(name, _)| name == "set-cookie")
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(set_cookies, ["a=1; Path=/", "b=2; Path=/"]);
        assert!(headers
            .iter()
            .any(|(name, value)| name == "content-encoding" && value == "identity"));
        assert!(!headers.iter().any(|(name, _)| name == "connection"));
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let echoed = String::from_utf8_lossy(&body).to_ascii_lowercase();
        assert!(echoed.starts_with("get /echo?t=1 http/1.1\r\n"), "{echoed}");
        assert!(echoed.contains("\r\ncookie: session=abc\r\n"), "{echoed}");
        assert!(echoed.contains("\r\nif-none-match: \"v1\"\r\n"), "{echoed}");
        assert!(
            echoed.contains(&format!("\r\nhost: {upstream}\r\n")),
            "{echoed}"
        );
        assert!(!echoed.contains("evil.example"), "{echoed}");
        assert!(!echoed.contains("x-secret"), "{echoed}");
        assert!(!echoed.contains("x-todex"), "{echoed}");
        assert!(!echoed.contains("content-length"), "{echoed}");

        // POST: the base64 body arrives byte for byte.
        let payload: Vec<u8> = (0..=255_u8).cycle().take(70_000).collect();
        let response = app
            .clone()
            .oneshot(proxy(json!({
                "method": "POST",
                "url": format!("http://{upstream}/echo"),
                "headers": [["content-type", "application/octet-stream"]],
                "body": BASE64_STANDARD.encode(&payload),
            })))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(proxied_status(&response), "201");
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert!(body.starts_with(b"POST /echo HTTP/1.1\r\n"));
        assert!(body.ends_with(&payload));
        let head =
            String::from_utf8_lossy(&body[..body.len() - payload.len()]).to_ascii_lowercase();
        assert!(head.contains("\r\ncontent-length: 70000\r\n"), "{head}");

        // 3xx comes back as-is for the preview browser to follow.
        let response = app
            .clone()
            .oneshot(proxy(
                json!({ "method": "GET", "url": format!("http://{upstream}/redirect") }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(proxied_status(&response), "302");
        assert!(proxied_headers(&response)
            .iter()
            .any(|(name, value)| name == "location" && value == "/echo"));

        // Upstream errors are answers too: wrapper 200, real status inside.
        let response = app
            .clone()
            .oneshot(proxy(
                json!({ "method": "GET", "url": format!("http://{upstream}/nope") }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(proxied_status(&response), "404");
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"missing");

        // Only loopback targets.
        let (status, error) = error_code(
            app.clone()
                .oneshot(proxy(
                    json!({ "method": "GET", "url": "http://169.254.169.254/latest/meta-data" }),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["code"], "INVALID_REQUEST");

        // Invalid methods are refused.
        for method in ["GE T", "", "CONNECT"] {
            let (status, error) = error_code(
                app.clone()
                    .oneshot(proxy(
                        json!({ "method": method, "url": format!("http://{upstream}/echo") }),
                    ))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method:?}");
            assert_eq!(error["code"], "INVALID_REQUEST");
        }

        // A closed port is a distinct, named failure.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_address = closed.local_addr().unwrap();
        drop(closed);
        let (status, error) = error_code(
            app.clone()
                .oneshot(proxy(
                    json!({ "method": "GET", "url": format!("http://{closed_address}/") }),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(error["code"], "BROWSER_TARGET_UNREACHABLE");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains(&closed_address.to_string()),
            "{error}"
        );

        // Without a device signature nothing is forwarded.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v2/browser/proxy")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "method": "GET", "url": format!("http://{upstream}/echo") })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        server.abort();
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn workspace_sync_skips_missing_paths_and_reports_them() {
        let root = std::env::temp_dir().join(format!("todex-v2-ws-reject-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let missing = workspace_root.join("gone");
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state);

        let workspace_entry = |name: &str, path: &Path| {
            json!({
                "id": format!("client-{name}"),
                "name": name,
                "path": path.display().to_string(),
                "sessionId": "session",
                "tenantId": "local",
                "threadId": "",
                "model": "gpt-5",
                "reasoningEffort": null,
                "approvalPolicy": "on-request",
                "sandboxMode": "workspace-write",
                "serviceTier": null,
                "localAdapterState": "idle",
                "createdAt": 1,
                "updatedAt": 1
            })
        };
        let partial_payload = json!({
            "workspaces": [
                workspace_entry("project", &workspace),
                workspace_entry("gone", &missing),
            ]
        })
        .to_string();
        let partial = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("PUT")
                        .uri("/v2/workspaces")
                        .header("content-type", "application/json")
                        .body(Body::from(partial_payload))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(partial.status(), StatusCode::OK);
        let partial_body = to_bytes(partial.into_body(), 1024 * 1024).await.unwrap();
        let partial_json: Value = serde_json::from_slice(&partial_body).unwrap();
        assert_eq!(partial_json["workspaces"].as_array().unwrap().len(), 1);
        assert_eq!(partial_json["rejected"].as_array().unwrap().len(), 1);
        assert_eq!(partial_json["rejected"][0]["name"], "gone");
        assert_eq!(
            partial_json["rejected"][0]["code"],
            "WORKSPACE_PATH_NOT_FOUND"
        );

        let all_bad_payload = json!({
            "workspaces": [workspace_entry("gone", &missing)]
        })
        .to_string();
        let all_bad = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("PUT")
                        .uri("/v2/workspaces")
                        .header("content-type", "application/json")
                        .body(Body::from(all_bad_payload))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(all_bad.status(), StatusCode::OK);
        let all_bad_body = to_bytes(all_bad.into_body(), 1024 * 1024).await.unwrap();
        let all_bad_json: Value = serde_json::from_slice(&all_bad_body).unwrap();
        assert_eq!(all_bad_json["workspaces"].as_array().unwrap().len(), 1);
        assert_eq!(all_bad_json["rejected"].as_array().unwrap().len(), 1);
        assert_eq!(all_bad_json["rejected"][0]["name"], "gone");

        // A stored record whose directory disappears later must not break
        // syncs: it is reported under `rejected` instead of failing the PUT.
        let stored_id = partial_json["workspaces"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        fs::remove_dir_all(&workspace).unwrap();
        let other = root.join("workspaces").join("other");
        fs::create_dir_all(&other).unwrap();
        let stale_payload = json!({ "workspaces": [workspace_entry("other", &other)] }).to_string();
        let stale = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("PUT")
                        .uri("/v2/workspaces")
                        .header("content-type", "application/json")
                        .body(Body::from(stale_payload))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(stale.status(), StatusCode::OK);
        let stale_body = to_bytes(stale.into_body(), 1024 * 1024).await.unwrap();
        let stale_json: Value = serde_json::from_slice(&stale_body).unwrap();
        assert_eq!(stale_json["workspaces"].as_array().unwrap().len(), 1);
        assert!(stale_json["rejected"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == stored_id && item["code"] == "WORKSPACE_PATH_NOT_FOUND"));

        // GET reports the stale record the same way.
        let list = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("GET")
                        .uri("/v2/workspaces")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(list.status(), StatusCode::OK);
        let list_body = to_bytes(list.into_body(), 1024 * 1024).await.unwrap();
        let list_json: Value = serde_json::from_slice(&list_body).unwrap();
        assert_eq!(list_json["workspaces"].as_array().unwrap().len(), 1);
        assert!(list_json["rejected"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == stored_id));

        // DELETE must still succeed for a workspace whose path is gone so
        // clients can drop it for good instead of resurrecting it on sync.
        let deleted = app
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("DELETE")
                        .uri(format!("/v2/workspaces/{stored_id}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::OK);
        let deleted_body = to_bytes(deleted.into_body(), 1024 * 1024).await.unwrap();
        let deleted_json: Value = serde_json::from_slice(&deleted_body).unwrap();
        assert_eq!(deleted_json["deleted"], true);

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_http_api_scans_runs_fixed_actions_and_enforces_root_boundary() {
        let root = std::env::temp_dir().join(format!("todex-v2-git-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        let outside = root.join("outside");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let app = crate::server::loopback_test_router(state.clone());
        let device = enroll(&root.join("data"));

        let scan = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .uri(format!(
                            "/v2/git/scan?workspacePath={}",
                            workspace.display()
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(scan.status(), StatusCode::OK);
        let scan_body = to_bytes(scan.into_body(), 2 * 1024 * 1024).await.unwrap();
        let scan_json: serde_json::Value = serde_json::from_slice(&scan_body).unwrap();
        assert_eq!(scan_json["repositories"][0]["initialEligible"], true);
        assert_eq!(scan_json["repositories"][0]["branch"], "UNINITIALIZED");

        let init_status = StdCommand::new("git")
            .args(["-C", workspace.to_str().unwrap(), "init"])
            .status()
            .unwrap();
        assert!(init_status.success());
        fs::write(workspace.join("README.md"), "hello\n").unwrap();
        // Configure identity locally so the test does not depend on a user's
        // global Git configuration.
        for (key, value) in [
            ("user.email", "todex-test@example.invalid"),
            ("user.name", "TodeX Test"),
        ] {
            let status = StdCommand::new("git")
                .args(["-C", workspace.to_str().unwrap(), "config", key, value])
                .status()
                .unwrap();
            assert!(status.success());
        }

        let initial = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("POST")
                        .uri("/v2/git/run")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({
                                "workspacePath": workspace,
                                "action": "initial",
                                "message": "Initial API commit",
                                "includeUnstaged": true
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(initial.status(), StatusCode::OK);
        let initial_body = to_bytes(initial.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let initial_json: serde_json::Value = serde_json::from_slice(&initial_body).unwrap();
        assert_eq!(initial_json["action"], "initial");
        assert!(initial_json["repositoryPath"]
            .as_str()
            .unwrap()
            .ends_with("/project"));

        fs::write(workspace.join("README.md"), "changed\n").unwrap();
        let marker = outside.join("injected");
        #[cfg(unix)]
        let hook_marker = {
            use std::os::unix::fs::PermissionsExt;
            let hook_marker = outside.join("hook-ran");
            let hook = workspace.join(".git/hooks/pre-commit");
            fs::write(
                &hook,
                format!("#!/bin/sh\ntouch \"{}\"\n", hook_marker.display()),
            )
            .unwrap();
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
            hook_marker
        };
        let malicious_message = format!("$(touch {})", marker.display());
        let commit = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("POST")
                        .uri("/v2/git/run")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({
                                "workspacePath": workspace,
                                "action": "commit",
                                "message": malicious_message,
                                "includeUnstaged": true
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(commit.status(), StatusCode::OK);
        assert!(
            !marker.exists(),
            "commit message must never be interpreted by a shell"
        );
        #[cfg(unix)]
        assert!(!hook_marker.exists(), "repository hooks must be disabled");

        let nested = workspace.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let nested_target = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("POST")
                        .uri("/v2/git/run")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({ "workspacePath": nested, "action": "push" }).to_string(),
                        ))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(nested_target.status(), StatusCode::BAD_REQUEST);

        let linked_workspace = state.config.primary_workspace_root().join("linked");
        let external_git_dir = outside.join("linked.git");
        let linked_status = StdCommand::new("git")
            .args([
                "init",
                "--separate-git-dir",
                external_git_dir.to_str().unwrap(),
                linked_workspace.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(linked_status.success());
        let external_metadata = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("POST")
                        .uri("/v2/git/run")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({ "workspacePath": linked_workspace, "action": "push" })
                                .to_string(),
                        ))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(external_metadata.status(), StatusCode::FORBIDDEN);

        fs::write(workspace.join("README.md"), "partial push\n").unwrap();
        let partial = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("POST")
                        .uri("/v2/git/run")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({
                                "workspacePath": workspace,
                                "action": "commit-push",
                                "message": "Commit before expected push failure",
                                "includeUnstaged": true
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(partial.status(), StatusCode::BAD_GATEWAY);
        let partial_body = to_bytes(partial.into_body(), 1024 * 1024).await.unwrap();
        let partial_json: serde_json::Value = serde_json::from_slice(&partial_body).unwrap();
        assert_eq!(partial_json["code"], "GIT_PARTIAL_SUCCESS");

        let escaped = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("POST")
                        .uri("/v2/git/run")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({
                                "workspacePath": outside,
                                "action": "push"
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(escaped.status(), StatusCode::FORBIDDEN);

        let invalid_action = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .method("POST")
                        .uri("/v2/git/run")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({
                                "workspacePath": workspace,
                                "action": "reset --hard"
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(invalid_action.status(), StatusCode::BAD_REQUEST);
        let invalid_body = to_bytes(invalid_action.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let invalid_json: serde_json::Value = serde_json::from_slice(&invalid_body).unwrap();
        assert_eq!(invalid_json["code"], "INVALID_REQUEST");

        let audit = fs::read_to_string(state.config.data_dir.join("audit/audit.jsonl")).unwrap();
        assert!(audit.contains("git.audit"));
        assert!(audit.contains("commit"));
        assert!(audit.contains("partial"));
        // Read-only Git endpoints (here: scan) are not audited.
        assert!(!audit.contains("\"action\":\"scan\""));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v1_routes_are_retired_and_return_404() {
        let root = std::env::temp_dir().join(format!("todex-v1-404-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        fs::create_dir_all(&workspace_root).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: false,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let app = crate::server::loopback_test_router(state);

        for (method, path) in [
            ("GET", "/v1/version"),
            ("GET", "/v1/workspaces"),
            ("PUT", "/v1/workspaces"),
            ("GET", "/v1/workspace/entries"),
            ("GET", "/v1/workspace/directories"),
            ("GET", "/v1/workspace/file"),
            ("POST", "/v1/browser/fetch"),
            ("GET", "/v1/ws"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{method} {path} must stay retired"
            );
        }

        let _ = fs::remove_dir_all(root);
    }

    fn entry_paths(entries: &[WorkspaceEntry]) -> Vec<String> {
        entries.iter().map(|entry| entry.path.clone()).collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v2_ws_accepts_signed_query_and_dispatches_legacy_and_resume_commands() {
        let root = std::env::temp_dir().join(format!("todex-v2-ws-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                // Exercises the legacy gateway plane.
                legacy_codex_gateway: true,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();

        // Seed a gateway session with two events; only the event after the
        // client cursor should come back via session.resume.
        for index in 1..=2u64 {
            state
                .codex_gateway
                .append_event(
                    "cdxs_resume",
                    crate::codex_gateway::CodexGatewayEvent::new(
                        "codex.thread.started",
                        json!({ "index": index, "threadId": format!("thread-{index}") }),
                    ),
                )
                .await
                .unwrap();
        }

        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Missing device signature is rejected at handshake.
        assert!(
            tokio_tungstenite::connect_async(format!("ws://{addr}/v2/ws"))
                .await
                .is_err()
        );

        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/v2/ws?{}",
            device.sign_query("/v2/ws")
        ))
        .await
        .expect("connect with signed query");

        // v2-native command: server.ping result envelope.
        ws.send(WsMessage::Text(
            json!({ "id": "ping-1", "type": "server.ping", "payload": {} })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let ping = wait_for_ws_message(&mut ws, |message| {
            message["id"] == "ping-1" && message["type"] == "server.result"
        })
        .await;
        assert_eq!(ping["payload"]["pong"], true);

        // Legacy plane: codex.local.status still flows through the scoped
        // legacy dispatcher and answers as a plain ServerEvent.
        ws.send(WsMessage::Text(
            json!({
                "id": "status-1",
                "type": "codex.local.status",
                "payload": { "codexSessionId": "cdxs_probe", "tenantId": "local" }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let status = wait_for_ws_message(&mut ws, |message| {
            message["type"] == "codex.control.status"
                && message["payload"]["data"]["requestId"] == "status-1"
        })
        .await;
        assert_eq!(status["payload"]["data"]["codexSessionId"], "cdxs_probe");

        // session.resume replaces the transport hello: scope + replay after
        // the client cursor, answered by a v2 result envelope.
        ws.send(WsMessage::Text(
            json!({
                "id": "resume-1",
                "type": "session.resume",
                "payload": { "sessionCursors": { "cdxs_resume": 1 } }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let replayed = wait_for_ws_message(&mut ws, |message| {
            message["type"] == "codex.thread.started" && message["payload"]["cursor"] == 2
        })
        .await;
        assert_eq!(replayed["payload"]["codex_session_id"], "cdxs_resume");
        let result = wait_for_ws_message(&mut ws, |message| {
            message["id"] == "resume-1" && message["type"] == "server.result"
        })
        .await;
        assert_eq!(result["payload"]["resumed"], json!(["cdxs_resume"]));

        let _ = ws.close(None).await;
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v2_ws_auth_matrix_covers_anonymous_and_device_signed_queries() {
        let root = std::env::temp_dir().join(format!("todex-v2-ws-auth-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        fs::create_dir_all(&workspace_root).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let base = Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: false,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        };

        // Token-less deployments keep the historical local trust model: the
        // handshake succeeds under the synthetic `local` principal.
        let state = AppState::new_for_tests(base.clone()).await.unwrap();
        let app = crate::server::loopback_test_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/v2/ws"))
            .await
            .expect("anonymous connect allowed without configured token");
        ws.send(WsMessage::Text(
            json!({ "id": "ping-open", "type": "server.ping", "payload": {} })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let pong = wait_for_ws_message(&mut ws, |message| {
            message["id"] == "ping-open" && message["type"] == "server.result"
        })
        .await;
        assert_eq!(pong["payload"]["pong"], true);
        let _ = ws.close(None).await;

        // Device-secured deployments: unsigned or wrongly signed handshakes
        // fail, and a correctly signed query (browser/Electron path) succeeds.
        let mut secured = base;
        secured.security.enable_auth = true;
        let secured_data_dir = secured.data_dir.clone();
        let state = AppState::new_for_tests(secured).await.unwrap();
        let device = enroll(&secured_data_dir);
        let other = TestDevice::new(23);
        let app = crate::server::loopback_test_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        // Unknown device id.
        assert!(tokio_tungstenite::connect_async(format!(
            "ws://{addr}/v2/ws?{}",
            other.sign_query("/v2/ws")
        ))
        .await
        .is_err());
        // Legacy bearer query tokens are gone entirely.
        assert!(tokio_tungstenite::connect_async(format!(
            "ws://{addr}/v2/ws?access_token=whatever"
        ))
        .await
        .is_err());
        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/v2/ws?{}",
            device.sign_query("/v2/ws")
        ))
        .await
        .expect("signed query should authenticate");
        ws.send(WsMessage::Text(
            json!({ "id": "ping-secured", "type": "server.ping", "payload": {} })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let pong = wait_for_ws_message(&mut ws, |message| {
            message["id"] == "ping-secured" && message["type"] == "server.result"
        })
        .await;
        assert_eq!(pong["payload"]["pong"], true);
        let _ = ws.close(None).await;
        let _ = fs::remove_dir_all(root);
    }

    /// Dispatches a subscribe the way the read loop does. The subscription
    /// task answers it, so the ack is collected from the outgoing queue with
    /// the backfill frames queued before it.
    async fn subscribe_and_collect(
        state: &AppState,
        outgoing: &mpsc::Sender<Outbound>,
        events: &mut mpsc::Receiver<Outbound>,
        subscriptions: &mut WsSubscriptions,
        id: &str,
        payload: Value,
    ) -> (Vec<Value>, Value) {
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        let command = V2Command {
            id: id.to_owned(),
            command_type: "conversation.subscribe".to_owned(),
            payload,
        };
        if let Some(response) = dispatch_command(
            state,
            outgoing,
            subscriptions,
            &event_scope,
            "local",
            "local",
            command,
        )
        .await
        {
            return (Vec::new(), response);
        }
        let mut frames = Vec::new();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .expect("subscribe response timeout")
                .expect("outgoing queue open")
                .into_value();
            if frame["id"] == id {
                return (frames, frame);
            }
            frames.push(frame);
        }
    }

    /// App state whose supervisor publishes through a hub the test controls,
    /// plus one conversation owned by `local`.
    async fn subscription_fixture(
        name: &str,
    ) -> (
        PathBuf,
        AppState,
        ConversationStore,
        ConversationEventHub,
        ConversationManifest,
    ) {
        let root = std::env::temp_dir().join(format!("todex-v2-{name}-{}", Uuid::new_v4()));
        let workspace_root = root.join("workspaces");
        let workspace = workspace_root.join("project");
        fs::create_dir_all(&workspace).unwrap();
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut state = AppState::new_for_tests(Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: executable.clone(),
                claude_bin: executable.clone(),
                pi_bin: executable.clone(),
                grok_bin: executable,
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        })
        .await
        .unwrap();
        let store = ConversationStore::new(state.config.data_dir.clone())
            .await
            .unwrap();
        let hub = ConversationEventHub::default();
        state.conversations =
            ConversationSupervisor::new(state.config.clone(), store.clone(), hub.clone());
        state.conversation_hub = hub.clone();
        let manifest = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Codex,
                workspace,
                Some(format!("{name} fixture")),
                None,
            )
            .await
            .unwrap();
        (root, state, store, hub, manifest)
    }

    /// A client that loads only the journal's tail learns which dialogs still
    /// wait below it (with their requests' sequences) and where the newest
    /// goal update is, on a first subscribe and on an already-active one.
    #[tokio::test]
    async fn v2_subscribe_reports_pending_permissions_and_the_goal() {
        let (root, state, store, _hub, manifest) = subscription_fixture("control-state").await;
        let append = |event_type: &'static str, payload: Value| {
            let store = store.clone();
            let id = manifest.id.clone();
            async move {
                store
                    .append(&id, event_type, payload)
                    .await
                    .unwrap()
                    .sequence
            }
        };
        append(
            "permission.requested",
            json!({ "permissionId": "p1", "turnId": "t1" }),
        )
        .await;
        let waiting = append(
            "permission.requested",
            json!({ "permissionId": "p2", "turnId": "t1", "scope": "session", "lifetime": "call" }),
        )
        .await;
        append(
            "permission.resolved",
            json!({ "permissionId": "p1", "outcome": "allow_once" }),
        )
        .await;
        append(
            "goal.updated",
            json!({ "provider": "codex", "goal": { "objective": "ship" } }),
        )
        .await;
        let goal = append("goal.updated", json!({ "provider": "codex", "goal": null })).await;
        for index in 0..5 {
            append("fixture.event", json!({ "index": index })).await;
        }

        let (outgoing, mut events) = mpsc::channel(64);
        let mut subscriptions = WsSubscriptions::declared();
        let payload =
            json!({ "conversationId": manifest.id, "afterSequence": goal + 5, "backfillLimit": 0 });
        let (_, ack) = subscribe_and_collect(
            &state,
            &outgoing,
            &mut events,
            &mut subscriptions,
            "first",
            payload.clone(),
        )
        .await;
        let expected = json!([{ "permissionId": "p2", "sequence": waiting, "scope": "session", "answerable": false }]);
        assert_eq!(ack["payload"]["pendingPermissions"], expected);
        assert_eq!(ack["payload"]["goalSequence"], goal);

        let (_, again) = subscribe_and_collect(
            &state,
            &outgoing,
            &mut events,
            &mut subscriptions,
            "again",
            payload,
        )
        .await;
        assert_eq!(again["payload"]["alreadySubscribed"], true);
        assert_eq!(again["payload"]["pendingPermissions"], expected);
        assert_eq!(again["payload"]["goalSequence"], goal);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_subscribe_backfill_does_not_block_later_commands() {
        let (root, state, store, hub, manifest) = subscription_fixture("backfill-bg").await;
        for index in 0..20 {
            store
                .append(&manifest.id, "fixture.event", json!({ "index": index }))
                .await
                .unwrap();
        }
        // A one-slot queue nobody drains yet: the backfill stalls on its
        // second frame, like a slow peer behind a large journal.
        let (outgoing, mut events) = mpsc::channel(1);
        let mut subscriptions = WsSubscriptions::declared();
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        let command = |id: &str, command_type: &str, payload: Value| V2Command {
            id: id.to_owned(),
            command_type: command_type.to_owned(),
            payload,
        };
        let subscribe_payload = json!({ "conversationId": manifest.id, "limit": 1 });

        let deferred = tokio::time::timeout(
            Duration::from_secs(1),
            dispatch_command(
                &state,
                &outgoing,
                &mut subscriptions,
                &event_scope,
                "local",
                "local",
                command("sub-1", "conversation.subscribe", subscribe_payload.clone()),
            ),
        )
        .await
        .expect("subscribe must return before its backfill finishes");
        assert!(deferred.is_none(), "the subscription task sends the ack");

        let pong = tokio::time::timeout(
            Duration::from_secs(1),
            dispatch_command(
                &state,
                &outgoing,
                &mut subscriptions,
                &event_scope,
                "local",
                "local",
                command("ping-1", "server.ping", json!({})),
            ),
        )
        .await
        .expect("ping must not wait behind the backfill")
        .expect("ping is answered inline");
        assert_eq!(pong["id"], "ping-1");
        assert_eq!(pong["payload"]["pong"], true);

        // The slot is reserved before the backfill, so a quick duplicate is
        // deduplicated instead of starting a second backfill.
        let duplicate = dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            command("sub-2", "conversation.subscribe", subscribe_payload),
        )
        .await
        .expect("duplicate subscribe is answered inline");
        assert_eq!(duplicate["payload"]["alreadySubscribed"], true);
        assert_eq!(subscriptions.tasks.len(), 1);
        assert!(!subscriptions.tasks[&manifest.id]
            .answered
            .load(std::sync::atomic::Ordering::Acquire));

        // Backfill frames, then the ack with the request id, then live.
        let mut frames = Vec::new();
        let ack = loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap()
                .into_value();
            if frame["id"] == "sub-1" {
                break frame;
            }
            frames.push(frame);
        };
        let sequences = frames
            .iter()
            .map(|frame| {
                assert_eq!(frame["delivery"], "replay");
                frame["payload"]["sequence"].as_u64().unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(sequences, (1..=21).collect::<Vec<_>>());
        assert_eq!(ack["type"], "server.result");
        assert_eq!(
            ack["payload"],
            json!({
                "conversationId": manifest.id,
                "subscribed": true,
                "nextSequence": 21,
                "hasMore": false,
                "lastSequence": 21,
                "pendingPermissions": [],
            })
        );
        let live = store
            .append(&manifest.id, "fixture.live", json!({}))
            .await
            .unwrap();
        hub.publish(live);
        let received = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap()
            .into_value();
        assert_eq!(received["delivery"], "live");
        assert_eq!(received["payload"]["sequence"], 22);

        // Connection teardown aborts the task, which reclaims the channel.
        assert!(hub.has_channel(&manifest.id));
        subscriptions.abort_all();
        tokio::time::timeout(Duration::from_secs(1), async {
            while hub.has_channel(&manifest.id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("an aborted subscription reclaims its channel");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_unsubscribe_during_backfill_answers_the_pending_subscribe() {
        let (root, state, _store, hub, manifest) = subscription_fixture("unsub-bg").await;
        let (outgoing, mut events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        // Occupy every backfill slot so the subscription stays mid-backfill.
        let _permits = subscriptions
            .backfill_permits
            .clone()
            .acquire_many_owned(MAX_WS_CONCURRENT_BACKFILLS as u32)
            .await
            .unwrap();
        let deferred = dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            V2Command {
                id: "sub".to_owned(),
                command_type: "conversation.subscribe".to_owned(),
                payload: json!({ "conversationId": manifest.id }),
            },
        )
        .await;
        assert!(deferred.is_none());

        let unsubscribed = dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            V2Command {
                id: "unsub".to_owned(),
                command_type: "conversation.unsubscribe".to_owned(),
                payload: json!({ "conversationId": manifest.id }),
            },
        )
        .await
        .unwrap();
        assert_eq!(unsubscribed["payload"]["unsubscribed"], true);
        assert!(subscriptions.active.lock().await.is_empty());
        assert!(subscriptions.tasks.is_empty());
        assert!(!hub.has_channel(&manifest.id));

        // The cancelled subscribe is answered exactly once, as a result.
        let cancelled = events
            .try_recv()
            .expect("pending subscribe is answered")
            .into_value();
        assert_eq!(cancelled["id"], "sub");
        assert_eq!(cancelled["type"], "server.result");
        assert_eq!(cancelled["payload"]["subscribed"], false);
        assert_eq!(cancelled["payload"]["cancelled"], true);
        assert!(events.try_recv().is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_lagged_subscription_sends_a_scoped_lag_frame_and_replays() {
        let (root, state, store, hub, manifest) = subscription_fixture("lagged").await;
        // A one-slot queue parks the task on its first live frame while the
        // hub overruns the subscription's broadcast ring.
        let (outgoing, mut events) = mpsc::channel(1);
        let mut subscriptions = WsSubscriptions::declared();
        let (_, ack) = subscribe_and_collect(
            &state,
            &outgoing,
            &mut events,
            &mut subscriptions,
            "sub",
            json!({ "conversationId": manifest.id }),
        )
        .await;
        assert_eq!(ack["type"], "server.result");
        let published = 300;
        for index in 0..published {
            let event = store
                .append(&manifest.id, "fixture.live", json!({ "index": index }))
                .await
                .unwrap();
            hub.publish(event);
        }
        let last_sequence = 1 + published;

        let mut lag_frame = None;
        let mut delivered = Vec::new();
        while delivered.last() != Some(&last_sequence) {
            let frame = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .expect("lagged subscription keeps delivering")
                .unwrap()
                .into_value();
            if frame["type"] == "server.error" {
                lag_frame = Some(frame);
                continue;
            }
            delivered.push(frame["payload"]["sequence"].as_u64().unwrap());
        }
        let lag_frame = lag_frame.expect("lag is reported");
        assert!(lag_frame.get("id").is_none());
        assert_eq!(lag_frame["payload"]["code"], "EVENT_STREAM_LAGGED");
        assert_eq!(lag_frame["payload"]["conversationId"], json!(manifest.id));
        assert!(lag_frame["payload"]["message"]
            .as_str()
            .unwrap()
            .contains("stream lagged"));
        assert_eq!(delivered, (2..=last_sequence).collect::<Vec<_>>());
        subscriptions.abort_all();
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_failed_backfill_frees_the_slot_before_reporting() {
        let (root, state, store, hub, manifest) = subscription_fixture("backfill-fail").await;
        // A full one-slot queue holds the failure frame back until drained.
        let (outgoing, mut events) = mpsc::channel(1);
        let mut subscriptions = WsSubscriptions::declared();
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        let subscribe = || V2Command {
            id: "sub".to_owned(),
            command_type: "conversation.subscribe".to_owned(),
            payload: json!({ "conversationId": manifest.id }),
        };
        let permits = subscriptions
            .backfill_permits
            .clone()
            .acquire_many_owned(MAX_WS_CONCURRENT_BACKFILLS as u32)
            .await
            .unwrap();
        let deferred = dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            subscribe(),
        )
        .await;
        assert!(deferred.is_none());
        // The conversation disappears before its backfill starts.
        store.delete(&manifest.id).await.unwrap();
        outgoing
            .send(json!({ "type": "filler" }).into())
            .await
            .unwrap();
        drop(permits);

        // The slot is free before the failure can reach the client.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !subscriptions.active.lock().await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a failed subscription releases its slot before reporting");
        assert_eq!(events.recv().await.unwrap().into_value()["type"], "filler");
        let failure = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap()
            .into_value();
        assert_eq!(failure["id"], "sub");
        assert_eq!(failure["type"], "server.error");
        let retry = dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            subscribe(),
        )
        .await
        .expect("retry is answered inline");
        assert_eq!(retry["type"], "server.error");
        assert!(retry["payload"].get("alreadySubscribed").is_none());
        assert!(!hub.has_channel(&manifest.id));
        let _ = fs::remove_dir_all(root);
    }

    /// An authenticated state with no real providers, for socket tests.
    async fn auth_test_state(root: &Path) -> AppState {
        AppState::new_for_tests(auth_test_config(root))
            .await
            .unwrap()
    }

    /// [`auth_test_state`] without any history recipient, for the key
    /// scenarios that register their own and count epochs. The daemon
    /// cannot create a conversation without a recipient, so `count`
    /// (empty) conversations are written beforehand by a keyless store.
    async fn keyless_auth_test_state(root: &Path, count: usize) -> (AppState, Vec<String>) {
        let config = auth_test_config(root);
        let store = ConversationStore::new(config.data_dir.clone())
            .await
            .unwrap();
        let workspace = fs::canonicalize(root.join("workspaces").join("project")).unwrap();
        let mut ids = Vec::new();
        for _ in 0..count {
            let manifest = store
                .create(ConversationManifest::new(
                    ProviderKind::ClaudeCode,
                    workspace.clone(),
                    None,
                    None,
                ))
                .await
                .unwrap();
            ids.push(manifest.id);
        }
        drop(store);
        (AppState::new(config).await.unwrap(), ids)
    }

    fn auth_test_config(root: &Path) -> Config {
        let workspace_root = root.join("workspaces");
        fs::create_dir_all(workspace_root.join("project")).unwrap();
        // Conversations are created with Claude Code, which must resolve to
        // an executable; the tests never spawn it.
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: "codex".to_owned(),
                claude_bin: executable,
                pi_bin: "pi".to_owned(),
                grok_bin: "grok".to_owned(),
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        }
    }

    async fn anonymous_test_state(root: &Path) -> AppState {
        let mut state = auth_test_state(root).await;
        Arc::make_mut(&mut state.config).security.enable_auth = false;
        state
    }

    fn local_request(uri: &str, host: Option<&str>, origin: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().uri(uri);
        if let Some(host) = host {
            builder = builder.header("host", host);
        }
        if let Some(origin) = origin {
            builder = builder.header("origin", origin);
        }
        builder.body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn anonymous_access_is_limited_to_loopback_host_and_local_origins() {
        let root = std::env::temp_dir().join(format!("todex-v2-local-origin-{}", Uuid::new_v4()));
        let app = crate::server::loopback_test_router(anonymous_test_state(&root).await);
        let status = |host: Option<&'static str>, origin: Option<&'static str>| {
            let app = app.clone();
            async move {
                app.oneshot(local_request("/v2/workspaces", host, origin))
                    .await
                    .unwrap()
                    .status()
            }
        };

        for (host, origin) in [
            (Some("127.0.0.1:7345"), None),
            (Some("localhost:7345"), Some("http://localhost:5173")),
            (Some("[::1]:7345"), Some("http://[::1]:5173")),
            (Some("127.0.0.1"), Some("https://127.0.0.1")),
            // The desktop app rewrites its `null` / `file://` origins to this.
            (Some("127.0.0.1:7345"), Some("todex-desktop://app")),
        ] {
            assert_eq!(
                status(host, origin).await,
                StatusCode::OK,
                "{host:?} {origin:?}"
            );
        }
        for (host, origin) in [
            // DNS rebinding: the attacker's name resolves to 127.0.0.1.
            (Some("rebind.attacker.example:7345"), None),
            (Some("192.168.1.20:7345"), None),
            (None, None),
            // Cross-site requests from a page the user has open.
            (Some("127.0.0.1:7345"), Some("https://attacker.example")),
            (
                Some("127.0.0.1:7345"),
                Some("http://localhost.attacker.example"),
            ),
            (Some("127.0.0.1:7345"), Some("chrome-extension://abcdef")),
            (Some("127.0.0.1:7345"), Some("not an origin")),
            // Any page can produce `null` from a sandboxed iframe; `file://`
            // pages are not trusted either.
            (Some("127.0.0.1:7345"), Some("null")),
            (Some("127.0.0.1:7345"), Some("file://")),
            (Some("127.0.0.1:7345"), Some("file:///Users/me/evil.html")),
            (Some("127.0.0.1:7345"), Some("todex-desktop://app.attacker")),
            (Some("127.0.0.1:7345"), Some("todex-desktop://evil")),
        ] {
            assert_eq!(
                status(host, origin).await,
                StatusCode::FORBIDDEN,
                "{host:?} {origin:?}"
            );
        }

        // `/v2/version` stays reachable but only local callers see paths.
        let version = |host: &'static str, origin: Option<&'static str>| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(local_request("/v2/version", Some(host), origin))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                serde_json::from_slice::<Value>(
                    &to_bytes(response.into_body(), 1024 * 1024).await.unwrap(),
                )
                .unwrap()
            }
        };
        assert!(version("127.0.0.1:7345", None).await["data_dir"].is_string());
        let foreign = version("rebind.attacker.example:7345", None).await;
        assert_eq!(foreign["name"], "todex-agentd");
        assert!(foreign.get("data_dir").is_none());
        assert!(version("127.0.0.1:7345", Some("https://attacker.example"))
            .await
            .get("workspace_roots")
            .is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn anonymous_websocket_rejects_cross_site_origins() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let root = std::env::temp_dir().join(format!("todex-v2-ws-origin-{}", Uuid::new_v4()));
        let app = crate::server::loopback_test_router(anonymous_test_state(&root).await);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let connect = |origin: &'static str| async move {
            let mut request = format!("ws://{addr}/v2/ws").into_client_request().unwrap();
            request
                .headers_mut()
                .insert("origin", origin.parse().unwrap());
            tokio_tungstenite::connect_async(request).await
        };
        assert!(connect("https://attacker.example").await.is_err());
        assert!(connect("null").await.is_err());
        assert!(connect("file://").await.is_err());
        let (mut ws, _) = connect("todex-desktop://app").await.unwrap();
        let _ = ws.close(None).await;
        let (mut ws, _) = connect("http://localhost:5173").await.unwrap();
        let _ = ws.close(None).await;
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn credentials_are_checked_before_the_body_is_read() {
        let root = std::env::temp_dir().join(format!("todex-v2-auth-body-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state);
        // Reading this body fails, which the middleware would report as
        // INVALID_REQUEST; UNAUTHENTICATED proves it was never polled.
        let unread_body = || {
            Body::from_stream(futures_util::stream::once(async {
                Err::<axum::body::Bytes, std::io::Error>(std::io::Error::other(
                    "body must not be read before the credential check",
                ))
            }))
        };
        let anonymous = Request::post("/v2/git/run")
            .header("content-type", "application/json")
            .body(unread_body())
            .unwrap();
        let response = app.clone().oneshot(anonymous).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let stranger = TestDevice::new(42);
        let mut unknown_device = Request::post("/v2/git/run")
            .header("content-type", "application/json")
            .body(unread_body())
            .unwrap();
        for (name, value) in stranger.sign("POST", "/v2/git/run", b"{}") {
            unknown_device
                .headers_mut()
                .insert(name, value.parse().unwrap());
        }
        let response = app.clone().oneshot(unknown_device).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // A registered device gets past the credential check, so its body is
        // read (and here fails to read).
        let mut registered = Request::post("/v2/git/run")
            .header("content-type", "application/json")
            .body(unread_body())
            .unwrap();
        for (name, value) in device.sign("POST", "/v2/git/run", b"{}") {
            registered
                .headers_mut()
                .insert(name, value.parse().unwrap());
        }
        let response = app.oneshot(registered).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn cancel_accepts_an_optional_turn_id_over_rest_and_websocket() {
        let root = std::env::temp_dir().join(format!("todex-v2-cancel-turn-{}", Uuid::new_v4()));
        let state = anonymous_test_state(&root).await;
        let manifest = state
            .conversations
            .create_for_tests(
                ProviderKind::Codex,
                fs::canonicalize(root.join("workspaces/project")).unwrap(),
            )
            .await
            .unwrap();
        let app = crate::server::loopback_test_router(state.clone());
        let cancel = |body: &'static str, content_type: Option<&'static str>| {
            let app = app.clone();
            let uri = format!("/v2/conversations/{}/cancel", manifest.id);
            async move {
                let mut request = Request::post(uri).header("host", "127.0.0.1:7345");
                if let Some(content_type) = content_type {
                    request = request.header("content-type", content_type);
                }
                let response = app
                    .oneshot(request.body(Body::from(body)).unwrap())
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
                (status, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };

        // No body, JSON content type or not: the reply predates turn ids.
        for content_type in [None, Some("application/json")] {
            let (status, body) = cancel("", content_type).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                body,
                json!({ "conversationId": manifest.id, "accepted": true })
            );
        }
        let (status, body) = cancel("{}", Some("application/json")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.get("cancelled").is_none());
        // A named turn that is not running is a no-op, not an error.
        let (status, body) = cancel(r#"{"turnId":"turn_gone"}"#, Some("application/json")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["cancelled"], false);
        assert_eq!(body["turnId"], "turn_gone");
        assert!(body["activeTurnId"].is_null());
        let (status, _) = cancel("not json", Some("application/json")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (outgoing, _events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        for (command_type, payload, cancelled) in [
            (
                "conversation.stop",
                json!({ "conversationId": manifest.id, "turnId": "turn_gone" }),
                Some(false),
            ),
            (
                "conversation.interrupt",
                json!({ "conversationId": manifest.id }),
                None,
            ),
        ] {
            let result = dispatch_command_inner(
                &state,
                &outgoing,
                &mut subscriptions,
                &event_scope,
                "local",
                "local",
                &V2Command {
                    id: command_type.to_owned(),
                    command_type: command_type.to_owned(),
                    payload,
                },
            )
            .await
            .unwrap();
            assert_eq!(result["accepted"], true);
            assert_eq!(result.get("cancelled").and_then(Value::as_bool), cancelled);
            if cancelled.is_some() {
                assert!(result["activeTurnId"].is_null());
            }
        }
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v2_conversation_warm_answers_over_the_socket_and_http() {
        let root = std::env::temp_dir().join(format!("todex-v2-warm-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = app.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, served).await;
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/v2/ws?{}",
            device.sign_query("/v2/ws")
        ))
        .await
        .unwrap();
        let send = |value: Value| WsMessage::Text(value.to_string().into());

        ws.send(send(json!({ "id": "w0", "type": "conversation.warm", "payload": { "conversationId": "nope" } })))
            .await
            .unwrap();
        assert_eq!(
            wait_for_ws_message(&mut ws, |m| m["id"] == "w0").await["type"],
            "server.error"
        );
        ws.send(send(
            json!({ "id": "w1", "type": "conversation.warm", "payload": {} }),
        ))
        .await
        .unwrap();
        assert_eq!(
            wait_for_ws_message(&mut ws, |m| m["id"] == "w1").await["type"],
            "server.error"
        );

        // The workspace no longer exists: skipped with a reason. Claude
        // Code resolves to the test binary, so the driver is available even
        // where no provider CLI is installed.
        let workspace = std::fs::canonicalize(root.join("workspaces/project")).unwrap();
        let gone = workspace.join("gone");
        fs::create_dir_all(&gone).unwrap();
        let manifest = state
            .conversations
            .create_for_tests(ProviderKind::ClaudeCode, gone.clone())
            .await
            .unwrap();
        fs::remove_dir(&gone).unwrap();
        ws.send(send(json!({ "id": "w2", "type": "conversation.warm", "payload": { "conversationId": manifest.id } })))
            .await
            .unwrap();
        let warmed = wait_for_ws_message(&mut ws, |m| m["id"] == "w2").await;
        assert_eq!(warmed["type"], "server.result", "{warmed}");
        assert_eq!(
            warmed["payload"],
            json!({ "conversationId": manifest.id, "warmed": false, "reason": "workspace_unavailable" })
        );

        let response = app
            .clone()
            .oneshot(signed_request(
                &device,
                "POST",
                &format!("/v2/conversations/{}/warm", manifest.id),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(body, warmed["payload"]);

        let foreign = state
            .conversations
            .create_owned(
                "other-owner",
                ProviderKind::ClaudeCode,
                workspace,
                None,
                None,
            )
            .await
            .unwrap();
        let denied = app
            .clone()
            .oneshot(signed_request(
                &device,
                "POST",
                &format!("/v2/conversations/{}/warm", foreign.id),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn command_lanes_chain_one_lane_and_forget_finished_ones() {
        let mut lanes = CommandLanes::default();
        let a = Some("a".to_owned());
        let mut first = lanes.enqueue(a.clone());
        assert!(first.predecessor.take().is_none());
        let mut second = lanes.enqueue(a.clone());
        let mut other = lanes.enqueue(None);
        assert!(other.predecessor.take().is_none(), "lanes are independent");
        let mut second_waits = second.predecessor.take().expect("same lane waits");
        assert!(second_waits.try_recv().is_err());
        // A finished command, however it ended, releases the next one.
        drop(first);
        assert!(second_waits.await.is_err());
        drop((second, other));
        let _b = lanes.enqueue(Some("b".to_owned()));
        assert_eq!(lanes.lanes.len(), 1, "finished lanes are dropped");

        // Queued and running commands count toward one lane's depth only.
        let mut held = (0..MAX_WS_LANE_DEPTH)
            .map(|_| lanes.enqueue(a.clone()))
            .collect::<Vec<_>>();
        assert!(lanes.is_full(&a));
        assert!(!lanes.is_full(&None) && !lanes.is_full(&Some("b".to_owned())));
        drop(held.remove(0));
        assert!(!lanes.is_full(&a), "a finished command frees its place");
        drop(held);
        assert!(!lanes.is_full(&a));
    }

    #[tokio::test]
    async fn a_lane_answer_stuck_behind_a_full_queue_wakes_the_read_loop() {
        let root = std::env::temp_dir().join(format!("todex-v2-lane-stall-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        // A queue nobody reads, already full.
        let (outgoing, _unread) = mpsc::channel::<Outbound>(1);
        outgoing.send(json!({}).into()).await.unwrap();
        let context = LaneContext {
            state,
            owner_id: "local".to_owned(),
            device_id: "local".to_owned(),
            outgoing: outgoing.downgrade(),
            closed: Arc::default(),
            stalled: Arc::new(tokio::sync::Notify::new()),
            queue_timeout: Duration::from_millis(100),
        };
        let limit = Arc::new(Semaphore::new(1));
        context.spawn(
            limit.clone().try_acquire_owned().unwrap(),
            None,
            V2Command {
                id: "p0".to_owned(),
                command_type: "server.ping".to_owned(),
                payload: json!({}),
            },
            true,
        );
        tokio::time::timeout(Duration::from_secs(5), context.stalled.notified())
            .await
            .expect("a stalled answer must stop the connection");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v2_ws_a_panicking_lane_command_is_answered_and_frees_its_lane() {
        let mut lane = StuckLane::new("lanes-panic", true, None).await;
        lane.release().await;
        lane.send(ws_command(
            "a0",
            "conversation.queue.list",
            json!({ "conversationId": lane.stuck.id, "panicForTests": true }),
        ))
        .await;
        lane.send(lane.command("a1", "conversation.queue.list"))
            .await;
        let seen = ws_answers(&mut lane.ws, |seen| {
            answered(seen, "a0") && answered(seen, "a1")
        })
        .await;
        assert_eq!(seen[0].0, "a0", "{seen:?}");
        assert_eq!(seen[0].1["type"], "server.error", "{seen:?}");
        assert_eq!(seen[0].1["payload"]["code"], "INTERNAL_ERROR", "{seen:?}");
        assert_eq!(seen[1].1["type"], "server.result", "{seen:?}");
    }

    type TestWs = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// Answers in arrival order, keyed by command id, until `until` holds.
    async fn ws_answers(
        ws: &mut TestWs,
        until: impl Fn(&[(String, Value)]) -> bool,
    ) -> Vec<(String, Value)> {
        let mut seen = Vec::new();
        while !until(&seen) {
            let message = wait_for_ws_message(ws, |m| m["id"].is_string()).await;
            seen.push((message["id"].as_str().unwrap().to_owned(), message));
        }
        seen
    }

    fn answered(seen: &[(String, Value)], id: &str) -> bool {
        seen.iter().any(|(seen, _)| seen == id)
    }

    fn ws_command(id: &str, command_type: &str, payload: Value) -> WsMessage {
        WsMessage::Text(
            json!({ "id": id, "type": command_type, "payload": payload })
                .to_string()
                .into(),
        )
    }

    /// A signed `/v2/ws` client on a daemon whose conversation `stuck`
    /// cannot start a turn until [`Self::release`]: the CLI execution gate
    /// is held for writing, so a prompt waits for it. Without
    /// `prompt_succeeds`, the workspace is moved away before the release, so
    /// the waiting prompt then fails.
    struct StuckLane {
        root: PathBuf,
        state: AppState,
        addr: std::net::SocketAddr,
        device: TestDevice,
        ws: TestWs,
        stuck: ConversationManifest,
        prompt_succeeds: bool,
        gate: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
    }

    impl StuckLane {
        async fn new(name: &str, prompt_succeeds: bool, claude_bin: Option<&Path>) -> Self {
            let root = std::env::temp_dir().join(format!("todex-v2-{name}-{}", Uuid::new_v4()));
            let mut config = auth_test_config(&root);
            if let Some(claude_bin) = claude_bin {
                config.agent.claude_bin = claude_bin.display().to_string();
            }
            let state = AppState::new_for_tests(config).await.unwrap();
            let device = enroll(&root.join("data"));
            let app = crate::server::loopback_test_router(state.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let ws = Self::connect(addr, &device).await;
            let workspace = std::fs::canonicalize(root.join("workspaces/project")).unwrap();
            let stuck = state
                .conversations
                .create_for_tests(ProviderKind::ClaudeCode, workspace)
                .await
                .unwrap();
            let gate = state.cli_execution_gate.clone().write_owned().await;
            Self {
                root,
                state,
                addr,
                device,
                ws,
                stuck,
                prompt_succeeds,
                gate: Some(gate),
            }
        }

        async fn connect(addr: std::net::SocketAddr, device: &TestDevice) -> TestWs {
            tokio_tungstenite::connect_async(format!(
                "ws://{addr}/v2/ws?{}",
                device.sign_query("/v2/ws")
            ))
            .await
            .unwrap()
            .0
        }

        /// A command for the stuck conversation.
        fn command(&self, id: &str, command_type: &str) -> WsMessage {
            ws_command(
                id,
                command_type,
                json!({ "conversationId": self.stuck.id, "text": "hello" }),
            )
        }

        async fn send(&mut self, message: WsMessage) {
            self.ws.send(message).await.unwrap();
        }

        async fn release(&mut self) {
            if !self.prompt_succeeds {
                let workspace = &self.stuck.workspace;
                fs::rename(workspace, workspace.with_extension("moved")).unwrap();
            }
            drop(self.gate.take());
        }
    }

    impl Drop for StuckLane {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// The journal's terminal event for `turn_id`, once there is one.
    #[cfg(unix)]
    async fn terminal_turn_event(
        state: &AppState,
        conversation_id: &str,
        turn_id: &str,
    ) -> crate::conversation::ConversationEvent {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let terminal = state
                    .conversations
                    .history_for_tests(conversation_id)
                    .await
                    .into_iter()
                    .find(|event| {
                        event.payload["turnId"] == turn_id
                            && matches!(
                                event.event_type.as_str(),
                                "turn.completed" | "turn.cancelled" | "turn.failed"
                            )
                    });
                if let Some(terminal) = terminal {
                    return terminal;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the turn never ended")
    }

    /// The turn ended because it was cancelled. A cancel that lands while
    /// Claude Code is still in its startup handshake is journalled by the
    /// driver as a failed initialization rather than `turn.cancelled`, and a
    /// session stopped before its queued turn started fails that turn.
    #[cfg(unix)]
    fn assert_ended_by_cancel(terminal: &crate::conversation::ConversationEvent) {
        let cancelled = terminal.event_type == "turn.cancelled"
            || (terminal.event_type == "turn.failed"
                && terminal.payload["message"].as_str().is_some_and(|message| {
                    message.contains("initialization cancelled")
                        || message.contains("session closed before the turn started")
                }));
        assert!(cancelled, "{terminal:?}");
    }

    /// A Claude Code stand-in that starts and never answers, so a turn only
    /// ends when it is cancelled.
    #[cfg(unix)]
    fn silent_claude(root: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(root).unwrap();
        let path = root.join("silent-claude");
        fs::write(&path, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v2_ws_a_stuck_conversation_command_blocks_only_its_own_lane() {
        let mut lane = StuckLane::new("lanes", false, None).await;
        let other = lane
            .state
            .conversations
            .create_for_tests(ProviderKind::ClaudeCode, lane.stuck.workspace.clone())
            .await
            .unwrap();

        // The prompt and the commands queued behind it fill the lane.
        let queued = (0..MAX_WS_LANE_DEPTH)
            .map(|index| format!("a{index}"))
            .collect::<Vec<_>>();
        lane.send(lane.command("a0", "conversation.prompt")).await;
        for id in &queued[1..] {
            lane.send(lane.command(id, "conversation.queue.list")).await;
        }
        // One past the lane's depth is refused at once; other lanes and the
        // read loop keep answering.
        lane.send(lane.command("full", "conversation.queue.list"))
            .await;
        lane.send(ws_command(
            "b0",
            "conversation.queue.list",
            json!({ "conversationId": other.id }),
        ))
        .await;
        lane.send(ws_command("p0", "server.ping", json!({}))).await;
        let early = ws_answers(&mut lane.ws, |seen| {
            ["full", "b0", "p0"].iter().all(|id| answered(seen, id))
        })
        .await;
        assert!(
            !queued.iter().any(|id| answered(&early, id)),
            "the stuck conversation answered early: {early:?}"
        );
        let full = &early.iter().find(|(id, _)| id == "full").unwrap().1;
        assert_eq!(full["type"], "server.error", "{full}");
        assert_eq!(full["payload"]["code"], "RESOURCE_EXHAUSTED", "{full}");
        let other_queue = &early.iter().find(|(id, _)| id == "b0").unwrap().1;
        assert_eq!(other_queue["type"], "server.result", "{other_queue}");

        lane.release().await;
        let rest = ws_answers(&mut lane.ws, |seen| {
            queued.iter().all(|id| answered(seen, id))
        })
        .await;
        let answers = rest
            .iter()
            .filter(|(id, _)| id.starts_with('a'))
            .collect::<Vec<_>>();
        assert_eq!(
            answers.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
            queued,
            "one conversation's commands ran out of order"
        );
        // The prompt waited for the gate and saw the workspace was gone.
        assert_eq!(answers[0].1["type"], "server.error", "{}", answers[0].1);
        for (id, answer) in &answers[1..] {
            assert_eq!(answer["type"], "server.result", "{id}: {answer}");
        }
        // The drained lane has room again.
        lane.send(lane.command("again", "conversation.queue.list"))
            .await;
        let again = wait_for_ws_message(&mut lane.ws, |m| m["id"] == "again").await;
        assert_eq!(again["type"], "server.result", "{again}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v2_ws_queued_lane_commands_do_not_start_after_a_disconnect() {
        let mut lane = StuckLane::new("lanes-closed", false, None).await;
        // A paused queue item, so adding it has an effect but starts nothing.
        let queue_add = |id: &str, conversation_id: &str| {
            ws_command(
                id,
                "conversation.queue.add",
                json!({ "conversationId": conversation_id, "text": "later", "paused": true }),
            )
        };

        lane.send(lane.command("a0", "conversation.prompt")).await;
        for id in ["q1", "q2", "q3"] {
            lane.send(queue_add(id, &lane.stuck.id)).await;
        }
        // Answered after the queue items were queued.
        lane.send(ws_command("p0", "server.ping", json!({}))).await;
        wait_for_ws_message(&mut lane.ws, |m| m["id"] == "p0").await;

        let mut events = lane.state.events.subscribe();
        lane.ws.close(None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while events.recv().await.unwrap().event_type != "server.websocket.disconnected" {}
        })
        .await
        .expect("the daemon never noticed the disconnect");

        // The prompt that had started finishes; the queued adds never start.
        lane.release().await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let workspace = &lane.stuck.workspace;
        fs::rename(workspace.with_extension("moved"), workspace).unwrap();
        let mut ws = StuckLane::connect(lane.addr, &lane.device).await;
        ws.send(lane.command("l0", "conversation.queue.list"))
            .await
            .unwrap();
        let list = wait_for_ws_message(&mut ws, |m| m["id"] == "l0").await;
        assert_eq!(list["payload"]["queue"]["items"], json!([]), "{list}");

        // The same add on a live connection does queue an item.
        ws.send(queue_add("q4", &lane.stuck.id)).await.unwrap();
        let added = wait_for_ws_message(&mut ws, |m| m["id"] == "q4").await;
        assert_eq!(added["payload"]["status"], "queued", "{added}");
        ws.send(lane.command("l1", "conversation.queue.list"))
            .await
            .unwrap();
        let list = wait_for_ws_message(&mut ws, |m| m["id"] == "l1").await;
        assert_eq!(
            list["payload"]["queue"]["items"].as_array().unwrap().len(),
            1,
            "{list}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v2_ws_stop_behind_a_stuck_prompt_answers_at_once_and_cancels_the_turn() {
        let scripts = std::env::temp_dir().join(format!("todex-v2-stop-bin-{}", Uuid::new_v4()));
        let claude = silent_claude(&scripts);
        let mut lane = StuckLane::new("lanes-stop", true, Some(&claude)).await;

        lane.send(lane.command("a0", "conversation.prompt")).await;
        lane.send(ws_command(
            "s0",
            "conversation.stop",
            json!({ "conversationId": lane.stuck.id }),
        ))
        .await;
        let early = ws_answers(&mut lane.ws, |seen| answered(seen, "s0")).await;
        assert!(!answered(&early, "a0"), "{early:?}");
        let stop = &early.iter().find(|(id, _)| id == "s0").unwrap().1;
        assert_eq!(stop["type"], "server.result", "{stop}");

        lane.release().await;
        let prompt = wait_for_ws_message(&mut lane.ws, |m| m["id"] == "a0").await;
        assert_eq!(prompt["type"], "server.result", "{prompt}");
        let turn_id = prompt["payload"]["turnId"].as_str().unwrap();
        let terminal = terminal_turn_event(&lane.state, &lane.stuck.id, turn_id).await;
        assert_ended_by_cancel(&terminal);
        let _ = fs::remove_dir_all(scripts);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v2_ws_cancel_right_after_a_prompt_cancels_its_turn() {
        let scripts = std::env::temp_dir().join(format!("todex-v2-cancel-bin-{}", Uuid::new_v4()));
        let claude = silent_claude(&scripts);
        let mut lane = StuckLane::new("lanes-cancel", true, Some(&claude)).await;
        lane.release().await;

        // The Stop button does not know the turn id yet.
        lane.send(lane.command("a0", "conversation.prompt")).await;
        lane.send(ws_command(
            "c0",
            "conversation.cancel",
            json!({ "conversationId": lane.stuck.id }),
        ))
        .await;
        let seen = ws_answers(&mut lane.ws, |seen| {
            answered(seen, "a0") && answered(seen, "c0")
        })
        .await;
        let answer = |id: &str| &seen.iter().find(|(seen, _)| seen == id).unwrap().1;
        assert_eq!(answer("c0")["type"], "server.result", "{}", answer("c0"));
        let prompt = answer("a0");
        assert_eq!(prompt["type"], "server.result", "{prompt}");
        let turn_id = prompt["payload"]["turnId"].as_str().unwrap();
        let terminal = terminal_turn_event(&lane.state, &lane.stuck.id, turn_id).await;
        assert_ended_by_cancel(&terminal);
        let _ = fs::remove_dir_all(scripts);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn deleting_a_workspace_cancels_its_running_turns() {
        let root = std::env::temp_dir().join(format!("todex-v2-delete-ws-{}", Uuid::new_v4()));
        let claude = silent_claude(&root.join("bin"));
        let mut config = auth_test_config(&root);
        config.agent.claude_bin = claude.display().to_string();
        let state = AppState::new_for_tests(config).await.unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());
        let workspace = std::fs::canonicalize(root.join("workspaces/project")).unwrap();
        let payload = json!({
            "workspaces": [{
                "id": "client-project",
                "name": "project",
                "path": workspace.display().to_string(),
                "sessionId": "session",
                "tenantId": "local",
                "threadId": "",
                "model": "gpt-5",
                "reasoningEffort": null,
                "approvalPolicy": "on-request",
                "sandboxMode": "workspace-write",
                "serviceTier": null,
                "localAdapterState": "idle",
                "createdAt": 1,
                "updatedAt": 1
            }]
        })
        .to_string();
        let synced = app
            .clone()
            .oneshot(signed_request(&device, "PUT", "/v2/workspaces", &payload))
            .await
            .unwrap();
        assert_eq!(synced.status(), StatusCode::OK);
        let synced: Value =
            serde_json::from_slice(&to_bytes(synced.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        let workspace_id = synced["workspaces"][0]["id"].as_str().unwrap().to_owned();

        // No trust step: a registered workspace runs at once.
        let manifest = state
            .conversations
            .create_for_tests(ProviderKind::ClaudeCode, workspace)
            .await
            .unwrap();
        let turn_id = state
            .conversations
            .prompt(&manifest.id, "hello".to_owned(), None)
            .await
            .unwrap();

        let deleted = app
            .clone()
            .oneshot(signed_request(
                &device,
                "DELETE",
                &format!("/v2/workspaces/{workspace_id}"),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::OK);
        let deleted: Value =
            serde_json::from_slice(&to_bytes(deleted.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(
            deleted,
            json!({ "workspaceId": workspace_id, "deleted": true, "cancelledTurns": 1 })
        );
        let terminal = terminal_turn_event(&state, &manifest.id, &turn_id).await;
        assert_ended_by_cancel(&terminal);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v2_ws_agent_browser_watch_is_owner_only_and_executor_frames_are_retired() {
        let root = std::env::temp_dir().join(format!("todex-v2-browser-watch-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/v2/ws?{}",
            device.sign_query("/v2/ws")
        ))
        .await
        .unwrap();
        let send = |value: Value| WsMessage::Text(value.to_string().into());

        // Older desktops still register; nothing happens.
        ws.send(send(json!({ "id": "reg", "type": "executor.register", "payload": { "capabilities": ["browser", "screen"], "platform": "darwin" } })))
            .await
            .unwrap();
        let registered = wait_for_ws_message(&mut ws, |m| m["id"] == "reg").await;
        assert_eq!(registered["type"], "server.result");
        assert_eq!(registered["payload"]["retired"], true);
        ws.send(send(json!({ "type": "tunnel.open", "payload": { "streamId": "s", "conversationId": "c", "port": 5173 } })))
            .await
            .unwrap();
        let closed = wait_for_ws_message(&mut ws, |m| m["type"] == "tunnel.close").await;
        assert_eq!(closed["payload"]["streamId"], "s");

        // Only conversations the device may read can be watched.
        ws.send(send(json!({ "id": "w0", "type": "agentBrowser.watch", "payload": { "conversationId": "nope" } })))
            .await
            .unwrap();
        assert_eq!(
            wait_for_ws_message(&mut ws, |m| m["id"] == "w0").await["type"],
            "server.error"
        );
        let manifest = state
            .conversations
            .create_for_tests(
                ProviderKind::Codex,
                std::fs::canonicalize(root.join("workspaces/project")).unwrap(),
            )
            .await
            .unwrap();
        ws.send(send(json!({ "id": "w1", "type": "agentBrowser.watch", "payload": { "conversationId": manifest.id } })))
            .await
            .unwrap();
        let watching = wait_for_ws_message(&mut ws, |m| m["id"] == "w1").await;
        assert_eq!(watching["payload"]["watching"], true);
        // No tab yet: the stream says so instead of staying silent.
        let first = wait_for_ws_message(&mut ws, |m| m["type"] == "agentBrowser.frame").await;
        assert_eq!(first["payload"]["conversationId"], manifest.id);
        assert_eq!(first["payload"]["closed"], true);
        ws.send(send(json!({ "id": "u1", "type": "agentBrowser.unwatch", "payload": { "conversationId": manifest.id } })))
            .await
            .unwrap();
        assert_eq!(
            wait_for_ws_message(&mut ws, |m| m["id"] == "u1").await["payload"]["watching"],
            false
        );
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v2_ws_agent_browser_view_of_an_open_tab_never_starts_closed_and_ends_on_a_crash() {
        let root = std::env::temp_dir().join(format!("todex-v2-browser-tab-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/v2/ws?{}",
            device.sign_query("/v2/ws")
        ))
        .await
        .unwrap();
        let send = |value: Value| WsMessage::Text(value.to_string().into());
        let manifest = state
            .conversations
            .create_for_tests(
                ProviderKind::Codex,
                std::fs::canonicalize(root.join("workspaces/project")).unwrap(),
            )
            .await
            .unwrap();
        // A tab exists (in a scripted Chromium) before anyone watches.
        let browser = state.agent_desktop.browser().clone();
        let chromium = browser.script_chromium();
        browser
            .invoke(
                &manifest.id,
                &json!({ "id": "w", "path": "/w" }),
                "browser_open",
                &json!({ "url": "http://localhost:5173/" }),
                true,
            )
            .await
            .unwrap();
        ws.send(send(json!({ "id": "w1", "type": "agentBrowser.watch", "payload": { "conversationId": manifest.id } })))
            .await
            .unwrap();
        wait_for_ws_message(&mut ws, |m| m["id"] == "w1").await;
        // Nothing to show yet is not "closed".
        let silent = tokio::time::timeout(
            Duration::from_millis(400),
            wait_for_ws_message(&mut ws, |m| m["type"] == "agentBrowser.frame"),
        )
        .await;
        assert!(silent.is_err(), "no frame message before the first frame");
        chromium.emit(
            0,
            &json!({ "method": "Page.screencastFrame", "sessionId": "S-T1",
                "params": { "data": "AAAA", "sessionId": 1, "metadata": { "deviceWidth": 4, "deviceHeight": 2 } } }),
        );
        let frame = wait_for_ws_message(&mut ws, |m| m["type"] == "agentBrowser.frame").await;
        assert_eq!(frame["payload"]["data"], "AAAA");
        assert!(frame["payload"].get("closed").is_none());
        // The browser crashes: the view ends.
        chromium.crash(0);
        let ended = wait_for_ws_message(&mut ws, |m| {
            m["type"] == "agentBrowser.frame" && m["payload"]["closed"] == true
        })
        .await;
        assert_eq!(ended["payload"]["conversationId"], manifest.id);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn agent_desktop_routes_toggle_revoke_and_serve_shots() {
        let root = std::env::temp_dir().join(format!("todex-v2-agent-desktop-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());
        let send = |request: Request<Body>| {
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
                )
            }
        };

        let unsigned = Request::builder()
            .uri("/v2/agent-desktop")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(unsigned).await.0, StatusCode::UNAUTHORIZED);
        let (status, body) = send(signed_request(&device, "GET", "/v2/agent-desktop", "")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (
                body["enabled"].clone(),
                body["computerEnabled"].clone(),
                body["executors"].clone()
            ),
            (json!(false), json!(false), json!([]))
        );
        let (status, body) = send(signed_request(
            &device,
            "PUT",
            "/v2/agent-desktop",
            r#"{"enabled":true}"#,
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], true);
        assert!(state.agent_desktop.enabled().await);
        let (status, _) = send(signed_request(
            &device,
            "PUT",
            "/v2/agent-desktop",
            r#"{"enabled":true,"x":1}"#,
        ))
        .await;
        assert!(status.is_client_error());
        let (status, _) = send(signed_request(&device, "PUT", "/v2/agent-desktop", "{}")).await;
        assert!(status.is_client_error());
        let (_, body) = send(signed_request(
            &device,
            "PUT",
            "/v2/agent-desktop",
            r#"{"computerEnabled":true}"#,
        ))
        .await;
        assert_eq!(
            (body["enabled"].clone(), body["computerEnabled"].clone()),
            (json!(true), json!(true))
        );
        // Computer Use runs on this host; tests have no host UI to confirm.
        assert!(body["computer"]["host"].is_string());
        assert_eq!(body["computer"]["available"], false);
        assert_eq!(body["computerEngine"], "native");
        assert_eq!(
            body["computerEngines"]["agentDesktop"]["version"],
            crate::computer::agent_desktop_engine::AGENT_DESKTOP_VERSION
        );
        let (status, body) = send(signed_request(
            &device,
            "PUT",
            "/v2/agent-desktop",
            r#"{"computerEngine":"agentDesktop"}"#,
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["computerEngine"], "agentDesktop");
        assert_eq!(body["computerEnabled"], true);
        assert_eq!(body["computerEngines"]["agentDesktop"]["available"], false);
        let (status, _) = send(signed_request(
            &device,
            "PUT",
            "/v2/agent-desktop",
            r#"{"computerEngine":"warp"}"#,
        ))
        .await;
        assert!(status.is_client_error());
        send(signed_request(
            &device,
            "PUT",
            "/v2/agent-desktop",
            r#"{"computerEngine":"native"}"#,
        ))
        .await;

        let manifest = state
            .conversations
            .create_for_tests(
                ProviderKind::Codex,
                std::fs::canonicalize(root.join("workspaces/project")).unwrap(),
            )
            .await
            .unwrap();
        let uri = format!("/v2/conversations/{}/agent-desktop", manifest.id);
        let (_, body) = send(signed_request(&device, "DELETE", &uri, "")).await;
        assert_eq!(body["revoked"], false);
        state.agent_desktop.set_grant(
            &manifest.id,
            crate::agent_desktop::Grant {
                device_id: "dev_x".into(),
                device_name: "X".into(),
            },
        );
        let (_, body) = send(signed_request(&device, "DELETE", &uri, "")).await;
        assert_eq!(body["revoked"], true);
        assert!(state.agent_desktop.grant(&manifest.id).is_none());
        // Stopping only Computer Use keeps the browser grant.
        let x = || crate::agent_desktop::Grant {
            device_id: "dev_x".into(),
            device_name: "X".into(),
        };
        state.agent_desktop.set_grant(&manifest.id, x());
        state.agent_desktop.set_computer_grant(&manifest.id, x());
        state.agent_desktop.claim_screen(&manifest.id).unwrap();
        let (_, body) = send(signed_request(
            &device,
            "DELETE",
            &format!("{uri}?capability=screen"),
            "",
        ))
        .await;
        assert_eq!(body["revoked"], true);
        assert!(state.agent_desktop.computer_grant(&manifest.id).is_none());
        assert!(state.agent_desktop.grant(&manifest.id).is_some());
        assert!(state.agent_desktop.claim_screen("someone-else").is_ok());
        let (status, _) = send(signed_request(
            &device,
            "DELETE",
            &format!("{uri}?capability=disk"),
            "",
        ))
        .await;
        assert!(status.is_client_error());
        let history = state.conversations.history_for_tests(&manifest.id).await;
        assert!(history
            .iter()
            .any(|event| event.event_type == "desktop.browser.grant"
                && event.payload["status"] == "revoked"));

        // No live frame for a conversation not controlling the screen.
        let (status, _) = send(signed_request(
            &device,
            "GET",
            &format!("/v2/conversations/{}/agent-desktop/frame", manifest.id),
            "",
        ))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let shot = state
            .agent_desktop
            .shots()
            .save(&manifest.id, b"jpeg".to_vec())
            .await
            .unwrap();
        let (status, body) = send(signed_request(
            &device,
            "GET",
            &format!("/v2/conversations/{}/agent-shots/{shot}", manifest.id),
            "",
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["dataUrl"], "data:image/jpeg;base64,anBlZw==");
        let (status, _) = send(signed_request(
            &device,
            "GET",
            &format!("/v2/conversations/{}/agent-shots/..%2F..%2Fx", manifest.id),
            "",
        ))
        .await;
        assert!(status.is_client_error());
        let (status, _) = send(signed_request(
            &device,
            "GET",
            &format!("/v2/conversations/nope/agent-shots/{shot}"),
            "",
        ))
        .await;
        assert!(status.is_client_error());
        let _ = fs::remove_dir_all(root);
    }

    /// A host that only lists apps, for the `@app:` route.
    struct AppsComputer;

    #[async_trait::async_trait]
    impl crate::computer::ComputerHost for AppsComputer {
        fn status(&self) -> crate::computer::ComputerStatus {
            crate::computer::ComputerStatus {
                supported: true,
                available: true,
                reason: None,
                host: "test-host".into(),
                platform: "macos",
                permissions: crate::computer::platform::Permissions::default(),
                permission_request: None,
            }
        }

        async fn request_permissions(
            &self,
            _which: Option<crate::computer::platform::Permission>,
        ) -> crate::computer::ComputerStatus {
            self.status()
        }

        async fn confirm(
            &self,
            _title: String,
            _message: String,
            _timeout: Duration,
        ) -> Result<Option<bool>, crate::computer::ComputerError> {
            Ok(None)
        }

        async fn observe(
            &self,
            _lease: u64,
            _args: Value,
        ) -> Result<Value, crate::computer::ComputerError> {
            Err(crate::computer::ComputerError::invalid("not in this test"))
        }

        async fn act(
            &self,
            _lease: u64,
            _args: Value,
            _allowed_apps: Vec<String>,
            _confirmed: bool,
        ) -> Result<Value, crate::computer::ComputerError> {
            Err(crate::computer::ComputerError::invalid("not in this test"))
        }

        async fn frame(
            &self,
            _lease: u64,
            _max_width: u32,
            _quality: u8,
        ) -> Result<Vec<u8>, crate::computer::ComputerError> {
            Err(crate::computer::ComputerError::invalid("not in this test"))
        }

        fn session(&self, _summary: Option<&str>) {}

        async fn apps(
            &self,
        ) -> Result<Vec<crate::computer::ListedApp>, crate::computer::ComputerError> {
            Ok(vec![crate::computer::ListedApp {
                id: "com.apple.TextEdit".into(),
                name: "TextEdit".into(),
                running: true,
            }])
        }
    }

    #[tokio::test]
    async fn computer_apps_route_lists_apps_only_while_computer_use_is_on() {
        let root = std::env::temp_dir().join(format!("todex-v2-computer-apps-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let device = enroll(&root.join("data"));
        state
            .agent_desktop
            .set_computer(crate::computer::Computer::with_host(Arc::new(AppsComputer)));
        let app = crate::server::loopback_test_router(state.clone());
        let send = |request: Request<Body>| {
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
                )
            }
        };
        let uri = "/v2/agent-desktop/computer/apps";

        let unsigned = Request::builder().uri(uri).body(Body::empty()).unwrap();
        assert_eq!(send(unsigned).await.0, StatusCode::UNAUTHORIZED);
        // Off by default; agent desktop tools alone are not enough.
        let (status, _) = send(signed_request(&device, "GET", uri, "")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        state
            .agent_desktop
            .update_settings(Some(true), None)
            .await
            .unwrap();
        let (status, _) = send(signed_request(&device, "GET", uri, "")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        state
            .agent_desktop
            .update_settings(None, Some(true))
            .await
            .unwrap();
        let (status, body) = send(signed_request(&device, "GET", uri, "")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({ "apps": [{ "id": "com.apple.TextEdit", "name": "TextEdit", "running": true }] })
        );
        let _ = fs::remove_dir_all(root);
    }

    async fn wait_for_ws_message<Filter>(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        filter: Filter,
    ) -> serde_json::Value
    where
        Filter: Fn(&serde_json::Value) -> bool,
    {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .expect("websocket message timeout")
                .expect("websocket stream open")
                .expect("websocket frame ok");
            let WsMessage::Text(text) = frame else {
                continue;
            };
            let message: serde_json::Value = serde_json::from_str(&text).expect("json frame");
            if filter(&message) {
                return message;
            }
        }
    }

    fn make_temp_workspace(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("todex-{name}-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        // Listings compare canonical paths; macOS's temp dir is a symlink.
        fs::canonicalize(root).unwrap()
    }

    #[test]
    fn history_encryption_declaration_is_read_from_the_query() {
        assert!(declares_history_encryption(Some(
            "enc=x&historyEncryption=1"
        )));
        assert!(declares_history_encryption(Some("historyEncryption=2")));
        assert!(!declares_history_encryption(Some("historyEncryption=0")));
        assert!(!declares_history_encryption(Some("historyEncryption=yes")));
        assert!(!declares_history_encryption(Some("xhistoryEncryption=1")));
        assert!(!declares_history_encryption(None));
        for command in super::history_keys::HISTORY_COMMANDS {
            assert!(is_v2_native_command(command), "{command}");
        }
    }

    #[tokio::test]
    async fn v2_history_key_commands_cover_registration_grants_and_revocation() {
        Box::pin(history_key_commands_scenario()).await;
    }

    #[tokio::test]
    async fn v2_mesh_commands_join_groups_and_follow_their_devices() {
        Box::pin(mesh_commands_scenario()).await;
    }

    async fn mesh_commands_scenario() {
        use crate::mesh::roster::test_support::{append, device_member, genesis, node_member};
        use crate::mesh::roster::{
            parse_signing_public_key, verify_chain, NodeInfoBody, SignedDoc, NODE_INFO_DOMAIN,
            NODE_INFO_TYPE,
        };

        let root = make_temp_workspace("v2-mesh");
        let (state, _) = Box::pin(keyless_auth_test_state(&root, 0)).await;
        let (outgoing, _events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        let mut announcements = state.events.subscribe();
        macro_rules! run {
            ($type:expr, $payload:expr $(,)?) => {{
                assert!(is_v2_native_command($type));
                history_command(
                    &state,
                    &outgoing,
                    &mut subscriptions,
                    &event_scope,
                    "dev_caller",
                    $type,
                    $payload,
                )
                .await
            }};
        }
        let node = run!("mesh.node.get", json!({})).unwrap();
        let node_id = node["nodeId"].as_str().unwrap().to_owned();
        assert!(node["groups"].as_array().unwrap().is_empty());
        assert!(node["nodeInfo"]["body"].is_string());
        let node_key = parse_signing_public_key(node["nodePublicKey"].as_str().unwrap()).unwrap();

        let creator = ed25519_dalek::SigningKey::from_bytes(&[1; 32]);
        let chain = genesis(&creator, 1);
        let creator_member = verify_chain(&chain).unwrap().head().members[0].clone();
        // A chain that does not list this node does not join it.
        assert_eq!(
            run!("mesh.state.push", json!({ "chain": chain }))
                .unwrap_err()
                .code(),
            "NOT_FOUND"
        );
        let other_node = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let base = vec![
            creator_member.clone(),
            node_member(&node_key, &creator_member.id),
            node_member(&other_node.verifying_key(), &creator_member.id),
        ];
        let joined = append(&chain, &creator, base.clone());
        let other_info_body = NodeInfoBody {
            doc_type: NODE_INFO_TYPE.to_owned(),
            v: 1,
            node_id: base[2].id.clone(),
            public_key: base[2].public_key.clone(),
            seq: 5,
            name: "other".to_owned(),
            transport_protocol: "x25519".to_owned(),
            transport_public_key: "AAAA".to_owned(),
            urls: vec!["http://10.0.0.9:7345".to_owned()],
            signed_at: 5,
        };
        let other_info = SignedDoc::sign(
            NODE_INFO_DOMAIN,
            &serde_json::to_vec(&other_info_body).unwrap(),
            &other_node,
        );
        let pushed = run!(
            "mesh.state.push",
            json!({ "chain": joined, "nodeInfos": [other_info] })
        )
        .unwrap();
        assert_eq!(pushed["changed"], true);
        assert_eq!(pushed["version"], 2);
        let group_id = pushed["groupId"].as_str().unwrap().to_owned();
        let mut reasons = Vec::new();
        while let Ok(event) = announcements.try_recv() {
            reasons.push((event.event_type.clone(), event.payload["reason"].clone()));
        }
        assert!(reasons.contains(&(
            crate::server::mesh::UPDATED_EVENT.to_owned(),
            json!("roster.updated")
        )));
        assert!(reasons.contains(&(
            crate::server::mesh::UPDATED_EVENT.to_owned(),
            json!("node-info.updated")
        )));
        assert!(reasons.contains(&(
            super::history_keys::UPDATED_EVENT.to_owned(),
            json!("grant.requested")
        )));

        // The creator authenticates and has a history recipient and a grant.
        assert!(state.device_auth.is_registered(&creator_member.id));
        let snapshot = state.history_keys.recipients().snapshot().unwrap();
        assert!(snapshot.recipients.iter().any(|record| {
            record.device_id.as_deref() == Some(creator_member.id.as_str())
                && record.revoked_at.is_none()
        }));
        assert_eq!(
            snapshot
                .grants
                .iter()
                .filter(|grant| grant.device_id == creator_member.id)
                .count(),
            1
        );
        let listed = run!("mesh.state.get", json!({ "groupId": group_id })).unwrap();
        assert_eq!(listed["nodeId"], node_id.as_str());
        assert_eq!(listed["groups"][0]["chain"].as_array().unwrap().len(), 2);
        assert_eq!(
            listed["groups"][0]["nodeInfos"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            run!("mesh.join.list", json!({})).unwrap()["requests"],
            json!([])
        );

        // A second device joins and is removed again: it loses access and
        // its history recipient.
        let second = ed25519_dalek::SigningKey::from_bytes(&[2; 32]);
        let second_member = device_member(&second, 2, &creator_member.id);
        let with_second = append(
            &joined,
            &creator,
            [base.clone(), vec![second_member.clone()]].concat(),
        );
        run!("mesh.state.push", json!({ "chain": with_second })).unwrap();
        assert!(state.device_auth.is_registered(&second_member.id));
        let without_second = append(&with_second, &creator, base.clone());
        run!("mesh.state.push", json!({ "chain": without_second })).unwrap();
        assert!(!state.device_auth.is_registered(&second_member.id));
        let snapshot = state.history_keys.recipients().snapshot().unwrap();
        assert!(snapshot
            .revoked_devices
            .iter()
            .any(|entry| entry.device_id == second_member.id));
        // An older chain loses to the stored one.
        assert_eq!(
            run!("mesh.state.push", json!({ "chain": joined })).unwrap()["changed"],
            false
        );

        // A chain without this node takes it out of the group.
        let left = append(
            &without_second,
            &creator,
            vec![creator_member.clone(), base[2].clone()],
        );
        run!("mesh.state.push", json!({ "chain": left })).unwrap();
        assert!(!state.device_auth.is_registered(&creator_member.id));
        assert!(run!("mesh.node.get", json!({})).unwrap()["groups"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    /// One dispatch per call frame: in debug builds every inlined
    /// `dispatch_command_inner` future would get its own stack slot.
    async fn history_command(
        state: &AppState,
        outgoing: &mpsc::Sender<Outbound>,
        subscriptions: &mut WsSubscriptions,
        event_scope: &Arc<tokio::sync::RwLock<websocket::LegacyEventScope>>,
        device_id: &str,
        command_type: &str,
        payload: Value,
    ) -> Result<Value, AppError> {
        Box::pin(dispatch_command_inner(
            state,
            outgoing,
            subscriptions,
            event_scope,
            "local",
            device_id,
            &V2Command {
                id: "history".to_owned(),
                command_type: command_type.to_owned(),
                payload,
            },
        ))
        .await
    }

    async fn history_key_commands_scenario() {
        use crate::history_crypto::{self, ContentStream, WrappedKey};
        use crate::history_keys::test_support::{public_key_text, recipient, seed};
        use crate::history_keys::{decode_id, encode_id};

        let root = make_temp_workspace("v2-history-keys");
        let (state, conversations) = Box::pin(keyless_auth_test_state(&root, 1)).await;
        let data_dir = root.join("data");
        let devices = crate::devices::DeviceRegistry::load(&data_dir).unwrap();
        let pair = |byte: u8| {
            let signing = ed25519_dalek::SigningKey::from_bytes(&[byte; 32]);
            devices
                .register("Device", &signing.verifying_key().to_bytes())
                .unwrap()
                .device_id
        };
        let (a, b) = (pair(1), pair(2));
        let conversation = conversations[0].clone();
        let (outgoing, _events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        macro_rules! run {
            ($device:expr, $type:expr, $payload:expr $(,)?) => {{
                assert!(is_v2_native_command($type));
                history_command(
                    &state,
                    &outgoing,
                    &mut subscriptions,
                    &event_scope,
                    $device,
                    $type,
                    $payload,
                )
                .await
            }};
        }
        let code = |result: Result<Value, AppError>| result.unwrap_err().code();

        let initial = run!(&a, "history.encryption.get", Value::Null).unwrap();
        assert_eq!(initial["mode"], "e2e");
        assert_eq!(initial["epoch"], 0);
        assert!(initial.get("myRid").is_none());
        assert_eq!(
            code(run!("dev_ghost", "history.encryption.get", json!({}))),
            "UNAUTHENTICATED"
        );
        // The retired switches are unknown commands now.
        for retired in ["history.encryption.enable", "history.encryption.disable"] {
            assert!(!is_v2_native_command(retired));
            assert!(!super::history_keys::is_history_command(retired));
            let answer = dispatch_command(
                &state,
                &outgoing,
                &mut subscriptions,
                &event_scope,
                "local",
                &a,
                V2Command {
                    id: "retired".to_owned(),
                    command_type: retired.to_owned(),
                    payload: json!({}),
                },
            )
            .await
            .unwrap();
            assert_eq!(answer["type"], "server.error", "{answer}");
        }
        assert_eq!(
            code(run!(&a, "history.encryption.get", json!({ "extra": 1 }))),
            "INVALID_REQUEST"
        );
        assert_eq!(
            code(run!(
                &a,
                "history.recipient.register",
                json!({ "publicKey": "AAAA" })
            )),
            "INVALID_REQUEST"
        );

        let rid_a = run!(
            &a,
            "history.recipient.register",
            json!({ "publicKey": public_key_text(1) }),
        )
        .unwrap()["rid"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            run!(
                &a,
                "history.recipient.register",
                json!({ "publicKey": public_key_text(1) }),
            )
            .unwrap()["rid"],
            rid_a
        );
        let enabled = run!(&a, "history.encryption.get", json!({})).unwrap();
        assert_eq!(enabled["mode"], "e2e");
        assert_eq!(enabled["myRid"], rid_a);
        let rid_recovery = run!(
            &a,
            "history.recovery.set",
            json!({ "publicKey": public_key_text(9) }),
        )
        .unwrap()["rid"]
            .clone();
        assert_eq!(rid_recovery, encode_id(&recipient(9).rid()));

        // The first encrypted write creates a key wrapped for A and recovery.
        let (kid, key) = state
            .history_keys
            .deks()
            .current_key(&conversation)
            .await
            .unwrap();
        let listed = run!(&a, "history.keys.list", json!({})).unwrap();
        assert_eq!(
            listed,
            json!({ "items": [{ "conversationId": conversation, "kid": kid }] })
        );
        assert_eq!(
            code(run!(&a, "history.keys.list", json!({ "limit": 501 }))),
            "INVALID_REQUEST"
        );
        let wraps = run!(
            &a,
            "history.keys.wraps",
            json!({ "conversationId": conversation, "kids": [kid] }),
        )
        .unwrap();
        let mine: WrappedKey = serde_json::from_value(wraps["wraps"][&kid].clone()).unwrap();
        let kid_bytes = decode_id(&kid, "kid").unwrap();
        let unwrapped = history_crypto::unwrap_for_tests(seed(1), &mine, kid_bytes).unwrap();
        let sealed =
            history_crypto::seal(&key, &conversation, ContentStream::EventFull, 1, b"x").unwrap();
        assert_eq!(
            history_crypto::open(
                &unwrapped,
                &conversation,
                ContentStream::EventFull,
                1,
                &sealed
            )
            .unwrap(),
            b"x"
        );

        // B joins and asks for old history; A re-wraps for B.
        let rid_b = run!(
            &b,
            "history.recipient.register",
            json!({ "publicKey": public_key_text(2) }),
        )
        .unwrap()["rid"]
            .as_str()
            .unwrap()
            .to_owned();
        let grant = run!(&b, "history.grant.request", json!({})).unwrap()["grantId"]
            .as_str()
            .unwrap()
            .to_owned();
        let grants = run!(&a, "history.grant.list", json!({})).unwrap();
        assert_eq!(grants["grants"][0]["grantId"], grant);
        assert_eq!(grants["grants"][0]["status"], "pending");
        assert_eq!(grants["grants"][0]["publicKey"], public_key_text(2));
        let for_b = history_crypto::wrap(&unwrapped, &recipient(2)).unwrap();
        let for_other = history_crypto::wrap(&unwrapped, &recipient(3)).unwrap();
        let fulfill = |grant: Option<&str>, rid: &str, wrapped: &WrappedKey, kid: &str| {
            let mut payload = json!({
                "rid": rid,
                "wraps": [{ "conversationId": conversation, "kid": kid, "wrapped": wrapped }],
            });
            if let Some(grant) = grant {
                payload["grantId"] = json!(grant);
            }
            payload
        };
        assert_eq!(
            code(run!(
                &a,
                "history.grant.fulfill",
                fulfill(Some(&grant), &rid_a, &mine, &kid),
            )),
            "UNAUTHORIZED"
        );
        assert_eq!(
            code(run!(
                &a,
                "history.grant.fulfill",
                fulfill(Some(&grant), &rid_b, &for_other, &kid),
            )),
            "INVALID_REQUEST"
        );
        let unknown_kid = encode_id(&[0; 16]);
        assert_eq!(
            code(run!(
                &a,
                "history.grant.fulfill",
                fulfill(Some(&grant), &rid_b, &for_b, &unknown_kid),
            )),
            "NOT_FOUND"
        );
        let too_many = json!({
            "grantId": grant,
            "rid": rid_b,
            "wraps": vec![json!({ "conversationId": conversation, "kid": kid, "wrapped": for_b }); 501],
        });
        assert_eq!(
            code(run!(&a, "history.grant.fulfill", too_many)),
            "INVALID_REQUEST"
        );
        let mut payload = fulfill(Some(&grant), &rid_b, &for_b, &kid);
        payload["complete"] = json!(true);
        assert_eq!(
            run!(&a, "history.grant.fulfill", payload.clone()).unwrap(),
            json!({ "added": 1 })
        );
        // The grant is settled; repeating it is refused.
        assert_eq!(code(run!(&a, "history.grant.fulfill", payload)), "CONFLICT");
        let mine_b = run!(
            &b,
            "history.keys.wraps",
            json!({ "conversationId": conversation, "kids": [kid] }),
        )
        .unwrap();
        let mine_b: WrappedKey = serde_json::from_value(mine_b["wraps"][&kid].clone()).unwrap();
        history_crypto::unwrap_for_tests(seed(2), &mine_b, kid_bytes).unwrap();

        // Without a grant, wraps may only target the caller itself.
        assert_eq!(
            code(run!(
                &b,
                "history.grant.fulfill",
                fulfill(None, &rid_a, &mine, &kid),
            )),
            "UNAUTHORIZED"
        );
        assert_eq!(
            run!(
                &b,
                "history.grant.fulfill",
                fulfill(None, &rid_b, &for_b, &kid)
            )
            .unwrap(),
            json!({ "added": 0 })
        );
        assert_eq!(
            code(run!(
                &a,
                "history.grant.dismiss",
                json!({ "grantId": "grt_missing" })
            )),
            "NOT_FOUND"
        );

        let before = run!(&a, "history.encryption.get", json!({})).unwrap()["epoch"]
            .as_u64()
            .unwrap();
        let revoked = run!(&a, "history.recipient.revoke", json!({ "rid": rid_b })).unwrap();
        assert_eq!(revoked["epoch"], before + 1);
        assert!(revoked["recipients"]
            .as_array()
            .unwrap()
            .iter()
            .any(|record| record["rid"] == rid_b && !record["revokedAt"].is_null()));

        // Revoking A's device revokes its recipient and its access.
        assert!(crate::devices::revoke_device(&data_dir, &a).unwrap());
        assert_eq!(
            code(run!(&a, "history.encryption.get", json!({}))),
            "UNAUTHENTICATED"
        );
        assert!(!state.history_keys.recipients().is_active(&rid_a).unwrap());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_history_updates_are_pushed_and_revoked_devices_are_blocked() {
        Box::pin(history_updates_scenario()).await;
    }

    /// Drains the pending `history.encryption.updated` payloads and checks
    /// that none carries key material.
    fn history_updates(
        events: &mut tokio::sync::broadcast::Receiver<std::sync::Arc<crate::event::PublishedEvent>>,
    ) -> Vec<Value> {
        let allowed = [
            "epoch",
            "mode",
            "reason",
            "rid",
            "deviceId",
            "grantId",
            "conversationIds",
        ];
        let mut updates = Vec::new();
        while let Ok(event) = events.try_recv() {
            if event.event_type != super::history_keys::UPDATED_EVENT {
                continue;
            }
            let object = event.payload.as_object().unwrap();
            for key in object.keys() {
                assert!(allowed.contains(&key.as_str()), "unexpected field {key}");
            }
            let text = event.payload.to_string();
            for byte in [1, 2, 3, 4, 9] {
                let key = crate::history_keys::test_support::public_key_text(byte);
                assert!(!text.contains(&key[..64]), "public key in {text}");
            }
            updates.push(event.payload.clone());
        }
        updates
    }

    async fn history_updates_scenario() {
        use crate::history_crypto::{self, WrappedKey};
        use crate::history_keys::decode_id;
        use crate::history_keys::test_support::{public_key_text, recipient, seed};

        let root = make_temp_workspace("v2-history-updates");
        let (state, conversations) = Box::pin(keyless_auth_test_state(&root, 3)).await;
        let data_dir = root.join("data");
        let devices = crate::devices::DeviceRegistry::load(&data_dir).unwrap();
        let pair = |byte: u8| {
            let signing = ed25519_dalek::SigningKey::from_bytes(&[byte; 32]);
            devices
                .register("Device", &signing.verifying_key().to_bytes())
                .unwrap()
                .device_id
        };
        let (a, b, c) = (pair(1), pair(2), pair(3));
        let (outgoing, _outgoing_rx) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        let mut events = state.events.subscribe();
        macro_rules! run {
            ($device:expr, $type:expr, $payload:expr $(,)?) => {{
                assert!(is_v2_native_command($type));
                history_command(
                    &state,
                    &outgoing,
                    &mut subscriptions,
                    &event_scope,
                    $device,
                    $type,
                    $payload,
                )
                .await
            }};
        }
        let code = |result: Result<Value, AppError>| result.unwrap_err().code();
        let register = |byte: u8| json!({ "publicKey": public_key_text(byte) });

        // Registration, mode and recovery.
        let rid_a = run!(&a, "history.recipient.register", register(1)).unwrap()["rid"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            history_updates(&mut events),
            vec![json!({
                "epoch": 1, "mode": "e2e", "reason": "recipient.registered",
                "rid": rid_a, "deviceId": a,
            })]
        );
        // Idempotent re-registration writes nothing and publishes nothing.
        run!(&a, "history.recipient.register", register(1)).unwrap();
        assert!(history_updates(&mut events).is_empty());
        let rid_recovery = run!(&a, "history.recovery.set", register(9)).unwrap()["rid"].clone();
        assert_eq!(
            history_updates(&mut events),
            vec![
                json!({ "epoch": 2, "mode": "e2e", "reason": "recovery.set", "rid": rid_recovery })
            ]
        );

        // Keys that predate B; A re-wraps them for B.
        let mut keys = Vec::new();
        for conversation in &conversations {
            keys.push(
                state
                    .history_keys
                    .deks()
                    .current_key(conversation)
                    .await
                    .unwrap(),
            );
        }
        let rid_b = run!(&b, "history.recipient.register", register(2)).unwrap()["rid"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            history_updates(&mut events)[0]["reason"],
            "recipient.registered"
        );
        let grant = run!(&b, "history.grant.request", json!({})).unwrap()["grantId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            history_updates(&mut events),
            vec![json!({
                "epoch": 3, "mode": "e2e", "reason": "grant.requested",
                "grantId": grant, "rid": rid_b, "deviceId": b,
            })]
        );
        // The same pending grant again changes nothing.
        run!(&b, "history.grant.request", json!({})).unwrap();
        assert!(history_updates(&mut events).is_empty());

        let rewrap = |index: usize, byte: u8| {
            let (kid, _) = &keys[index];
            let wraps = state.history_keys.keyrings().clone();
            let conversation = conversations[index].clone();
            let kid = kid.clone();
            async move {
                let rid_a = decode_id(&encode_rid(1), "rid").unwrap();
                let mine = wraps
                    .wraps_for(&conversation, std::slice::from_ref(&kid), &rid_a)
                    .await
                    .unwrap();
                let mine: WrappedKey = serde_json::from_value(json!(mine)[&kid].clone()).unwrap();
                let key = history_crypto::unwrap_for_tests(
                    seed(1),
                    &mine,
                    decode_id(&kid, "kid").unwrap(),
                )
                .unwrap();
                let wrapped = history_crypto::wrap(&key, &recipient(byte)).unwrap();
                json!({ "conversationId": conversation, "kid": kid, "wrapped": wrapped })
            }
        };
        fn encode_rid(byte: u8) -> String {
            crate::history_keys::encode_id(
                &crate::history_keys::test_support::recipient(byte).rid(),
            )
        }
        let first = rewrap(0, 2).await;
        run!(
            &a,
            "history.grant.fulfill",
            json!({ "grantId": grant, "rid": rid_b, "wraps": [first.clone()] }),
        )
        .unwrap();
        assert_eq!(
            history_updates(&mut events),
            vec![json!({
                "epoch": 3, "mode": "e2e", "reason": "grant.progress",
                "rid": rid_b, "grantId": grant, "conversationIds": [conversations[0]],
            })]
        );
        // A retried batch adds nothing and announces nothing.
        run!(
            &a,
            "history.grant.fulfill",
            json!({ "grantId": grant, "rid": rid_b, "wraps": [first] }),
        )
        .unwrap();
        assert!(history_updates(&mut events).is_empty());
        // The last batch: progress first, then fulfilled.
        let second = rewrap(1, 2).await;
        run!(
            &a,
            "history.grant.fulfill",
            json!({ "grantId": grant, "rid": rid_b, "wraps": [second], "complete": true }),
        )
        .unwrap();
        assert_eq!(
            history_updates(&mut events),
            vec![
                json!({
                    "epoch": 3, "mode": "e2e", "reason": "grant.progress",
                    "rid": rid_b, "grantId": grant, "conversationIds": [conversations[1]],
                }),
                json!({
                    "epoch": 3, "mode": "e2e", "reason": "grant.fulfilled",
                    "grantId": grant, "rid": rid_b,
                }),
            ]
        );
        // Recovery-style self-grant: no grantId.
        let third = rewrap(2, 2).await;
        run!(
            &b,
            "history.grant.fulfill",
            json!({ "rid": rid_b, "wraps": [third] })
        )
        .unwrap();
        assert_eq!(
            history_updates(&mut events),
            vec![json!({
                "epoch": 3, "mode": "e2e", "reason": "grant.progress",
                "rid": rid_b, "conversationIds": [conversations[2]],
            })]
        );
        let dismissed = run!(&b, "history.grant.request", json!({})).unwrap()["grantId"].clone();
        history_updates(&mut events);
        run!(&a, "history.grant.dismiss", json!({ "grantId": dismissed })).unwrap();
        assert_eq!(
            history_updates(&mut events),
            vec![
                json!({ "epoch": 3, "mode": "e2e", "reason": "grant.dismissed", "grantId": dismissed })
            ]
        );
        // Dismissing a settled grant changes nothing.
        run!(&a, "history.grant.dismiss", json!({ "grantId": dismissed })).unwrap();
        assert!(history_updates(&mut events).is_empty());

        // A revokes B's recipient: B is blocked.
        let revoked = run!(&a, "history.recipient.revoke", json!({ "rid": rid_b })).unwrap();
        assert_eq!(revoked["myAccess"], "active");
        assert_eq!(revoked["revokedDevices"][0]["deviceId"], b);
        assert!(revoked["revokedDevices"][0].get("revokedBy").is_none());
        assert_eq!(
            history_updates(&mut events),
            vec![json!({
                "epoch": 4, "mode": "e2e", "reason": "recipient.revoked",
                "rid": rid_b, "deviceId": b,
            })]
        );
        let conversation = &conversations[0];
        let kid = &keys[0].0;
        let blocked = [
            ("history.recipient.register", register(4)),
            ("history.grant.request", json!({})),
            ("history.grant.list", json!({})),
            ("history.grant.dismiss", json!({ "grantId": dismissed })),
            (
                "history.grant.fulfill",
                json!({ "rid": rid_b, "wraps": [] }),
            ),
            ("history.keys.list", json!({})),
            (
                "history.keys.wraps",
                json!({ "conversationId": conversation, "kids": [kid] }),
            ),
            (
                "history.keys.wraps",
                json!({ "conversationId": conversation, "kids": [kid], "rid": rid_a }),
            ),
            ("history.recovery.set", register(4)),
            ("history.recipient.revoke", json!({ "rid": rid_a })),
            ("history.device.restore", json!({ "deviceId": b })),
        ];
        for (command, payload) in blocked {
            assert_eq!(
                code(run!(&b, command, payload)),
                "HISTORY_ACCESS_REVOKED",
                "{command}"
            );
        }
        assert!(history_updates(&mut events).is_empty());
        let view = run!(&b, "history.encryption.get", json!({})).unwrap();
        assert_eq!(view["myAccess"], "revoked");
        assert!(view.get("myRid").is_none());
        assert_eq!(view["revokedDevices"][0]["deviceId"], b);
        assert!(view["revokedDevices"][0]["revokedAt"].is_string());
        // New keys exclude B.
        let (new_kid, _) = state
            .history_keys
            .deks()
            .current_key(conversation)
            .await
            .unwrap();
        assert_ne!(&new_kid, kid);
        let for_b = run!(
            &a,
            "history.keys.wraps",
            json!({ "conversationId": conversation, "kids": [new_kid], "rid": rid_b }),
        )
        .unwrap();
        assert_eq!(for_b["wraps"], json!({}));

        // A restores B; B registers a fresh key and new keys include it.
        assert_eq!(
            code(run!(&a, "history.device.restore", json!({ "deviceId": c }))),
            "NOT_FOUND"
        );
        let restored = run!(&a, "history.device.restore", json!({ "deviceId": b })).unwrap();
        assert_eq!(restored["revokedDevices"], json!([]));
        assert_eq!(restored["myAccess"], "active");
        assert_eq!(
            history_updates(&mut events),
            vec![json!({ "epoch": 4, "mode": "e2e", "reason": "device.restored", "deviceId": b })]
        );
        assert_eq!(
            run!(&b, "history.encryption.get", json!({})).unwrap()["myAccess"],
            "unregistered"
        );
        assert_eq!(
            code(run!(&b, "history.recipient.register", register(2))),
            "CONFLICT"
        );
        let fresh = run!(&b, "history.recipient.register", register(4)).unwrap()["rid"]
            .as_str()
            .unwrap()
            .to_owned();
        let (fresh_kid, _) = state
            .history_keys
            .deks()
            .current_key(conversation)
            .await
            .unwrap();
        assert_ne!(fresh_kid, new_kid);
        let mine = run!(
            &b,
            "history.keys.wraps",
            json!({ "conversationId": conversation, "kids": [fresh_kid] }),
        )
        .unwrap();
        assert_eq!(
            mine["wraps"][&fresh_kid]["rid"].as_str(),
            Some(fresh.as_str())
        );
        history_updates(&mut events);

        // The TUI revokes C through devices.json; the daemon pushes it.
        run!(&c, "history.recipient.register", register(3)).unwrap();
        history_updates(&mut events);
        assert!(crate::devices::revoke_device(&data_dir, &c).unwrap());
        super::history_keys::publish_external_changes(&state)
            .await
            .unwrap();
        let updates = history_updates(&mut events);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0]["reason"], "device.revoked");
        assert_eq!(updates[0]["deviceId"], c);
        assert_eq!(updates[0]["mode"], "e2e");
        // Re-pairing the same identity does not bring access back.
        assert_eq!(pair(3), c);
        assert_eq!(
            code(run!(&c, "history.recipient.register", register(5))),
            "HISTORY_ACCESS_REVOKED"
        );
        let view = run!(&c, "history.encryption.get", json!({})).unwrap();
        assert_eq!(view["myAccess"], "revoked");

        // Blocked devices may still subscribe and replay ciphertext.
        subscriptions.history_encryption = true;
        let subscribed = Box::pin(dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            &c,
            V2Command {
                id: "sub".to_owned(),
                command_type: "conversation.subscribe".to_owned(),
                payload: json!({ "conversationId": conversation }),
            },
        ))
        .await;
        assert!(subscribed.is_none(), "the subscription task answers");
        subscriptions.abort_all();

        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_e2e_history_requires_declared_clients() {
        let root = make_temp_workspace("v2-history-gate");
        let state = Box::pin(auth_test_state(&root)).await;
        let manifest = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::ClaudeCode,
                root.join("workspaces").join("project"),
                None,
                None,
            )
            .await
            .unwrap();
        let (outgoing, _events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::new();
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        let subscribe = || V2Command {
            id: "sub".to_owned(),
            command_type: "conversation.subscribe".to_owned(),
            payload: json!({ "conversationId": manifest.id }),
        };
        // Every client must declare it, whatever the conversation holds.
        let refused = dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            subscribe(),
        )
        .await
        .unwrap();
        assert_eq!(refused["payload"]["code"], "CLIENT_UPGRADE_REQUIRED");
        assert!(subscriptions.active.lock().await.is_empty());

        subscriptions.history_encryption = true;
        let accepted = dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            subscribe(),
        )
        .await;
        assert!(accepted.is_none(), "the subscription task answers");
        subscriptions.abort_all();
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn v2_history_writes_need_a_key_and_legacy_history_is_read_only() {
        let root = make_temp_workspace("v2-history-write-gates");
        // One legacy conversation, plaintext from an older version.
        let (state, ids) = Box::pin(keyless_auth_test_state(&root, 0)).await;
        drop(state);
        let workspace = fs::canonicalize(root.join("workspaces").join("project")).unwrap();
        let legacy_writer = ConversationStore::new(root.join("data")).await.unwrap();
        let legacy = legacy_writer
            .create(ConversationManifest::new(
                ProviderKind::ClaudeCode,
                workspace.clone(),
                Some("old".to_owned()),
                None,
            ))
            .await
            .unwrap();
        drop(legacy_writer);
        assert!(ids.is_empty());
        let state = AppState::new(auth_test_config(&root)).await.unwrap();
        let (outgoing, _events) = mpsc::channel(16);
        let mut subscriptions = WsSubscriptions::declared();
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        macro_rules! send {
            ($type:expr, $payload:expr) => {
                Box::pin(dispatch_command(
                    &state,
                    &outgoing,
                    &mut subscriptions,
                    &event_scope,
                    "local",
                    "local",
                    V2Command {
                        id: $type.to_owned(),
                        command_type: $type.to_owned(),
                        payload: $payload,
                    },
                ))
                .await
                .unwrap()
            };
        }
        // No recipient: nothing new can be created.
        let refused = send!(
            "conversation.create",
            json!({ "provider": "claude-code", "workspace": workspace })
        );
        assert_eq!(
            refused["payload"]["code"], "HISTORY_KEY_REQUIRED",
            "{refused}"
        );
        // Legacy history refuses prompts even once a key exists.
        state
            .history_keys
            .recipients()
            .set_recovery(&crate::history_keys::test_support::recipient(1))
            .unwrap();
        let refused = send!(
            "conversation.prompt",
            json!({ "conversationId": legacy.id, "text": "hi" })
        );
        assert_eq!(refused["payload"]["code"], "HISTORY_READ_ONLY", "{refused}");
        // A prewarm of legacy history is skipped with a result, not refused.
        let warm = dispatch_mcp_command_response(
            &state,
            "local",
            V2Command {
                id: "warm".to_owned(),
                command_type: "conversation.warm".to_owned(),
                payload: json!({ "conversationId": legacy.id }),
            },
        )
        .await;
        assert_eq!(warm["type"], "server.result", "{warm}");
        assert_eq!(
            warm["payload"],
            json!({ "conversationId": legacy.id, "warmed": false, "reason": "read_only" })
        );
        let listed = state.conversations.list_owned("local").await.unwrap();
        let wire = serde_json::to_value(&listed).unwrap();
        assert_eq!(wire[0]["legacyPlaintext"], true);
        let created = send!(
            "conversation.create",
            json!({ "provider": "claude-code", "workspace": workspace })
        );
        assert_eq!(created["type"], "server.result", "{created}");
        assert!(created["payload"].get("legacyPlaintext").is_none());
        assert!(created["payload"]["historyEncryptedAt"].is_string());
        let _ = fs::remove_dir_all(root);
    }

    /// The REST page, its summary twin and the socket backfill of an
    /// encrypted conversation with sealed and active records — what
    /// `tests/fixtures/history-e2e-replay.json` hands to the clients.
    async fn e2e_replay_scenario() -> (Value, Vec<Value>) {
        use crate::conversation::e2e_support::{client_keys, client_view, decrypt_title};

        let root = make_temp_workspace("v2-history-e2e-replay");
        let state = Box::pin(auth_test_state(&root)).await;
        let device = enroll(&root.join("data"));
        let registry = state.history_keys.recipients();
        registry
            .register_device(
                &device.device_id,
                &crate::history_keys::test_support::recipient(1),
            )
            .unwrap();
        let app = crate::server::loopback_test_router(state.clone());
        let store = state.conversation_store();
        // Created through the store: no `conversation.created` record, whose
        // workspace path would differ between runs.
        let manifest = store
            .create(ConversationManifest::new(
                ProviderKind::Codex,
                root.join("workspaces").join("project"),
                Some("Fixture title".to_owned()),
                None,
            ))
            .await
            .unwrap();
        let id = manifest.id.clone();
        let mut events = vec![
            (
                "message.created",
                json!({"turnId": "t1", "role": "user", "content": "Fixture prompt"}),
            ),
            ("turn.started", json!({"turnId": "t1", "status": "running"})),
        ];
        for index in 0..3 {
            events.push((
                "tool.updated",
                json!({"turnId": "t1", "toolCallId": format!("call_{index}"),
                       "block": {"category": "tool", "id": format!("call_{index}"), "turnId": "t1", "phase": "delta"},
                       "output": format!("fixture line {index}\n").repeat(4)}),
            ));
        }
        events.push((
            "message.completed",
            json!({"turnId": "t1", "role": "assistant",
                   "block": {"category": "assistant_final", "id": "answer", "turnId": "t1"},
                   "message": {"text": "Fixture answer"}}),
        ));
        events.push((
            "turn.completed",
            json!({"turnId": "t1", "status": "completed"}),
        ));
        for (event_type, payload) in &events {
            store
                .append(&id, *event_type, payload.clone())
                .await
                .unwrap();
        }
        store.seal_active_for_tests(&id).await.unwrap();
        assert_eq!(store.seal_all_for_tests(&id).await.unwrap(), 1);
        let active = [
            (
                "message.created",
                json!({"turnId": "t2", "role": "user", "content": "Second prompt"}),
            ),
            (
                "tool.updated",
                json!({"turnId": "t2", "toolCallId": "call_x",
                "block": {"category": "tool", "id": "call_x", "turnId": "t2", "phase": "delta"},
                "output": "short output"}),
            ),
            (
                "turn.completed",
                json!({"turnId": "t2", "status": "completed"}),
            ),
        ];
        for (event_type, payload) in &active {
            store
                .append(&id, *event_type, payload.clone())
                .await
                .unwrap();
        }
        let expected: Vec<Value> = events
            .iter()
            .chain(active.iter())
            .map(|(_, payload)| payload.clone())
            .collect();

        let get = |uri: String| {
            let app = app.clone();
            let device = &device;
            async move {
                let response = app
                    .oneshot(signed_request(device, "GET", &uri, ""))
                    .await
                    .unwrap();
                let status = response.status();
                let body: Value = serde_json::from_slice(
                    &to_bytes(response.into_body(), 64 * 1024 * 1024)
                        .await
                        .unwrap(),
                )
                .unwrap();
                (status, body)
            }
        };
        // Undeclared clients get nothing.
        let (status, body) = get(format!("/v2/conversations/{id}/events")).await;
        assert_eq!(status, StatusCode::UPGRADE_REQUIRED);
        assert_eq!(body["code"], "CLIENT_UPGRADE_REQUIRED");
        let (status, listed) = get(format!("/v2/conversations/{id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(listed.get("title").is_none());
        let keys = client_keys(&state.history_keys, &id, 1).await;
        assert_eq!(
            decrypt_title(&keys, &id, &listed["titleEnc"]),
            "Fixture title"
        );

        let mut pages = serde_json::Map::new();
        for detail in ["full", "summary"] {
            let (status, page) = get(format!(
                "/v2/conversations/{id}/events?historyEncryption=1&limit=1000&detail={detail}"
            ))
            .await;
            assert_eq!(status, StatusCode::OK);
            let summary = detail == "summary";
            let events: Vec<ConversationEvent> =
                serde_json::from_value(page["events"].clone()).unwrap();
            let frames = page["frames"].as_object().cloned().unwrap_or_default();
            assert!(!frames.is_empty(), "sealed records travel as frames");
            for frame in frames.values() {
                assert_eq!(frame["stream"], if summary { 3 } else { 4 });
                assert_eq!(frame["c"], id.as_str());
            }
            for event in &events {
                let encrypted = &event.payload["$enc"];
                assert_eq!(encrypted["v"], 1);
                assert!(encrypted["kid"].is_string());
                assert_eq!(encrypted["n"], event.sequence);
                // One ciphertext per detail, never both.
                assert!(!(encrypted.get("s").is_some() && encrypted.get("f").is_some()));
                if !summary {
                    assert!(encrypted.get("s").is_none());
                }
            }
            let view = client_view(&keys, &events, &frames, summary);
            for (event, original) in view.iter().zip(&expected) {
                let mut original = ConversationEvent::new(
                    &id,
                    event.sequence,
                    &event.event_type,
                    original.clone(),
                );
                if summary {
                    crate::conversation::summarize_event(&mut original);
                }
                if event.event_type != "journal.compacted" {
                    assert_eq!(
                        event.payload, original.payload,
                        "{detail} {}",
                        event.sequence
                    );
                }
            }
            pages.insert(detail.to_owned(), page);
        }

        // Socket backfill: every message carries the frames it refers to.
        let (outgoing, mut received) = mpsc::channel(256);
        let mut subscriptions = WsSubscriptions::declared();
        subscriptions.history_encryption = true;
        let event_scope = Arc::new(tokio::sync::RwLock::new(
            websocket::LegacyEventScope::default(),
        ));
        assert!(dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            &device.device_id,
            V2Command {
                id: "sub".to_owned(),
                command_type: "conversation.subscribe".to_owned(),
                payload: json!({ "conversationId": id, "afterSequence": 0, "detail": "summary" }),
            },
        )
        .await
        .is_none());
        let mut messages = Vec::new();
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap()
                .into_value();
            if message["type"] == "server.result" {
                break;
            }
            assert_eq!(message["type"], "conversation.event");
            let event: ConversationEvent =
                serde_json::from_value(message["payload"].clone()).unwrap();
            let frames = message["frames"].as_object().cloned().unwrap_or_default();
            if let Some(reference) = event.payload["$enc"].get("fr") {
                assert_eq!(frames.len(), 1);
                assert!(frames.contains_key(reference["s"].as_str().unwrap()));
            } else {
                assert!(frames.is_empty());
            }
            let view = client_view(&keys, std::slice::from_ref(&event), &frames, true);
            let mut original = ConversationEvent::new(
                &id,
                event.sequence,
                &event.event_type,
                expected[event.sequence as usize - 1].clone(),
            );
            crate::conversation::summarize_event(&mut original);
            assert_eq!(view[0].payload, original.payload);
            messages.push(message);
        }
        assert_eq!(messages.len(), expected.len());
        subscriptions.abort_all();

        let keyring = state
            .history_keys
            .keyrings()
            .keys(&id)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| (entry.kid, json!(entry.wraps)))
            .collect::<serde_json::Map<_, _>>();
        let fixture = json!({
            "description": "History e2e replay fixture (docs/history-encryption.md §5.3): REST pages in full and summary detail and the socket backfill of one conversation with a sealed segment (frame-level `fr`) and active records (event-level `s`/`f`). Unwrap `keyring` with the X-Wing seed for `seed`, decrypt, and compare with `expected` (summary: summarize_event of the same payloads, see `expectedSummary`).",
            "seed": crate::history_keys::test_support::seed(1)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            "rid": crate::history_keys::encode_id(&crate::history_keys::test_support::recipient(1).rid()),
            "conversationId": id,
            "manifest": { "titleEnc": listed["titleEnc"].clone(), "expectedTitle": "Fixture title" },
            "keyring": keyring,
            "pages": pages,
            "socketBackfillSummary": messages,
            "expected": expected,
            "expectedSummary": expected
                .iter()
                .enumerate()
                .map(|(index, payload)| {
                    let mut event = ConversationEvent::new(&id, index as u64 + 1, "", payload.clone());
                    event.event_type = events
                        .iter()
                        .chain(active.iter())
                        .nth(index)
                        .map(|(event_type, _)| (*event_type).to_owned())
                        .unwrap();
                    crate::conversation::summarize_event(&mut event);
                    event.payload
                })
                .collect::<Vec<_>>(),
        });
        let _ = fs::remove_dir_all(root);
        (fixture, expected)
    }

    #[tokio::test]
    async fn v2_e2e_history_pages_backfill_and_shared_fixture() {
        use crate::conversation::e2e_support::client_view;

        let (fixture, expected) = Box::pin(e2e_replay_scenario()).await;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/history-e2e-replay.json");
        if std::env::var_os("TODEX_WRITE_FIXTURES").is_some() {
            fs::write(
                &path,
                serde_json::to_string_pretty(&fixture).unwrap() + "\n",
            )
            .unwrap();
        }
        // The committed fixture still decrypts to its expected payloads.
        let committed: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/history-e2e-replay.json"))
                .unwrap();
        assert_eq!(committed["expected"], json!(expected));
        let seed: [u8; 32] = (0..32)
            .map(|index| {
                u8::from_str_radix(
                    &committed["seed"].as_str().unwrap()[index * 2..index * 2 + 2],
                    16,
                )
                .unwrap()
            })
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let keys: std::collections::HashMap<String, crate::history_crypto::SegmentKey> = committed
            ["keyring"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(kid, wraps)| {
                let wraps: Vec<crate::history_crypto::WrappedKey> =
                    serde_json::from_value(wraps.clone()).unwrap();
                let key = crate::history_crypto::unwrap_for_tests(
                    seed,
                    &wraps[0],
                    crate::history_keys::decode_id(kid, "kid").unwrap(),
                )
                .unwrap();
                (kid.clone(), key)
            })
            .collect();
        for (detail, wanted) in [("full", "expected"), ("summary", "expectedSummary")] {
            let page = &committed["pages"][detail];
            let events: Vec<ConversationEvent> =
                serde_json::from_value(page["events"].clone()).unwrap();
            let frames = page["frames"].as_object().cloned().unwrap();
            let view = client_view(&keys, &events, &frames, detail == "summary");
            let payloads: Vec<Value> = view.into_iter().map(|event| event.payload).collect();
            assert_eq!(json!(payloads), committed[wanted], "{detail}");
        }
    }

    #[test]
    fn live_event_text_is_encoded_once_and_keeps_only_the_full_ciphertext() {
        let hub = crate::conversation::ConversationEventHub::default();
        let mut first = hub.subscribe("conversation-1");
        let mut second = hub.subscribe("conversation-1");
        hub.publish(ConversationEvent::new(
            "conversation-1",
            1,
            "agent.message.completed",
            json!({ "$enc": { "f": "full-ciphertext", "s": "summary-ciphertext" } }),
        ));
        let first = live_event_text(&first.try_recv().unwrap()).unwrap();
        let second = live_event_text(&second.try_recv().unwrap()).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        let message: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(message["type"], "conversation.event");
        assert_eq!(message["delivery"], "live");
        assert_eq!(message["payload"]["sequence"], 1);
        assert_eq!(
            message["payload"]["payload"]["$enc"],
            json!({ "f": "full-ciphertext" })
        );
        assert!(message.get("frames").is_none());
    }

    #[test]
    fn conversation_event_message_counts_the_frames_it_carries() {
        let event = ConversationEvent::new(
            "conversation-1",
            3,
            "agent.message.completed",
            json!({ "$enc": { "fr": { "s": "frame-s" } } }),
        );
        let mut frames = serde_json::Map::new();
        frames.insert("frame-s".to_owned(), json!({ "ct": "x".repeat(100) }));
        frames.insert("unrelated".to_owned(), json!({ "ct": "y" }));
        let message = conversation_event_message("replay", &event, &frames).unwrap();
        let value: Value = serde_json::from_str(&message.text).unwrap();
        assert_eq!(value["delivery"], "replay");
        assert_eq!(value["payload"]["sequence"], 3);
        assert_eq!(value["frames"].as_object().unwrap().len(), 1);
        assert_eq!(message.frame_bytes, value["frames"].to_string().len());
        let plain = ConversationEvent::new("conversation-1", 4, "fixture", json!({}));
        let message = conversation_event_message("replay", &plain, &frames).unwrap();
        assert_eq!(message.frame_bytes, 0);
        assert!(!message.text.contains("\"frames\""));
    }

    /// Opt-in fan-out measurement: 100 subscribers × 1000 events, each turned
    /// into the text a `/v2/ws` connection seals, once through the replaced
    /// per-connection path (clone, `json!`, serialize) and once through the
    /// shared encoding. Run with
    /// `cargo test --release --bin todex-agentd -- --ignored measure_fan_out --nocapture`.
    #[test]
    #[ignore]
    fn measure_fan_out() {
        const SUBSCRIBERS: usize = 100;
        const EVENTS: u64 = 1000;
        let text = "lorem ipsum dolor sit amet ".repeat(40);
        let report = |label: &str, elapsed: Duration, encodings: usize, bytes: usize| {
            println!(
                "{label}: {SUBSCRIBERS} subscribers x {EVENTS} events in {elapsed:?} ({:.2} us/delivery), {encodings} serializations, {bytes} wire bytes",
                elapsed.as_secs_f64() * 1e6 / (SUBSCRIBERS as f64 * EVENTS as f64)
            );
        };
        let conversation_event = |sequence: u64| {
            ConversationEvent::new(
                "conversation-1",
                sequence,
                "agent.message.delta",
                json!({
                    "itemId": "item-1",
                    "turnId": "turn-1",
                    "delta": text,
                    "metadata": { "source": "provider", "index": sequence, "tags": ["a", "b"] },
                }),
            )
        };
        for shared in [false, true] {
            let hub = crate::conversation::ConversationEventHub::default();
            let mut receivers: Vec<_> = (0..SUBSCRIBERS)
                .map(|_| hub.subscribe("conversation-1"))
                .collect();
            let started = std::time::Instant::now();
            let (mut encodings, mut bytes) = (0, 0);
            for sequence in 1..=EVENTS {
                hub.publish(conversation_event(sequence));
                let mut first: Option<Arc<str>> = None;
                for receiver in &mut receivers {
                    let event = receiver.try_recv().expect("event delivered");
                    let wire: Arc<str> = if shared {
                        live_event_text(&event).unwrap()
                    } else {
                        let mut event = ConversationEvent::clone(&event);
                        crate::conversation::present_event(&mut event, false);
                        json!({ "type": "conversation.event", "delivery": "live", "payload": event })
                            .to_string()
                            .into()
                    };
                    if !first
                        .as_ref()
                        .is_some_and(|first| Arc::ptr_eq(first, &wire))
                    {
                        encodings += 1;
                    }
                    first.get_or_insert(wire.clone());
                    bytes += wire.len();
                }
            }
            let label = if shared {
                "conversation shared"
            } else {
                "conversation per-connection"
            };
            report(label, started.elapsed(), encodings, bytes);
        }
        for shared in [false, true] {
            let bus = crate::event::EventBus::new(4096);
            let mut receivers: Vec<_> = (0..SUBSCRIBERS).map(|_| bus.subscribe()).collect();
            let mut scope = websocket::LegacyEventScope::default();
            scope.insert_terminal_for_test("term_1");
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let started = std::time::Instant::now();
            let (mut encodings, mut bytes) = (0, 0);
            for _ in 1..=EVENTS {
                let record = crate::event::EventRecord::new(
                    "terminal.output",
                    None,
                    None,
                    Some("term_1".to_owned()),
                    json!({ "terminalId": "term_1", "stream": "stdout", "data": text, "pty": true }),
                );
                runtime.block_on(bus.publish(record));
                let mut first: Option<Arc<str>> = None;
                for receiver in &mut receivers {
                    let event = receiver.try_recv().expect("event delivered");
                    let wire: Arc<str> = if shared {
                        assert!(websocket::legacy_event_is_visible(&event, &scope));
                        websocket::legacy_wire_text(&event).unwrap()
                    } else {
                        // The replaced path: a record copy per connection,
                        // a recursive scope scan, `Value`, then text.
                        let copy = crate::event::PublishedEvent::new(
                            crate::event::EventRecord::clone(&event),
                        );
                        assert!(websocket::legacy_event_is_visible(&copy, &scope));
                        serde_json::to_value(super::super::protocol::ServerEvent::from(
                            crate::event::EventRecord::clone(&copy),
                        ))
                        .unwrap()
                        .to_string()
                        .into()
                    };
                    if !first
                        .as_ref()
                        .is_some_and(|first| Arc::ptr_eq(first, &wire))
                    {
                        encodings += 1;
                    }
                    first.get_or_insert(wire.clone());
                    bytes += wire.len();
                }
            }
            let label = if shared {
                "event bus shared"
            } else {
                "event bus per-connection"
            };
            report(label, started.elapsed(), encodings, bytes);
        }
    }

    #[tokio::test]
    async fn api_keys_are_managed_by_signed_devices_and_revocation_applies_at_once() {
        let root = std::env::temp_dir().join(format!("todex-v2-api-keys-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let app = crate::server::loopback_test_router(state.clone());
        let device = enroll(&root.join("data"));
        let call = |request: Request<Body>| {
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                )
            }
        };

        for (method, uri) in [
            ("GET", "/v2/api-keys"),
            ("POST", "/v2/api-keys"),
            ("GET", "/v2/api-keys/listener"),
            ("DELETE", "/v2/api-keys/0123456789abcdef"),
        ] {
            let (status, _) = call(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }

        let body = json!({"name": "CI", "approval": "reject", "scopes": {"agents": ["codex"]}})
            .to_string();
        let (status, created) = call(signed_request(&device, "POST", "/v2/api-keys", &body)).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["id"].as_str().unwrap().to_owned();
        let key = created["key"].as_str().unwrap().to_owned();
        assert!(key.starts_with(&format!("tdx_{id}_")));
        assert_eq!(created["approval"], "reject");
        assert!(state.api_keys.authenticate(&key).is_ok());

        // Listing never repeats the key or its hashes.
        let (status, listed) = call(signed_request(&device, "GET", "/v2/api-keys", "")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["keys"][0]["id"], id);
        assert!(!listed.to_string().contains(&key[key.len() - 20..]));
        assert!(listed["keys"][0].get("secretHash").is_none());

        let uri = format!("/v2/api-keys/{id}");
        let (status, updated) = call(signed_request(
            &device,
            "PATCH",
            &uri,
            &json!({"name": "CI 2", "approval": "auto-approve"}).to_string(),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        assert_eq!(updated["name"], "CI 2");
        assert_eq!(updated["approval"], "auto-approve");

        let (status, listener) =
            call(signed_request(&device, "GET", "/v2/api-keys/listener", "")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listener["enabled"], false);
        assert_eq!(listener["port"], crate::config::DEFAULT_API_PORT);

        let (status, revoked) = call(signed_request(&device, "DELETE", &uri, "")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(revoked["revoked"], true);
        assert!(state.api_keys.authenticate(&key).is_err());
        let (status, _) = call(signed_request(
            &device,
            "DELETE",
            "/v2/api-keys/0123456789abcdef",
            "",
        ))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn agent_presets_are_read_by_devices_and_changed_by_signed_ones() {
        let root = std::env::temp_dir().join(format!("todex-v2-agent-presets-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let app = crate::server::loopback_test_router(state.clone());
        let device = enroll(&root.join("data"));
        let call = |request: Request<Body>| {
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                )
            }
        };
        for (method, uri) in [
            ("GET", "/v2/agent-presets"),
            ("POST", "/v2/agent-presets"),
            ("PUT", "/v2/agent-presets/x"),
            ("DELETE", "/v2/agent-presets/x"),
        ] {
            let (status, _) = call(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }

        let (status, list) = call(signed_request(&device, "GET", "/v2/agent-presets", "")).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list, json!({ "presets": [] }));

        let body = json!({
            "name": "Designer",
            "description": "UI reviews",
            "systemPrompt": "You are a product designer.",
            "agent": "codex",
            "model": "gpt-6",
            "reasoningEffort": null,
        });
        let (status, created) = call(signed_request(
            &device,
            "POST",
            "/v2/agent-presets",
            &body.to_string(),
        ))
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["agent"], "codex");
        assert_eq!(created["revision"], 1);
        // Present even when unset, so clients know the daemon stores it.
        assert_eq!(created["avatar"], Value::Null);
        let id = created["id"].as_str().unwrap().to_owned();

        for bad in [
            json!({ "name": "designer", "systemPrompt": "x" }),
            json!({ "name": "A", "systemPrompt": "x", "model": "m" }),
            json!({ "name": "A", "systemPrompt": "x", "extra": true }),
        ] {
            let (status, error) = call(signed_request(
                &device,
                "POST",
                "/v2/agent-presets",
                &bad.to_string(),
            ))
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {error}");
        }

        let uri = format!("/v2/agent-presets/{id}");
        let mut update = body.clone();
        update["revision"] = json!(1);
        update["model"] = Value::Null;
        update["agent"] = Value::Null;
        update["avatar"] = json!({ "hue": 215, "eyes": "happy" });
        let (status, updated) =
            call(signed_request(&device, "PUT", &uri, &update.to_string())).await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        assert_eq!(updated["revision"], 2);
        assert_eq!(updated["agent"], Value::Null);
        assert_eq!(updated["avatar"]["eyes"], "happy");
        let (status, _) = call(signed_request(&device, "PUT", &uri, &update.to_string())).await;
        assert_eq!(status, StatusCode::CONFLICT, "stale revision");

        let (status, _) = call(signed_request(&device, "DELETE", &uri, "")).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(signed_request(&device, "DELETE", &uri, "")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn transcription_settings_hide_keys_and_need_a_signed_device() {
        let root = std::env::temp_dir().join(format!("todex-v2-transcription-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let app = crate::server::loopback_test_router(state.clone());
        let device = enroll(&root.join("data"));
        let call = |request: Request<Body>| {
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                )
            }
        };
        let settings = "/v2/transcription/settings";
        for (method, uri) in [
            ("GET", settings),
            ("PUT", settings),
            ("POST", "/v2/transcriptions"),
        ] {
            let (status, _) = call(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
        let (status, initial) = call(signed_request(&device, "GET", settings, "")).await;
        assert_eq!(status, StatusCode::OK, "{initial}");
        assert_eq!(initial["ready"], false);
        assert_eq!(initial["provider"], Value::Null);
        let (status, error) =
            call(signed_request(&device, "POST", "/v2/transcriptions", "x")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");

        let body = json!({ "provider": "deepseek", "deepseek": { "apiKey": "sk-private" } });
        let (status, saved) =
            call(signed_request(&device, "PUT", settings, &body.to_string())).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["ready"], true);
        assert_eq!(saved["maxDurationMs"], 120_000);
        assert_eq!(saved["deepseek"]["apiKey"], "__TODEX_MASKED__");
        let (status, _) = call(signed_request(
            &device,
            "PUT",
            settings,
            &json!({ "extra": 1 }).to_string(),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Not a WAV file: refused before anything is sent.
        let (status, _) = call(signed_request(&device, "POST", "/v2/transcriptions", "x")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn agent_calling_settings_are_read_by_devices_and_changed_by_signed_ones() {
        let root = std::env::temp_dir().join(format!("todex-v2-agent-calling-{}", Uuid::new_v4()));
        let state = auth_test_state(&root).await;
        let app = crate::server::loopback_test_router(state.clone());
        let device = enroll(&root.join("data"));
        let call = |request: Request<Body>| {
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                )
            }
        };

        for (method, uri) in [
            ("GET", "/v2/agent-calling"),
            ("PUT", "/v2/agent-calling"),
            ("PUT", "/v2/agent-calling/api-listener"),
        ] {
            let (status, _) = call(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }

        // Without a settings file: everything allowed, MCP off.
        let (status, settings) =
            call(signed_request(&device, "GET", "/v2/agent-calling", "")).await;
        assert_eq!(status, StatusCode::OK, "{settings}");
        assert_eq!(
            settings,
            json!({
                "scope": { "agents": null, "models": {} },
                "mcp": {
                    "enabled": false,
                    "approval": "ask",
                    "childPermission": "full-access",
                    "injected": false
                },
                "apiListener": {
                    "enabled": false,
                    "host": "127.0.0.1",
                    "port": crate::config::DEFAULT_API_PORT,
                    "listening": false,
                    "baseUrl": null,
                    "pendingRestart": false,
                },
                "limits": { "maxConcurrentCalls": 4, "maxWaitSecs": 1200, "defaultWaitSecs": 300 },
            })
        );

        for body in [
            json!({ "scope": { "models": { "codex": [] } } }),
            json!({ "scope": { "agents": ["no-such-agent"] } }),
            json!({ "mcp": { "approval": "maybe" } }),
            json!({ "other": true }),
        ] {
            let (status, error) = call(signed_request(
                &device,
                "PUT",
                "/v2/agent-calling",
                &body.to_string(),
            ))
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {error}");
            assert_eq!(error["code"], "INVALID_REQUEST");
        }
        let body = json!({
            "scope": { "agents": ["claude-code"], "models": { "claude-code": ["opus"] } },
            "mcp": { "enabled": true, "approval": "auto-approve" },
        })
        .to_string();
        let (status, saved) =
            call(signed_request(&device, "PUT", "/v2/agent-calling", &body)).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["scope"]["agents"], json!(["claude-code"]));
        assert_eq!(saved["scope"]["models"]["claude-code"], json!(["opus"]));
        assert_eq!(
            saved["mcp"],
            json!({
                "enabled": true,
                "approval": "auto-approve",
                "childPermission": "full-access",
                "injected": true
            })
        );
        assert!(root.join("data/agent-calling.json").exists());
        let (_, partial) = call(signed_request(
            &device,
            "PUT",
            "/v2/agent-calling",
            &json!({ "mcp": { "enabled": false } }).to_string(),
        ))
        .await;
        assert_eq!(partial["mcp"]["approval"], "auto-approve");
        assert_eq!(partial["scope"], saved["scope"]);

        for body in [
            json!({ "port": 0 }),
            json!({ "port": 70000 }),
            json!({ "port": -1 }),
            json!({ "port": "7400" }),
            json!({ "host": "0.0.0.0" }),
        ] {
            let (status, error) = call(signed_request(
                &device,
                "PUT",
                "/v2/agent-calling/api-listener",
                &body.to_string(),
            ))
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {error}");
            assert_eq!(error["code"], "INVALID_REQUEST");
        }
        let (status, saved) = call(signed_request(
            &device,
            "PUT",
            "/v2/agent-calling/api-listener",
            &json!({ "enabled": true, "port": 7400 }).to_string(),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["apiListener"]["enabled"], true);
        assert_eq!(saved["apiListener"]["port"], 7400);
        assert_eq!(saved["apiListener"]["listening"], false);
        assert_eq!(saved["apiListener"]["pendingRestart"], true);
        let config = fs::read_to_string(root.join("data/config.toml")).unwrap();
        assert!(
            config.contains("enabled = true") && config.contains("port = 7400"),
            "{config}"
        );

        // Without device authentication, settings can be read but not changed.
        let mut anonymous = state.clone();
        Arc::make_mut(&mut anonymous.config).security.enable_auth = false;
        let app = crate::server::loopback_test_router(anonymous);
        let request = |method: &str, uri: &str| {
            Request::builder()
                .method(method)
                .uri(uri)
                .header("host", "127.0.0.1:7345")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap()
        };
        let response = app
            .clone()
            .oneshot(request("GET", "/v2/agent-calling"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        for uri in ["/v2/agent-calling", "/v2/agent-calling/api-listener"] {
            let response = app.clone().oneshot(request("PUT", uri)).await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn skill_bundle_routes_copy_whole_directories() {
        let root = std::env::temp_dir().join(format!("todex-v2-skill-bundle-{}", Uuid::new_v4()));
        let workspace = root.join("workspaces").join("project");
        fs::create_dir_all(&workspace).unwrap();
        let workspace = fs::canonicalize(workspace).unwrap();
        let mut config = Config {
            data_dir: root.join("data"),
            workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
            ..Config::default()
        };
        config.security.enable_auth = true;
        let state = AppState::new_for_tests(config).await.unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state);
        let query = format!(
            "provider=claude-code&workspace={}",
            workspace.to_string_lossy()
        );
        let send = |method: &'static str, uri: String, body: String| {
            let app = app.clone();
            let request = signed_request(&device, method, &uri, &body);
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let body: Value = serde_json::from_slice(
                    &to_bytes(response.into_body(), 16 << 20).await.unwrap(),
                )
                .unwrap_or(Value::Null);
                (status, body)
            }
        };
        // 3 MiB of assets: the request is over the default 2 MiB body limit.
        let asset = vec![7u8; 3 * 1024 * 1024];
        let files = json!([
            {
                "path": "SKILL.md",
                "contentBase64": BASE64_STANDARD.encode("---\nname: synced\ndescription: Synced\n---\n"),
            },
            {
                "path": "assets/blob.bin",
                "contentBase64": BASE64_STANDARD.encode(&asset),
            },
            {
                "path": "run.sh",
                "contentBase64": BASE64_STANDARD.encode("#!/bin/sh\n"),
                "executable": true,
            },
        ]);
        let (status, created) = send(
            "POST",
            format!("/v2/catalog/skills/bundle?{query}"),
            json!({ "source": "shared-project", "name": "synced", "files": files }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        assert_eq!(created["name"], "synced");
        assert_eq!(created["source"], "shared-project");
        let resource_id = created["resourceId"].as_str().unwrap().to_owned();
        assert_eq!(
            fs::read(workspace.join(".agents/skills/synced/assets/blob.bin")).unwrap(),
            asset
        );

        let (status, bundle) = send(
            "GET",
            format!("/v2/catalog/skills/{resource_id}/bundle?{query}"),
            String::new(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{bundle}");
        assert_eq!(bundle["resourceId"], resource_id.as_str());
        assert_eq!(bundle["name"], "synced");
        let paths = bundle["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["path"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(paths, ["SKILL.md", "assets/blob.bin", "run.sh"]);
        assert_eq!(bundle["files"][2]["executable"], cfg!(unix));
        assert_eq!(bundle["skipped"], json!([]));

        let (status, replaced) = send(
            "PUT",
            format!("/v2/catalog/skills/{resource_id}/bundle?{query}"),
            json!({ "files": [bundle["files"][0].clone()] }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replaced}");
        assert_eq!(replaced["resourceId"], resource_id.as_str());
        assert!(!workspace.join(".agents/skills/synced/assets").exists());

        let (status, conflict) = send(
            "POST",
            format!("/v2/catalog/skills/bundle?{query}"),
            json!({ "source": "shared-project", "name": "synced", "files": [bundle["files"][0].clone()] })
                .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{conflict}");

        let oversized = vec![0u8; 4 * 1024 * 1024];
        let (status, too_large) = send(
            "PUT",
            format!("/v2/catalog/skills/{resource_id}/bundle?{query}"),
            json!({ "files": [
                bundle["files"][0].clone(),
                { "path": "big", "contentBase64": BASE64_STANDARD.encode(&oversized) },
            ] })
            .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{too_large}");
        assert_eq!(too_large["code"], "PAYLOAD_TOO_LARGE");

        let (status, invalid) = send(
            "PUT",
            format!("/v2/catalog/skills/{resource_id}/bundle?{query}"),
            json!({ "files": [{ "path": "notes.txt", "contentBase64": "" }] }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
        assert_eq!(invalid["code"], "INVALID_REQUEST");

        let (status, _) = send(
            "GET",
            format!("/v2/catalog/skills/res_unknown/bundle?{query}"),
            String::new(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn v2_etag_304_and_version_capabilities() {
        let root = std::env::temp_dir().join(format!("todex-v2-etag-{}", Uuid::new_v4()));
        let workspace = root.join("workspaces").join("demo");
        fs::create_dir_all(&workspace).unwrap();
        let workspace = fs::canonicalize(workspace).unwrap();
        let mut config = Config {
            data_dir: root.join("data"),
            workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
            ..Config::default()
        };
        config.security.enable_auth = true;
        config.agent.codex_bin = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let state = AppState::new_for_tests(config).await.unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());

        // Version advertises historyWrapsBatch & listEvents.
        let version_res = app
            .clone()
            .oneshot(signed_request(&device, "GET", "/v2/version", ""))
            .await
            .unwrap();
        let version_json: Value =
            serde_json::from_slice(&to_bytes(version_res.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert_eq!(version_json["historyWrapsBatch"], 1);
        assert_eq!(version_json["listEvents"], 1);

        // Conditional GET on /v2/conversations, /v2/workspaces, /v2/kanban/tasks.
        for path in [
            "/v2/conversations?includeChildren=true",
            "/v2/workspaces",
            "/v2/kanban/tasks",
        ] {
            let first = app
                .clone()
                .oneshot(signed_request(&device, "GET", path, ""))
                .await
                .unwrap();
            assert_eq!(first.status(), StatusCode::OK, "{path}");
            let etag = first
                .headers()
                .get(axum::http::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .expect("ETag header present")
                .to_owned();
            let mut second_req = signed_request(&device, "GET", path, "");
            second_req.headers_mut().insert(
                axum::http::header::IF_NONE_MATCH,
                axum::http::HeaderValue::from_str(&etag).unwrap(),
            );
            let second = app.clone().oneshot(second_req).await.unwrap();
            assert_eq!(second.status(), StatusCode::NOT_MODIFIED, "{path}");
            assert!(to_bytes(second.into_body(), 1024).await.unwrap().is_empty());
        }

        // Creating a conversation changes ETag and emits conversation.list.updated.
        let mut global = state.events.subscribe();
        let created = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Codex,
                workspace.clone(),
                Some("Secret Title".to_owned()),
                None,
            )
            .await
            .unwrap();
        let mut saw_created = false;
        while let Ok(event) = global.try_recv() {
            if event.event_type == "conversation.list.updated"
                && event.payload["conversationId"] == created.id
            {
                assert_eq!(event.payload["reason"], "created");
                // Never leaks plaintext title.
                assert!(!event.payload.to_string().contains("Secret Title"));
                saw_created = true;
            }
        }
        assert!(saw_created, "expected conversation.list.updated on create");

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn history_wraps_batch_fetches_multiple_conversations_and_skips_missing() {
        let root = std::env::temp_dir().join(format!("todex-v2-wraps-batch-{}", Uuid::new_v4()));
        let workspace = root.join("workspaces").join("demo");
        fs::create_dir_all(&workspace).unwrap();
        let workspace = fs::canonicalize(workspace).unwrap();
        let mut config = Config {
            data_dir: root.join("data"),
            workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
            ..Config::default()
        };
        config.security.enable_auth = false;
        config.agent.codex_bin = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let state = AppState::new_for_tests(config).await.unwrap();

        // Register a device history key so conversations encrypt titles.
        let reg = super::history_keys::dispatch(
            &state,
            "local",
            "local",
            "history.recipient.register",
            &json!({ "publicKey": crate::history_keys::test_support::public_key_text(1) }),
        )
        .await
        .unwrap();
        let rid = reg["rid"].as_str().unwrap().to_owned();

        let c1 = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Codex,
                workspace.clone(),
                Some("Alpha".to_owned()),
                None,
            )
            .await
            .unwrap();
        let c2 = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Codex,
                workspace.clone(),
                Some("Beta".to_owned()),
                None,
            )
            .await
            .unwrap();
        let kid1 = c1.title_enc.as_ref().unwrap().kid.clone();
        let kid2 = c2.title_enc.as_ref().unwrap().kid.clone();

        let result = super::history_keys::dispatch(
            &state,
            "local",
            "local",
            "history.keys.wrapsBatch",
            &json!({
                "rid": rid,
                "items": [
                    { "conversationId": c1.id, "kids": [kid1] },
                    { "conversationId": c2.id, "kids": [kid2] },
                    { "conversationId": "00000000-0000-4000-8000-000000000000", "kids": [kid1] },
                ]
            }),
        )
        .await
        .unwrap();
        assert!(result["wraps"][&c1.id][&kid1]["wrapped"].is_string());
        assert!(result["wraps"][&c2.id][&kid2]["wrapped"].is_string());
        assert!(result["wraps"]
            .get("00000000-0000-4000-8000-000000000000")
            .is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn auto_title_endpoints_encryption_and_manual_rename_protection() {
        let root = std::env::temp_dir().join(format!("todex-v2-auto-title-{}", Uuid::new_v4()));
        let workspace = root.join("workspaces").join("demo");
        fs::create_dir_all(&workspace).unwrap();
        let workspace = fs::canonicalize(workspace).unwrap();
        let mut config = Config {
            data_dir: root.join("data"),
            workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
            ..Config::default()
        };
        config.security.enable_auth = true;
        config.agent.codex_bin = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let state = AppState::new_for_tests(config).await.unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());

        // 1. /v2/version advertises autoTitle: 1.
        let version_resp = app
            .clone()
            .oneshot(signed_request(&device, "GET", "/v2/version", ""))
            .await
            .unwrap();
        assert_eq!(version_resp.status(), StatusCode::OK);
        let version: Value =
            serde_json::from_slice(&to_bytes(version_resp.into_body(), 16 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(version["autoTitle"], 1);

        // Register a device history key so titles are encrypted as titleEnc.
        state
            .history_keys
            .recipients()
            .register_device(
                &device.device_id,
                &crate::history_keys::test_support::recipient(1),
            )
            .unwrap();

        // 2. Create two conversations with autoTitle: true.
        let create_body = serde_json::to_string(&json!({
            "provider": "codex",
            "workspace": workspace,
            "title": "[todex-desktop] raw log line",
            "autoTitle": true,
        }))
        .unwrap();
        let resp1 = app
            .clone()
            .oneshot(signed_request(
                &device,
                "POST",
                "/v2/conversations",
                &create_body,
            ))
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let c1: Value =
            serde_json::from_slice(&to_bytes(resp1.into_body(), 16 * 1024).await.unwrap()).unwrap();
        let c1_id = c1["id"].as_str().unwrap().to_owned();
        assert_eq!(c1["titleAuto"], true);
        assert!(c1.get("title").is_none());
        assert!(c1.get("titleEnc").is_some());

        let resp2 = app
            .clone()
            .oneshot(signed_request(
                &device,
                "POST",
                "/v2/conversations",
                &create_body,
            ))
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let c2: Value =
            serde_json::from_slice(&to_bytes(resp2.into_body(), 16 * 1024).await.unwrap()).unwrap();
        let c2_id = c2["id"].as_str().unwrap().to_owned();

        // 3. Automatic title update replaces placeholder, seals titleEnc, clears titleAuto.
        let mut global = state.events.subscribe();
        let applied = state
            .conversations
            .store()
            .update_auto_title(&c1_id, "「修复渲染加载失败」")
            .await
            .unwrap();
        assert!(applied);
        let updated_c1 = state.conversations.store().get(&c1_id).await.unwrap();
        assert!(!updated_c1.title_auto);
        assert!(updated_c1.title.is_none());
        let keys_c1 =
            crate::conversation::e2e_support::client_keys(&state.history_keys, &c1_id, 1).await;
        let decrypted = crate::conversation::e2e_support::decrypt_title(
            &keys_c1,
            &c1_id,
            &serde_json::to_value(updated_c1.title_enc.as_ref().unwrap()).unwrap(),
        );
        assert_eq!(decrypted, "修复渲染加载失败");

        // A second automatic update is ignored once titleAuto is cleared.
        let second = state
            .conversations
            .store()
            .update_auto_title(&c1_id, "不应覆盖的标题")
            .await
            .unwrap();
        assert!(!second);

        // Verify conversation.list.updated fired without plaintext title.
        let mut saw_updated = false;
        while let Ok(event) = global.try_recv() {
            if event.event_type == "conversation.list.updated"
                && event.payload["conversationId"] == c1_id
                && event.payload["reason"] == "updated"
            {
                assert!(!event.payload.to_string().contains("修复渲染加载失败"));
                saw_updated = true;
            }
        }
        assert!(saw_updated);

        // 4. Manual rename clears titleAuto so a late auto-title never overwrites it.
        let rename_body = serde_json::to_string(&json!({ "title": "我的自定义标题" })).unwrap();
        let rename_resp = app
            .clone()
            .oneshot(signed_request(
                &device,
                "PATCH",
                &format!("/v2/conversations/{c2_id}"),
                &rename_body,
            ))
            .await
            .unwrap();
        assert_eq!(rename_resp.status(), StatusCode::OK);
        let late = state
            .conversations
            .store()
            .update_auto_title(&c2_id, "迟到的自动标题")
            .await
            .unwrap();
        assert!(!late);
        let c2_manifest = state.conversations.store().get(&c2_id).await.unwrap();
        let keys_c2 =
            crate::conversation::e2e_support::client_keys(&state.history_keys, &c2_id, 1).await;
        let c2_title = crate::conversation::e2e_support::decrypt_title(
            &keys_c2,
            &c2_id,
            &serde_json::to_value(c2_manifest.title_enc.as_ref().unwrap()).unwrap(),
        );
        assert_eq!(c2_title, "我的自定义标题");

        // 5. Mock OpenAI-compatible server + settings PUT/GET + manual POST /auto-title.
        let mock_app = axum::Router::new().fallback(|| async {
            (
                StatusCode::OK,
                axum::Json(json!({
                    "choices": [{ "message": { "content": "排查桌面端白屏问题。" } }]
                })),
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        let put_body = serde_json::to_string(&json!({
            "enabled": true,
            "provider": "openai",
            "language": "zh",
            "openai": {
                "apiKey": "sk-auto-title-secret",
                "baseUrl": format!("http://{mock_addr}/v1"),
                "model": "gpt-4o-mini"
            }
        }))
        .unwrap();
        let put_resp = app
            .clone()
            .oneshot(signed_request(
                &device,
                "PUT",
                "/v2/auto-title/settings",
                &put_body,
            ))
            .await
            .unwrap();
        assert_eq!(put_resp.status(), StatusCode::OK);
        let view: Value =
            serde_json::from_slice(&to_bytes(put_resp.into_body(), 16 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(view["ready"], true);
        assert_eq!(view["enabled"], true);
        assert_eq!(
            view["openai"]["apiKey"],
            crate::agent_providers::MASKED_SECRET
        );

        let regen_body = serde_json::to_string(&json!({
            "prompt": "TodeX renderer failed to load -102 ERR_CONNECTION_REFUSED"
        }))
        .unwrap();
        let regen_resp = app
            .clone()
            .oneshot(signed_request(
                &device,
                "POST",
                &format!("/v2/conversations/{c1_id}/auto-title"),
                &regen_body,
            ))
            .await
            .unwrap();
        assert_eq!(regen_resp.status(), StatusCode::OK);
        let regen: Value =
            serde_json::from_slice(&to_bytes(regen_resp.into_body(), 16 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(regen["title"], "排查桌面端白屏问题");
        let c1_after = state.conversations.store().get(&c1_id).await.unwrap();
        let keys_c1_after =
            crate::conversation::e2e_support::client_keys(&state.history_keys, &c1_id, 1).await;
        let c1_decrypted = crate::conversation::e2e_support::decrypt_title(
            &keys_c1_after,
            &c1_id,
            &serde_json::to_value(c1_after.title_enc.as_ref().unwrap()).unwrap(),
        );
        assert_eq!(c1_decrypted, "排查桌面端白屏问题");

        let _ = fs::remove_dir_all(&root);
    }

    /// Opt-in HTTP conversation list (200 / 304 ETag) and workspace search
    /// baseline benchmark across synthetic scales.
    ///
    /// ```text
    /// cargo test --release --locked -- --ignored measure_v2_list_and_workspace_search --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "opt-in v2 list/ETag and workspace search baseline measurement"]
    async fn measure_v2_list_and_workspace_search() {
        let percentiles = |mut samples: Vec<f64>| -> (f64, f64, f64) {
            samples.sort_by(f64::total_cmp);
            let at = |fraction: f64| samples[((samples.len() - 1) as f64 * fraction) as usize];
            (at(0.5), at(0.95), at(1.0))
        };

        for count in [100usize, 1_000, 10_000] {
            let root = std::env::temp_dir().join(format!(
                "todex-v2-list-bench-{count}-{}",
                Uuid::new_v4().simple()
            ));
            let workspace = root.join("workspaces").join("demo");
            fs::create_dir_all(&workspace).unwrap();
            let workspace = fs::canonicalize(workspace).unwrap();
            let conversations_dir = root.join("data").join("conversations");
            fs::create_dir_all(&conversations_dir).unwrap();
            for index in 0..count {
                let mut manifest = ConversationManifest::new(
                    ProviderKind::Codex,
                    workspace.clone(),
                    Some(format!("Conv {index}")),
                    None,
                );
                manifest.owner_id = "local".to_owned();
                if index % 5 == 0 {
                    manifest.parent_conversation_id = Some("parent".to_owned());
                }
                manifest.updated_at =
                    jiff::Timestamp::from_microsecond(1_700_000_000_000_000 + index as i64 * 1_000)
                        .ok()
                        .unwrap();
                let dir = conversations_dir.join(&manifest.id);
                fs::create_dir_all(&dir).unwrap();
                fs::write(
                    dir.join("manifest.json"),
                    serde_json::to_vec(&manifest).unwrap(),
                )
                .unwrap();
            }

            let mut config = Config {
                data_dir: root.join("data"),
                workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
                ..Config::default()
            };
            config.security.enable_auth = true;
            config.agent.codex_bin = std::env::current_exe()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let state = AppState::new_for_tests(config).await.unwrap();
            let device = enroll(&root.join("data"));
            let app = crate::server::loopback_test_router(state.clone());

            let first_start = std::time::Instant::now();
            let first = app
                .clone()
                .oneshot(signed_request(&device, "GET", "/v2/conversations", ""))
                .await
                .unwrap();
            assert_eq!(first.status(), StatusCode::OK);
            let etag = first
                .headers()
                .get(axum::http::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .unwrap()
                .to_owned();
            let _ = to_bytes(first.into_body(), 64 * 1024 * 1024).await.unwrap();
            let first_ms = first_start.elapsed().as_secs_f64() * 1000.;

            let rounds = if count >= 10_000 { 15 } else { 30 };
            let mut hit_200_ms = Vec::with_capacity(rounds);
            for _ in 0..rounds {
                let start = std::time::Instant::now();
                let resp = app
                    .clone()
                    .oneshot(signed_request(&device, "GET", "/v2/conversations", ""))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let _ = to_bytes(resp.into_body(), 64 * 1024 * 1024).await.unwrap();
                hit_200_ms.push(start.elapsed().as_secs_f64() * 1000.);
            }
            let (p50_200, p95_200, _) = percentiles(hit_200_ms);

            let mut hit_304_ms = Vec::with_capacity(rounds);
            for _ in 0..rounds {
                let mut req = signed_request(&device, "GET", "/v2/conversations", "");
                req.headers_mut().insert(
                    axum::http::header::IF_NONE_MATCH,
                    axum::http::HeaderValue::from_str(&etag).unwrap(),
                );
                let start = std::time::Instant::now();
                let resp = app.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
                hit_304_ms.push(start.elapsed().as_secs_f64() * 1000.);
            }
            let (p50_304, p95_304, _) = percentiles(hit_304_ms);
            eprintln!(
                "v2_list count={count} first_ms={first_ms:.2} warm_200_p50_ms={p50_200:.2} \
                 warm_200_p95_ms={p95_200:.2} warm_304_p50_ms={p50_304:.2} warm_304_p95_ms={p95_304:.2}"
            );
            let _ = fs::remove_dir_all(&root);
        }

        // Synthetic workspace search benchmark (high match rate, limit 40).
        for file_count in [2_000usize, 10_000] {
            let root = std::env::temp_dir().join(format!(
                "todex-ws-search-bench-{file_count}-{}",
                Uuid::new_v4().simple()
            ));
            let workspace = root.join("workspace");
            fs::create_dir_all(&workspace).unwrap();
            let dirs = 40usize;
            let per_dir = file_count / dirs;
            for d in 0..dirs {
                let sub = workspace.join(format!("dir_{d:02}"));
                fs::create_dir_all(&sub).unwrap();
                for f in 0..per_dir {
                    fs::write(sub.join(format!("match_item_{f:04}.rs")), b"").unwrap();
                }
            }
            let canonical_ws = fs::canonicalize(&workspace).unwrap();
            let roots = vec![canonical_ws.clone()];
            let mut samples = Vec::with_capacity(15);
            for _ in 0..15 {
                let start = std::time::Instant::now();
                let entries = list_workspace_entries(
                    &roots,
                    &canonical_ws,
                    Path::new("match_item"),
                    false,
                    40,
                )
                .await
                .unwrap();
                samples.push(start.elapsed().as_secs_f64() * 1000.);
                assert_eq!(entries.len(), 40);
            }
            let (p50, p95, max) = percentiles(samples);
            eprintln!(
                "workspace_search files={file_count} limit=40 p50_ms={p50:.2} \
                 p95_ms={p95:.2} max_ms={max:.2}"
            );
            let _ = fs::remove_dir_all(&root);
        }
    }
}
