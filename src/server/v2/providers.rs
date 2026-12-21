use super::*;
use crate::conversation::ProviderKind;
use crate::provider::{
    read_current_version, run_install, run_upgrade, CliOperationAction, CliUpgradeOperation,
    CliVersionsResponse, ManagedCli,
};
use crate::time::TimestampExt;
use crate::workspace_paths::validate_workspace_directory_text;
use std::path::PathBuf;
use tracing::warn;

pub(super) async fn skills(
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

pub(super) async fn skill_resource(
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

pub(super) async fn mcp(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<crate::catalog::McpCatalog>, AppError> {
    require_auth(&state, &headers)?;
    let workspace = validate_catalog_workspace(&state, &query.workspace)?;
    Ok(Json(state.catalog.mcp(query.provider, workspace).await?))
}

pub(super) async fn mcp_config(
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

pub(super) async fn delete_mcp(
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

pub(super) async fn create_mcp(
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

pub(super) async fn update_mcp(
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

pub(super) async fn create_skill(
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

pub(super) async fn update_skill(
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

pub(super) async fn delete_skill(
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

pub(super) async fn skill_bundle(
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

pub(super) async fn replace_skill_bundle(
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

pub(super) async fn create_skill_bundle(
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

pub(super) fn validate_catalog_workspace(
    state: &AppState,
    workspace: &str,
) -> Result<PathBuf, AppError> {
    validate_workspace_directory_text(&state.catalog.config().workspace_access_roots(), workspace)
}

pub(super) async fn providers(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    require_auth(&state, &headers)?;
    let providers = state.conversations.providers_snapshot().await;
    Ok(Json(json!({ "providers": providers })))
}

#[derive(Deserialize)]
pub(super) struct ProviderVersionsQuery {
    /// Re-read each CLI's latest release instead of the cached one.
    #[serde(default)]
    refresh: bool,
}

/// A CLI being installed or upgraded keeps its last row; the others are
/// probed as usual.
/// How long an install or upgrade waits for starts and probes of its CLI
/// (bounded by the 12 s version probe) before reporting it busy.
pub(super) const CLI_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

pub(super) async fn provider_versions(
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

pub(super) async fn upgrade_provider_cli(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(provider): AxumPath<ManagedCli>,
) -> Result<Json<CliUpgradeOperation>, AppError> {
    start_cli_operation(state, headers, provider, CliOperationAction::Upgrade).await
}

pub(super) async fn install_provider_cli(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(provider): AxumPath<ManagedCli>,
) -> Result<Json<CliUpgradeOperation>, AppError> {
    start_cli_operation(state, headers, provider, CliOperationAction::Install).await
}

/// Removes TodeX's approval hook and MCP entries from the Antigravity global
/// config. The next Antigravity turn TodeX runs installs them again.
pub(super) async fn remove_antigravity_integration(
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
pub(super) async fn start_cli_operation(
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

pub(super) async fn provider_upgrade_operation(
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

pub(super) async fn append_cli_audit(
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
pub(super) struct ProviderModelsQuery {
    provider: ProviderKind,
    workspace: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProviderCommandsQuery {
    provider: Option<ProviderKind>,
    workspace: Option<String>,
    conversation_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProviderImageInputQuery {
    provider: ProviderKind,
    workspace: String,
    profile: Option<String>,
    model: Option<String>,
}

pub(super) async fn provider_image_input(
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

pub(super) async fn provider_models(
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

pub(super) async fn provider_commands(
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

pub(super) async fn stop_provider_runtime(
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

pub(super) async fn stop_background_tasks(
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
