use super::*;
use crate::server::git;
use crate::server::protocol;
use crate::workspace_paths::validate_workspace_directory_text;
use tracing::warn;

pub(super) async fn git_scan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<protocol::GitScanQuery>,
) -> Result<Json<protocol::GitScanResponse>, AppError> {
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
) -> Result<Json<protocol::GitRunResponse>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let request: protocol::GitRunRequest = serde_json::from_value(payload).map_err(|error| {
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
    Query(query): Query<protocol::GitScanQuery>,
) -> Result<Json<protocol::GitStatusResponse>, AppError> {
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
    Query(query): Query<protocol::GitLogQuery>,
) -> Result<Json<protocol::GitLogResponse>, AppError> {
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
    Query(query): Query<protocol::GitScanQuery>,
) -> Result<Json<protocol::GitWorkspaceResponse>, AppError> {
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
    Query(query): Query<protocol::GitDiffQuery>,
) -> Result<Json<protocol::GitDiffResponse>, AppError> {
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
    Query(query): Query<protocol::GitHubListQuery>,
) -> Result<Json<protocol::GitHubListResponse<protocol::GitHubPullRequestItem>>, AppError> {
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
    Query(query): Query<protocol::GitHubListQuery>,
) -> Result<Json<protocol::GitHubListResponse<protocol::GitHubIssueItem>>, AppError> {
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
    Query(query): Query<protocol::GitHubListQuery>,
) -> Result<Json<protocol::GitHubListResponse<protocol::GitHubRunItem>>, AppError> {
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
    Query(query): Query<protocol::GitScanQuery>,
) -> Result<Json<protocol::GitPullRequestResponse>, AppError> {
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
) -> Result<Json<protocol::GitOperationResponse>, AppError> {
    let auth = require_auth(&state, &headers)?;
    let request: protocol::GitOperationRequest =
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
        protocol::GitOperation::RemoveWorktree { path } => Some(validate_workspace_directory_text(
            &state.config.workspace_access_roots(),
            path,
        )?),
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

#[expect(
    clippy::too_many_arguments,
    reason = "one argument per field of the audit record"
)]
pub(super) async fn append_git_audit(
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

pub(super) fn combine_git_result<T>(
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

pub(super) fn truncate_git_error(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}
