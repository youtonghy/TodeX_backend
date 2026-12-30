use super::*;
use crate::workspace_paths::{
    canonical_workspace_roots, containing_workspace_root, validate_workspace_directory_text,
};
use crate::workspace_store::{RejectedWorkspace, WorkspaceRecord};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tracing::warn;

const BROWSER_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const BROWSER_FETCH_BODY_LIMIT: usize = 2 * 1024 * 1024;
pub(super) const MAX_WORKSPACE_TEXT_BYTES: usize = 1024 * 1024;
// Serialize compare-and-save across requests, including cancelled HTTP handlers.
static WORKSPACE_FILE_SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) async fn workspaces(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<axum::response::Response, AppError> {
    let auth = require_auth(&state, &headers)?;
    let snapshot = state.workspaces.snapshot_owned(&auth.tenant_id).await;
    let workspace_tree = snapshot.workspace_trees.get(&auth.tenant_id).cloned();
    let (workspaces, rejected) =
        partition_available_workspaces(&state.config.workspace_roots, snapshot.workspaces).await?;
    json_with_etag(
        &headers,
        &WorkspacesResponse {
            workspaces,
            updated_at: snapshot.updated_at,
            rejected,
            deleted: deleted_workspaces(snapshot.deleted),
            workspace_tree,
        },
    )
}

/// Revalidates stored workspace records against the filesystem so clients can
/// grey out directories that were removed after they were synced. The roots
/// are resolved once per call, and the whole batch runs on the blocking
/// pool: a slow mount must not stall the async workers.
pub(super) async fn partition_available_workspaces(
    workspace_roots: &[PathBuf],
    records: Vec<WorkspaceRecord>,
) -> Result<(Vec<WorkspaceRecord>, Vec<RejectedWorkspace>), AppError> {
    let roots = workspace_roots.to_vec();
    tokio::task::spawn_blocking(move || partition_available_workspaces_blocking(&roots, records))
        .await
        .map_err(|error| AppError::Anyhow(error.into()))
}

pub(super) fn partition_available_workspaces_blocking(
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
        .merge_owned_with_tree(&auth.tenant_id, request.workspaces, request.workspace_tree)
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
    let workspace_tree = snapshot.workspace_trees.get(&auth.tenant_id).cloned();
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
        workspace_tree,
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

    let raw_query = query.query.as_deref().unwrap_or("");
    let relative_query = normalize_relative_query(raw_query)?;
    let access_roots = state.config.workspace_access_roots();
    let cwd_text = query.cwd;
    let (roots, cwd) = tokio::task::spawn_blocking(move || {
        let cwd = validate_workspace_directory_text(&access_roots, &cwd_text)?;
        let roots = canonical_workspace_roots(&access_roots);
        Ok::<_, AppError>((roots, cwd))
    })
    .await
    .map_err(|error| AppError::Anyhow(error.into()))??;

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

    let configured_roots = state.config.workspace_roots.clone();
    let requested_path = query
        .path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_owned);
    let (roots, current) = tokio::task::spawn_blocking(move || {
        let roots = canonical_workspace_roots(&configured_roots);
        let current = match requested_path {
            Some(path) => validate_workspace_directory_text(&configured_roots, &path)?,
            None => roots.first().cloned().ok_or_else(|| {
                AppError::InvalidRequest("workspace root is unavailable".to_owned())
            })?,
        };
        Ok::<_, AppError>((roots, current))
    })
    .await
    .map_err(|error| AppError::Anyhow(error.into()))??;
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
pub(super) fn create_directory_error(error: std::io::Error, name: &str, target: &Path) -> AppError {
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
pub(in crate::server) struct ApiJson<T>(pub(in crate::server) T);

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

pub(super) async fn workspace_directories_response(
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

pub(super) const MAX_DIRECTORY_NAME_BYTES: usize = 255;

/// A new folder name must be one plain path component that every platform
/// accepts as is: no separators, drive prefixes, wildcards, control or
/// invisible formatting characters, and (on Windows) no device name.
pub(super) fn validate_new_directory_name(name: &str) -> Result<&str, AppError> {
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
pub(super) fn is_format_char(ch: char) -> bool {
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
pub(super) fn is_windows_reserved_name(name: &str) -> bool {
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

pub(super) fn save_workspace_text(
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

pub(super) fn validate_workspace_file_text(
    roots: &[PathBuf],
    raw: &str,
) -> Result<PathBuf, AppError> {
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

pub(in crate::server) fn mime_for_name(name: &str) -> String {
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

/// Max-heap item ordered identically to the legacy workspace entry sort (directories
/// before files, then ASCII-lowercased sort key ascending, then discovery
/// order) so a bounded `BinaryHeap` keeps the exact smallest `K` items in
/// `O(M log K)` time and `O(K)` memory.
struct RankedItem<T> {
    priority: u8,
    lower_key: String,
    seq: usize,
    value: T,
}

impl<T> PartialEq for RankedItem<T> {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority
            && self.lower_key == other.lower_key
            && self.seq == other.seq
    }
}

impl<T> Eq for RankedItem<T> {}

impl<T> PartialOrd for RankedItem<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for RankedItem<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .cmp(&other.priority)
            .then_with(|| self.lower_key.cmp(&other.lower_key))
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

struct BoundedTopK<T> {
    limit: usize,
    next_seq: usize,
    heap: BinaryHeap<RankedItem<T>>,
}

impl<T> BoundedTopK<T> {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            next_seq: 0,
            heap: BinaryHeap::with_capacity(limit.min(256)),
        }
    }

    /// Returns whether a candidate with `(priority, lower_key)` can enter the
    /// current top-K set, letting callers skip allocating the value when not.
    fn would_accept(&self, priority: u8, lower_key: &str) -> bool {
        if self.limit == 0 {
            return false;
        }
        if self.heap.len() < self.limit {
            return true;
        }
        self.heap
            .peek()
            .is_some_and(|worst| (priority, lower_key) < (worst.priority, worst.lower_key.as_str()))
    }

    fn push(&mut self, priority: u8, lower_key: String, value: T) {
        if self.limit == 0 {
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        if self.heap.len() < self.limit {
            self.heap.push(RankedItem {
                priority,
                lower_key,
                seq,
                value,
            });
            return;
        }
        if let Some(worst) = self.heap.peek() {
            if (priority, lower_key.as_str(), seq)
                < (worst.priority, worst.lower_key.as_str(), worst.seq)
            {
                self.heap.pop();
                self.heap.push(RankedItem {
                    priority,
                    lower_key,
                    seq,
                    value,
                });
            }
        }
    }

    fn into_sorted_vec(self) -> Vec<T> {
        self.heap
            .into_sorted_vec()
            .into_iter()
            .map(|item| item.value)
            .collect()
    }
}

/// Lists entries under `cwd` matching the query. Directory entries are read
/// without following symlinks; a queried directory path may pass through a
/// symlink, so it is listed only when its canonical target stays inside one of
/// the canonical workspace `roots` (as `/v2/workspace/directories` requires).
pub(super) async fn list_workspace_entries(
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
        let is_dir = tokio::fs::metadata(&directory)
            .await
            .is_ok_and(|metadata| metadata.is_dir());
        if !is_dir {
            return Ok(vec![]);
        }
        return list_direct_workspace_entries(roots, cwd, relative_query, "", limit).await;
    }

    let mut top = BoundedTopK::new(limit);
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
            let is_dir = file_type.is_dir();
            if !is_dir && !file_type.is_file() {
                continue;
            }

            let relative_path = directory_query.join(&file_name);
            let mut relative_path_text = slash_path(&relative_path);
            let mut lower_path = relative_path_text.to_ascii_lowercase();
            if lower_path.contains(query.as_str()) {
                let priority = u8::from(!is_dir);
                if is_dir {
                    lower_path.push('/');
                }
                if top.would_accept(priority, &lower_path) {
                    let kind = if is_dir {
                        relative_path_text.push('/');
                        WorkspaceEntryKind::Directory
                    } else {
                        WorkspaceEntryKind::File
                    };
                    top.push(
                        priority,
                        lower_path,
                        WorkspaceEntry {
                            name: file_name.clone(),
                            path: relative_path_text,
                            kind,
                        },
                    );
                }
            }

            if is_dir
                && should_descend_workspace_directory(&file_name, include_hidden, query.as_str())
            {
                queue.push_back(relative_path);
            }
        }
    }

    Ok(top.into_sorted_vec())
}

pub(super) async fn list_direct_workspace_entries(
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

    let mut top = BoundedTopK::new(limit);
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
        let is_dir = file_type.is_dir();
        if !is_dir && !file_type.is_file() {
            continue;
        }

        let relative_path = directory_query.join(&file_name);
        let mut path = slash_path(&relative_path);
        if is_dir {
            path.push('/');
        }
        let lower_path = path.to_ascii_lowercase();
        let priority = u8::from(!is_dir);
        if top.would_accept(priority, &lower_path) {
            let kind = if is_dir {
                WorkspaceEntryKind::Directory
            } else {
                WorkspaceEntryKind::File
            };
            top.push(
                priority,
                lower_path,
                WorkspaceEntry {
                    name: file_name,
                    path,
                    kind,
                },
            );
        }
    }

    Ok(top.into_sorted_vec())
}

/// The canonical form of `directory` when it is an existing directory inside
/// one of the canonical workspace `roots`; `None` when it is missing, not a
/// directory, or resolves (through a symlink) outside every root.
pub(super) async fn canonical_listing_directory(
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
    let is_dir = tokio::fs::metadata(&canonical)
        .await
        .is_ok_and(|metadata| metadata.is_dir());
    if containing_workspace_root(roots, &canonical).is_none() || !is_dir {
        return Ok(None);
    }
    Ok(Some(canonical))
}

pub(super) async fn list_workspace_directories(
    roots: &[PathBuf],
    current: &Path,
    limit: usize,
) -> Result<Vec<WorkspaceDirectory>, AppError> {
    let current = tokio::fs::canonicalize(current).await?;
    let mut top = BoundedTopK::new(limit);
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
        let lower_name = file_name.to_ascii_lowercase();
        if top.would_accept(0, &lower_name) {
            top.push(
                0,
                lower_name,
                WorkspaceDirectory {
                    name: file_name,
                    path: canonical.display().to_string(),
                    kind: WorkspaceEntryKind::Directory,
                },
            );
        }
    }

    Ok(top.into_sorted_vec())
}

pub(super) fn query_includes_hidden_path(query: &str) -> bool {
    query
        .split('/')
        .any(|part| part.starts_with('.') && part.len() > 1)
}

pub(super) fn should_descend_workspace_directory(
    name: &str,
    include_hidden: bool,
    query: &str,
) -> bool {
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

pub(super) fn normalize_relative_query(raw: &str) -> Result<PathBuf, AppError> {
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

pub(super) fn slash_path(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}
