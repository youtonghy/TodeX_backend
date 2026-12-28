use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use tokio::sync::watch;

use crate::config::AgentConfig;
use crate::conversation::{ProviderKind, ProviderState};
use crate::error::AppError;

use super::discovery::CatalogCache;
use super::process::{
    executable_available, executable_stamp, provider_exit_error, CommandSpec, ExecutableStamp,
    JsonLineProcess,
};
use super::profile::{
    CatalogProfile, CatalogSource, ConfigHome, McpInjection, ProcessModel, ProviderProfile,
    SkillInjection, UserConfigFile,
};
use super::rpc::{id_matches, safe_error_text, FailureWording, RpcClient, RpcPeer};
use super::types::{
    resolve_execution_config, DriverContext, DriverEventSink, DriverPrompt, DriverTurnResult,
    ImageInputMode, PermissionConfigCapabilities, PermissionOutcome, ProviderCommandDescriptor,
    ProviderDescriptor, ProviderDriver,
};

mod capabilities;
#[cfg(test)]
mod real_tests;
mod runtime;

/// What Codex CLI supports and how TodeX adapts to it.
pub(super) const PROFILE: ProviderProfile = ProviderProfile {
    kind: ProviderKind::Codex,
    display_name: "Codex CLI",
    permission_config: PermissionConfigCapabilities {
        modes: &["ask", "auto", "full-access"],
        default_mode: "auto",
        supports_plan: true,
        supports_replan: false,
        sandbox_modes: &["read-only", "workspace-write", "danger-full-access"],
        approval_policies: &["untrusted", "on-request", "never"],
        permission_profiles: &["read-only", "workspace-write", "danger-full-access"],
        enforcement: "sandbox",
        description: "Codex native sandbox and approval controls",
    },
    native_fork: true,
    native_compact: true,
    native_resume: true,
    cancel: true,
    permissions: true,
    tool_events: true,
    native_skills: true,
    native_mcp: true,
    model_selection: true,
    image_input: true,
    image_input_mode: ImageInputMode::Model,
    mcp_injection: McpInjection::CodexConfig,
    skill_injection: SkillInjection::Native,
    profile_required: false,
    recovery_full_scan: false,
    process_model: ProcessModel::Resident {
        idle: Some(std::time::Duration::from_secs(300)),
        max_sessions: 64,
    },
    discovery_cache_ttl: Some(std::time::Duration::from_secs(60)),
    catalog: CatalogProfile {
        source: CatalogSource::Filesystem,
        config_home: ConfigHome {
            env: Some("CODEX_HOME"),
            home_relative: ".codex",
        },
        project_skills: ".codex/skills",
        mcp_user_files: &[UserConfigFile::ConfigHome("config.toml")],
        mcp_project_files: &[".codex/config.toml"],
        mcp_user_source: "codex-user",
        mcp_project_source: "codex-project",
    },
};

pub struct CodexDriver {
    binary: String,
    sessions: runtime::Sessions,
    control_probe: ControlProbeCache,
    models: CatalogCache<Vec<super::types::ProviderModelDescriptor>>,
}

/// The live-control probe of the installed CLI, repeated when the executable
/// changes (an upgrade) or after a short cooldown following a failed probe.
#[derive(Default)]
struct ControlProbeCache {
    current: std::sync::Mutex<Option<CachedControlProbe>>,
    refresh: tokio::sync::Mutex<()>,
}

struct CachedControlProbe {
    stamp: Option<ExecutableStamp>,
    probe: capabilities::ControlProbe,
    retry_at: Option<std::time::Instant>,
}

impl ControlProbeCache {
    fn get(&self) -> Option<capabilities::ControlProbe> {
        self.current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|cached| cached.probe.clone())
    }

    fn probed(&self, stamp: &Option<ExecutableStamp>) -> bool {
        self.current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|cached| {
                cached.stamp == *stamp
                    && (cached.probe.verified
                        || cached
                            .retry_at
                            .is_some_and(|deadline| std::time::Instant::now() < deadline))
            })
    }

    async fn refresh(&self, binary: &str) {
        if self.probed(&executable_stamp(binary)) {
            return;
        }
        let _refresh = self.refresh.lock().await;
        let stamp = executable_stamp(binary);
        if self.probed(&stamp) {
            return;
        }
        let probe = capabilities::probe(binary).await;
        let retry_at = (!probe.verified)
            .then(|| std::time::Instant::now() + std::time::Duration::from_secs(15));
        *self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(CachedControlProbe {
            stamp,
            probe,
            retry_at,
        });
    }
}

impl CodexDriver {
    pub fn new(config: &AgentConfig) -> Self {
        Self {
            binary: config.codex_bin.clone(),
            sessions: runtime::Sessions::new(),
            control_probe: ControlProbeCache::default(),
            models: CatalogCache::new(ProviderKind::Codex, PROFILE.discovery_cache_ttl),
        }
    }
}

#[async_trait]
impl ProviderDriver for CodexDriver {
    async fn refresh_control_capabilities(&self) {
        self.control_probe.refresh(&self.binary).await;
    }
    fn control_probe(&self) -> Option<Value> {
        Some(
            self.control_probe
                .get()
                .map(|probe| probe.diagnostic)
                .unwrap_or_else(|| json!({"status":"notChecked","source":"installed-schema"})),
        )
    }
    fn supports_live_controls(&self) -> bool {
        self.control_probe.get().is_some_and(|probe| probe.live)
    }
    fn supports_native_queue(&self) -> bool {
        self.control_probe.get().is_some_and(|probe| probe.queue)
    }

    async fn control(
        &self,
        conversation_id: &str,
        expected_turn_id: &str,
        request_id: &str,
        control: super::types::ProviderControl,
    ) -> Result<Value, AppError> {
        self.sessions
            .control(conversation_id, expected_turn_id, request_id, control)
            .await
    }

    async fn shutdown_session(&self, conversation_id: &str) {
        self.sessions.stop(conversation_id).await;
    }

    async fn idle_session_ids(&self) -> Vec<String> {
        self.sessions.live_ids().await
    }
    async fn shutdown(&self) {
        self.sessions.stop_all().await;
    }

    fn supports_native_compact(&self) -> bool {
        true
    }

    /// `thread/start` with `ephemeral: true` writes no rollout; the
    /// app-server's state and log databases go to the conversation's
    /// private folder.
    fn private_conversations(&self) -> Option<super::types::PrivateConversations> {
        Some(super::types::PrivateConversations::Native)
    }

    async fn compact_session(
        &self,
        context: DriverContext,
        _instructions: Option<String>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(), AppError> {
        self.sessions.stop(&context.manifest.id).await;
        let native = context
            .provider_state
            .native_session_id
            .as_deref()
            .ok_or_else(|| {
                AppError::Unsupported(
                    "conversation has no native Codex session to compact".to_owned(),
                )
            })?;
        let mut spec = CommandSpec::new(&self.binary, &context.manifest.workspace);
        spec.args = vec![
            "app-server".to_owned(),
            "--listen".to_owned(),
            "stdio://".to_owned(),
        ];
        let mut process = JsonLineProcess::spawn(&spec).await?;
        let result = async {
            if *cancel.borrow() { return Err(AppError::TurnCancelled); }
            process.send(&codex_initialize_request()).await?;
            log_codex_server(&read_rpc_response_cancellable(&mut process, "initialize", &mut cancel).await?);
            process.send(&json!({ "method": "initialized" })).await?;
            process.send(&json!({ "id": "resume", "method": "thread/resume", "params": { "threadId": native, "cwd": context.manifest.workspace } })).await?;
            read_rpc_response_cancellable(&mut process, "resume", &mut cancel).await?;
            if *cancel.borrow() { return Err(AppError::TurnCancelled); }
            process.send(&json!({ "id": "compact", "method": "thread/compact/start", "params": { "threadId": native } })).await?;
            let deadline = tokio::time::Instant::now() + super::process::compact_timeout()?;
            let acknowledgement_deadline = tokio::time::Instant::now() + super::process::control_timeout()?;
            let mut acknowledged = false;
            let mut completed = false;
            let mut native_turn = None;
            loop {
                let message = tokio::select! {
                    message = process.read_control_until(if acknowledged { deadline } else { acknowledgement_deadline.min(deadline) }) => message?,
                    _ = cancel.changed() => {
                        if let Some(turn) = native_turn.as_deref() {
                            process.send(&json!({ "id": "interrupt-compact", "method": "turn/interrupt", "params": {"threadId":native,"turnId":turn} })).await?;
                        }
                        return Err(AppError::TurnCancelled);
                    }
                }.ok_or_else(|| AppError::ProviderUnavailable("Codex closed during compaction".to_owned()))?;
                if id_matches(&message, "compact") {
                    if let Some(error) = message.get("error") { return Err(AppError::ProviderUnavailable(format!("Codex compaction failed: {}", safe_error_text(error)))); }
                    acknowledged = message.get("result").is_some();
                }
                if message.pointer("/params/threadId").and_then(Value::as_str) == Some(native) {
                    if message.get("method").and_then(Value::as_str) == Some("turn/started") {
                        native_turn = message.pointer("/params/turn/id").and_then(Value::as_str).map(ToOwned::to_owned);
                    }
                    if message.get("method").and_then(Value::as_str) == Some("item/completed") && message.pointer("/params/item/type").and_then(Value::as_str) == Some("contextCompaction") { completed = true; }
                    if let Some(status) = turn_completion_status(&message, native_turn.as_deref())? {
                        match status {
                            "failed" => return Err(codex_turn_failure(&message)),
                            "interrupted" => return Err(AppError::TurnCancelled),
                            _ => {},
                        }
                    }
                }
                if acknowledged && completed { return Ok(()); }
            }
        }.await;
        process.terminate().await;
        result
    }

    fn supports_native_fork(&self) -> bool {
        true
    }

    async fn fork_session(
        &self,
        context: DriverContext,
    ) -> Result<crate::conversation::ProviderState, AppError> {
        codex_fork_thread(&self.binary, context, None).await
    }

    fn supports_fork_at(&self) -> bool {
        true
    }

    async fn fork_session_at(
        &self,
        context: DriverContext,
        point: &super::types::ForkPoint,
    ) -> Result<crate::conversation::ProviderState, AppError> {
        codex_fork_thread(&self.binary, context, Some(&point.through)).await
    }

    fn descriptor(&self) -> ProviderDescriptor {
        let available = executable_available(&self.binary);
        ProviderDescriptor {
            id: ProviderKind::Codex,
            display_name: PROFILE.display_name,
            available,
            unavailable_reason: (!available)
                .then(|| format!("executable '{}' was not found", self.binary)),
            profiles: Vec::new(),
            capabilities: PROFILE.capabilities(),
            models: Vec::new(),
        }
    }

    async fn discover_models(
        &self,
        workspace: &Path,
    ) -> Result<Vec<super::types::ProviderModelDescriptor>, AppError> {
        let fetch = async {
            let mut spec = CommandSpec::new(&self.binary, workspace);
            spec.args = vec![
                "app-server".to_owned(),
                "--listen".to_owned(),
                "stdio://".to_owned(),
            ];
            let mut process = JsonLineProcess::spawn(&spec).await?;
            process.send(&codex_initialize_request()).await?;
            log_codex_server(&read_rpc_response(&mut process, "initialize").await?);
            process.send(&json!({ "method": "initialized" })).await?;
            let result = async {
                let mut items = Vec::new();
                let mut cursor = Value::Null;
                let mut seen = std::collections::HashSet::new();
                loop {
                    process
                        .send(&json!({"id":"models","method":"model/list",
                    "params":{"includeHidden":false,"cursor":cursor}}))
                        .await?;
                    let response = read_rpc_response(&mut process, "models").await?;
                    let page = response
                        .get("data")
                        .and_then(Value::as_array)
                        .ok_or_else(|| {
                            AppError::ProviderUnavailable(
                                "Codex model catalog has no data array".to_owned(),
                            )
                        })?;
                    items.extend(page.iter().cloned());
                    match response
                        .get("nextCursor")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        None => break,
                        Some(next) if seen.insert(next.to_owned()) => cursor = json!(next),
                        Some(_) => {
                            return Err(AppError::ProviderUnavailable(
                                "Codex model catalog repeated a cursor".to_owned(),
                            ))
                        }
                    }
                }
                Ok::<_, AppError>(items)
            }
            .await;
            process.terminate().await;
            Ok(result?
                .iter()
                .filter_map(|item| {
                    let id = item
                        .get("model")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)?
                        .to_owned();
                    Some(super::types::ProviderModelDescriptor {
                        id,
                        display_name: item
                            .get("displayName")
                            .and_then(Value::as_str)
                            .unwrap_or("Codex model")
                            .to_owned(),
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        is_default: item
                            .get("isDefault")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        supported_reasoning_efforts: item
                            .get("supportedReasoningEfforts")
                            .and_then(Value::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|x| {
                                        x.get("reasoningEffort")
                                            .and_then(Value::as_str)
                                            .map(ToOwned::to_owned)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                        default_reasoning_effort: item
                            .get("defaultReasoningEffort")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        context_window: None,
                        image_input: item
                            .get("inputModalities")
                            .and_then(Value::as_array)
                            .map(|items| items.iter().any(|value| value.as_str() == Some("image"))),
                        family: None,
                        pinned: None,
                    })
                })
                .collect())
        };
        self.models.fetch(&self.binary, workspace, fetch).await
    }

    async fn discover_commands(
        &self,
        _workspace: &Path,
    ) -> Result<Vec<ProviderCommandDescriptor>, AppError> {
        // Codex exposes these as TUI commands rather than an app-server catalog.
        // Keep this adapter aligned with the installed source version; actions
        // are dispatched by the desktop's native Codex control plane.
        const COMMANDS: &[(&str, &str)] = &[
            ("model", "choose what model and reasoning effort to use"),
            ("permissions", "choose what Codex is allowed to do"),
            ("skills", "use skills to improve task execution"),
            ("hooks", "view and manage lifecycle hooks"),
            ("review", "review current changes and find issues"),
            ("rename", "rename the current thread"),
            ("new", "start a new chat"),
            ("archive", "archive this session"),
            ("resume", "resume a saved chat"),
            ("fork", "fork the current chat"),
            ("compact", "summarize conversation context"),
            ("plan", "switch to Plan mode"),
            ("goal", "set or view the task goal"),
            ("mcp", "list configured MCP tools"),
            ("apps", "manage apps"),
            ("plugins", "browse plugins"),
            ("status", "show session configuration and usage"),
            ("diff", "show git diff"),
            ("mention", "mention a file"),
            ("logout", "log out of Codex"),
        ];
        Ok(COMMANDS
            .iter()
            .map(|(name, description)| ProviderCommandDescriptor {
                name: (*name).to_owned(),
                description: (*description).to_owned(),
                source: "builtin".to_owned(),
                source_info: None,
                invocation: "desktop".to_owned(),
                argument_hint: None,
                package_name: None,
                package_version: None,
            })
            .collect())
    }

    async fn prewarm(
        &self,
        context: DriverContext,
        settings: DriverPrompt,
        sink: DriverEventSink,
    ) -> Result<super::types::ProviderPrewarm, AppError> {
        self.sessions
            .prewarm(
                &self.binary,
                runtime::Warm {
                    context,
                    settings,
                    sink,
                },
            )
            .await
    }

    fn supports_goal(&self) -> bool {
        true
    }

    async fn goal(
        &self,
        context: DriverContext,
        settings: DriverPrompt,
        sink: DriverEventSink,
        request: super::types::GoalRequest,
    ) -> Result<Value, AppError> {
        self.sessions
            .goal(
                &self.binary,
                runtime::GoalRun {
                    context,
                    settings,
                    sink,
                    request,
                },
            )
            .await
    }

    async fn run_turn(
        &self,
        context: DriverContext,
        prompt: DriverPrompt,
        sink: DriverEventSink,
        cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError> {
        self.sessions
            .run(
                &self.binary,
                runtime::Run {
                    context,
                    prompt,
                    sink,
                    cancel,
                },
            )
            .await
    }
}

/// `thread/fork` of the conversation's native thread into a new one, keeping
/// turns only through `last_turn` (inclusive) when given.
async fn codex_fork_thread(
    binary: &str,
    context: DriverContext,
    last_turn: Option<&str>,
) -> Result<crate::conversation::ProviderState, AppError> {
    let original = context
        .provider_state
        .native_session_id
        .as_deref()
        .ok_or_else(|| {
            AppError::Unsupported("conversation has no native Codex session to fork".to_owned())
        })?;
    let mut spec = CommandSpec::new(binary, &context.manifest.workspace);
    spec.args = vec![
        "app-server".to_owned(),
        "--listen".to_owned(),
        "stdio://".to_owned(),
    ];
    let mut process = JsonLineProcess::spawn(&spec).await?;
    let result = async {
        process.send(&codex_initialize_request()).await?;
        log_codex_server(&read_rpc_response(&mut process, "initialize").await?);
        process.send(&json!({ "method": "initialized" })).await?;
        process.send(&json!({ "id": "fork", "method": "thread/fork", "params": { "threadId": original, "cwd": context.manifest.workspace, "excludeTurns": true, "ephemeral": false, "lastTurnId": last_turn } })).await?;
        let response = read_rpc_response(&mut process, "fork").await?;
        let native = response.pointer("/thread/id").and_then(Value::as_str).filter(|id| !id.is_empty() && *id != original)
            .ok_or_else(|| AppError::ProviderUnavailable("Codex fork did not return a new thread id".to_owned()))?;
        let mut state = ProviderState::new(ProviderKind::Codex);
        state.native_session_id = Some(native.to_owned());
        state.recoverable = true;
        Ok(state)
    }.await;
    process.terminate().await;
    result
}

/// Notifications TodeX neither journals nor shows, so the app-server does
/// not send them at all (`initialize.capabilities.optOutNotificationMethods`).
/// Only methods no TodeX code or client consumes belong here; unknown names
/// are accepted by every supported Codex.
const CODEX_OPT_OUT_NOTIFICATIONS: &[&str] = &[
    "thread/started",
    "turn/moderationMetadata",
    "model/safetyBuffering/updated",
    "remoteControl/status/changed",
    "account/updated",
    "app/list/updated",
    "skills/changed",
    "fuzzyFileSearch/sessionUpdated",
    "fuzzyFileSearch/sessionCompleted",
    "thread/realtime/started",
    "thread/realtime/itemAdded",
    "thread/realtime/item/started",
    "thread/realtime/item/transcript/delta",
    "thread/realtime/item/completed",
    "thread/realtime/transcript/delta",
    "thread/realtime/transcript/done",
    "thread/realtime/outputAudio/delta",
    "thread/realtime/sdp",
    "thread/realtime/error",
    "thread/realtime/closed",
    "windows/worldWritableWarning",
    "windowsSandbox/setupCompleted",
];

/// The `initialize` request every TodeX app-server connection sends.
fn codex_initialize_request() -> Value {
    json!({
        "id": "initialize",
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "todex-agentd",
                "title": "TodeX 2.0",
                "version": crate::version::APP_VERSION
            },
            "capabilities": {
                "experimentalApi": true,
                "optOutNotificationMethods": CODEX_OPT_OUT_NOTIFICATIONS
            }
        }
    })
}

/// Logs the server that answered `initialize`: its `userAgent` names the
/// Codex version, which tells protocol differences apart.
fn log_codex_server(response: &Value) {
    if let Some(user_agent) = response.get("userAgent").and_then(Value::as_str) {
        tracing::debug!(user_agent, "Codex app-server initialized");
    }
}

/// The reply to a server request no user answers: the result of one TodeX
/// answers itself, otherwise "not supported".
fn codex_unhandled_request_reply(id: Value, method: &str) -> Value {
    match codex_builtin_request_result(method) {
        Some(result) => json!({ "id": id, "result": result }),
        None => json!({
            "id": id,
            "error": { "code": -32601, "message": "request is not supported by TodeX" }
        }),
    }
}

/// Server requests TodeX answers itself, without the user.
fn codex_builtin_request_result(method: &str) -> Option<Value> {
    match method {
        "currentTime/read" => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or_default();
            Some(json!({ "currentTimeAt": now }))
        }
        _ => None,
    }
}

/// A Codex warning or auto-review outcome as the `provider.event` notice
/// clients show (`providerMethod` `provider_warning` or `auto_review`).
/// `None` for other methods, and for auto-review progress (`started`).
fn codex_notice_event(method: &str, params: &Value) -> Option<Value> {
    let text = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let (notice, metadata) = match method {
        "configWarning" | "deprecationNotice" | "warning" | "guardianWarning" => {
            let kind = match method {
                "configWarning" => "config",
                "deprecationNotice" => "deprecation",
                "guardianWarning" => "guardian",
                _ => "warning",
            };
            let summary = text("summary").or_else(|| text("message"))?;
            let mut metadata = json!({ "kind": kind, "reason": summary });
            if let Some(details) = text("details") {
                metadata["details"] = json!(details);
            }
            if let Some(path) = text("path") {
                metadata["path"] = json!(path);
            }
            ("provider_warning", metadata)
        }
        "item/autoApprovalReview/completed" => {
            let review = params.get("review")?;
            let status = review.get("status").and_then(Value::as_str)?;
            let mut metadata = json!({ "status": status });
            if let Some(subject) = codex_review_subject(params.get("action")) {
                metadata["reason"] = json!(subject);
            }
            for key in ["riskLevel", "rationale"] {
                if let Some(value) = review.get(key).and_then(Value::as_str) {
                    metadata[key] = json!(value);
                }
            }
            if let Some(item) = params.get("targetItemId").and_then(Value::as_str) {
                metadata["targetItemId"] = json!(item);
            }
            ("auto_review", metadata)
        }
        "autoApprovalReview/strictReviewRequired" => {
            ("auto_review", json!({ "status": "strictReviewRequired" }))
        }
        _ => return None,
    };
    Some(json!({
        "provider": "codex",
        "providerMethod": notice,
        "metadata": metadata,
        "nativeMethod": method,
        "nativeTurnId": params.get("turnId").cloned().unwrap_or(Value::Null),
        "nativeSessionId": params.get("threadId").cloned().unwrap_or(Value::Null),
    }))
}

/// Journals a [`codex_notice_event`]. A warning is shown once per text:
/// Codex 0.169 reports a config problem both as `configWarning` and as a
/// plain `warning`.
async fn emit_codex_notice(sink: &DriverEventSink, notice: Value) -> Result<(), AppError> {
    if notice["providerMethod"] == "provider_warning" {
        let key = format!("provider_warning:{}", notice["metadata"]["reason"]);
        sink.emit_once(key, "provider.event", notice).await?;
    } else {
        sink.emit("provider.event", notice).await?;
    }
    Ok(())
}

/// What an auto-review looked at, in one line: the command, program,
/// stdin, patched files, network target, MCP tool or permission reason
/// (`GuardianApprovalReviewAction`).
fn codex_review_subject(action: Option<&Value>) -> Option<String> {
    let action = action?;
    let field = |key: &str| action.get(key).and_then(Value::as_str);
    let strings = |key: &str| {
        action
            .get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let subject = match action.get("type").and_then(Value::as_str)? {
        "command" => field("command")?.to_owned(),
        "execve" => {
            let argv = strings("argv");
            if argv.is_empty() {
                field("program")?.to_owned()
            } else {
                argv.join(" ")
            }
        }
        "writeStdin" => field("stdin")?.to_owned(),
        "applyPatch" => strings("files").join(", "),
        "networkAccess" => field("target").or_else(|| field("host"))?.to_owned(),
        "mcpToolCall" => {
            let tool = field("toolTitle").or_else(|| field("toolName"))?;
            match field("connectorName").or_else(|| field("server")) {
                Some(server) => format!("{server}: {tool}"),
                None => tool.to_owned(),
            }
        }
        "requestPermissions" => field("reason")?.to_owned(),
        _ => return None,
    };
    let subject = subject.trim();
    (!subject.is_empty()).then(|| subject.chars().take(200).collect())
}

async fn read_rpc_response_cancellable(
    process: &mut JsonLineProcess,
    id: &str,
    cancel: &mut watch::Receiver<bool>,
) -> Result<Value, AppError> {
    if *cancel.borrow() {
        return Err(AppError::TurnCancelled);
    }
    tokio::select! {
        response = read_rpc_response(process, id) => response,
        _ = cancel.changed() => Err(AppError::TurnCancelled),
    }
}

async fn read_rpc_response(process: &mut JsonLineProcess, id: &str) -> Result<Value, AppError> {
    RpcClient::new(process, CODEX_RPC)
        .response(id, id, None, None)
        .await
}

/// Requests inside a turn are named by id.
const CODEX_TURN_RPC: RpcPeer = RpcPeer {
    name: "Codex",
    failure: FailureWording::RequestId,
    ..CODEX_RPC
};

/// Codex app-server: JSON-RPC without the `jsonrpc` field. Out of a turn,
/// server requests are left unanswered.
const CODEX_RPC: RpcPeer = RpcPeer {
    name: "Codex app-server",
    failure: FailureWording::Request,
    closed: "Codex app-server closed stdout",
    decline: None,
    jsonrpc_field: false,
    result_optional: false,
    classify_error: None,
};

/// A thread [`prepare_codex_thread`] started or resumed.
struct PreparedThread {
    thread: String,
    model: Option<String>,
    /// The provider state to save with the turn, unless already current.
    state: Option<ProviderState>,
    /// The `thread/start|resume` response: the configuration Codex applied
    /// (see [`codex_configuration_event`]).
    response: Value,
}

/// Initializes the app-server and starts or resumes the conversation's
/// thread with `prompt`'s settings. Nothing is journalled: the turn that
/// uses the thread emits its `turn.configuration`.
async fn prepare_codex_thread(
    process: &mut JsonLineProcess,
    context: DriverContext,
    prompt: &DriverPrompt,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
) -> Result<PreparedThread, AppError> {
    process.send(&codex_initialize_request()).await?;
    log_codex_server(&wait_for_response(process, "initialize", sink, cancel).await?);
    process.send(&json!({ "method": "initialized" })).await?;

    let controls = resolve_execution_config(
        context.manifest.provider,
        prompt.permission_mode.as_deref(),
        prompt.work_mode.as_deref(),
        prompt.permission_profile.as_deref(),
        prompt.sandbox_mode.as_deref(),
        prompt.approval_policy.as_deref(),
    )?;
    let mut effective_model = prompt.model.clone();
    let ephemeral = context.manifest.ephemeral;
    // A private conversation's thread is never stored, so there is nothing
    // to resume: a new process starts a new thread.
    let resumable = context
        .provider_state
        .native_session_id
        .as_deref()
        .filter(|_| !ephemeral);
    let (native_session_id, response) = match resumable {
        Some(thread_id) => {
            let mut resume_params = json!({
                "threadId": thread_id,
                "cwd": context.manifest.workspace,
                "approvalPolicy": controls.approval_policy,
                "approvalsReviewer": controls.approvals_reviewer,
                "sandbox": controls.sandbox_mode,
            });
            if let Some(model) = &prompt.model {
                resume_params["model"] = Value::String(model.clone());
            }
            if let Some(effort) = &prompt.reasoning_effort {
                resume_params["config"] = json!({ "model_reasoning_effort": effort });
            }
            add_agent_mcp_config(&mut resume_params, &context);
            add_instructions(&mut resume_params, &context);
            process
                .send(&json!({
                    "id": "thread",
                    "method": "thread/resume",
                    "params": resume_params,
                }))
                .await?;
            let response = wait_for_response(process, "thread", sink, cancel).await?;
            effective_model = response
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(effective_model);
            (thread_id.to_owned(), response)
        }
        None => {
            let mut params = json!({
                "cwd": context.manifest.workspace,
                "approvalPolicy": controls.approval_policy,
                "approvalsReviewer": controls.approvals_reviewer,
                "sandbox": controls.sandbox_mode,
            });
            if let Some(model) = &prompt.model {
                params["model"] = Value::String(model.clone());
            }
            if let Some(effort) = &prompt.reasoning_effort {
                params["config"] = json!({ "model_reasoning_effort": effort });
            }
            if ephemeral {
                // No rollout file, no thread history rows.
                params["ephemeral"] = json!(true);
            }
            add_agent_mcp_config(&mut params, &context);
            add_instructions(&mut params, &context);
            process
                .send(&json!({
                    "id": "thread",
                    "method": "thread/start",
                    "params": params,
                }))
                .await?;
            let response = wait_for_response(process, "thread", sink, cancel).await?;
            effective_model = response
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(effective_model);
            let thread = response
                .pointer("/thread/id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    AppError::InvalidRequest(
                        "Codex thread/start response did not include a thread id".to_owned(),
                    )
                })?
                .to_owned();
            if ephemeral {
                disable_codex_memories(process, &thread, sink, cancel).await?;
                if super::types::private_context_lost(&context) {
                    super::types::journal_context_lost(sink, context.manifest.provider).await;
                }
            }
            (thread, response)
        }
    };

    // A resumed thread whose saved state is already current needs no write;
    // otherwise the caller saves it while `turn/start` is being sent.
    let saved = &context.provider_state;
    let state_to_save = (saved.native_session_id.as_deref() != Some(native_session_id.as_str())
        || !saved.recoverable
        || saved.last_error.is_some())
    .then(|| {
        let mut provider_state = context.provider_state;
        provider_state.native_session_id = Some(native_session_id.clone());
        provider_state.recoverable = true;
        provider_state.last_error = None;
        provider_state
    });

    Ok(PreparedThread {
        thread: native_session_id,
        model: effective_model,
        state: state_to_save,
        response,
    })
}

/// Keeps a private conversation's thread out of Codex's memories
/// (`thread/memoryMode/set`). A Codex that refuses the request (an older
/// version) still runs the turn: the thread is ephemeral and its state
/// database lives in the conversation's private folder.
async fn disable_codex_memories(
    process: &mut JsonLineProcess,
    thread: &str,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), AppError> {
    process
        .send(&json!({
            "id": "memory",
            "method": "thread/memoryMode/set",
            "params": { "threadId": thread, "mode": "disabled" },
        }))
        .await?;
    match wait_for_response(process, "memory", sink, cancel).await {
        Ok(_) => Ok(()),
        Err(AppError::TurnCancelled) => Err(AppError::TurnCancelled),
        Err(error) => {
            tracing::warn!(
                code = error.code(),
                "Codex did not disable memories for a private conversation's thread"
            );
            Ok(())
        }
    }
}

/// Adds TodeX's MCP servers to a `thread/start|resume` `config` override.
/// Adds an agent preset's system prompt to a `thread/start|resume`: Codex
/// keeps `developerInstructions` with the thread.
fn add_instructions(params: &mut Value, context: &DriverContext) {
    if let Some(instructions) = &context.instructions {
        params["developerInstructions"] = Value::String(instructions.text.clone());
    }
}

fn add_agent_mcp_config(params: &mut Value, context: &DriverContext) {
    let Some(launch) = &context.agent_mcp else {
        return;
    };
    if !params["config"].is_object() {
        params["config"] = json!({});
    }
    for (key, value) in super::mcp_injection::codex_configs(launch) {
        params["config"][key] = value;
    }
}

/// The settings a `thread/start|resume` applies; a thread prepared with
/// other ones (by a prewarm) reports them, not the turn's.
fn codex_thread_settings(prompt: &DriverPrompt) -> [Option<&str>; 7] {
    [
        prompt.model.as_deref(),
        prompt.reasoning_effort.as_deref(),
        prompt.permission_mode.as_deref(),
        prompt.work_mode.as_deref(),
        prompt.permission_profile.as_deref(),
        prompt.sandbox_mode.as_deref(),
        prompt.approval_policy.as_deref(),
    ]
}

/// `turn.configuration` for the first turn on a thread prepared with
/// `prepared_with`'s settings, from the `thread/start|resume` `response`.
/// When a prewarm prepared the thread with other settings, the response is
/// stale: the values this turn's `turn/start` overrides are reported
/// instead, as requested rather than provider-confirmed.
fn codex_configuration_event(
    response: &Value,
    prompt: &DriverPrompt,
    prepared_with: &DriverPrompt,
) -> Option<Value> {
    let mut effective = serde_json::Map::new();
    for key in [
        "model",
        "reasoningEffort",
        "approvalPolicy",
        "approvalsReviewer",
    ] {
        if let Some(value) = response.get(key).filter(|value| !value.is_null()) {
            effective.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(kind) = response.pointer("/sandbox/type").and_then(Value::as_str) {
        let mode = match kind {
            "readOnly" => "read-only",
            "workspaceWrite" => "workspace-write",
            "dangerFullAccess" => "danger-full-access",
            "externalSandbox" => "external-sandbox",
            _ => kind,
        };
        effective.insert("sandboxMode".to_owned(), json!(mode));
    }
    let mut source = "provider-confirmed";
    if codex_thread_settings(prompt) != codex_thread_settings(prepared_with) {
        source = "requested";
        if let Some(model) = &prompt.model {
            effective.insert("model".to_owned(), json!(model));
        }
        if let Some(effort) = &prompt.reasoning_effort {
            effective.insert("reasoningEffort".to_owned(), json!(effort));
        }
        if let Ok(controls) = resolve_execution_config(
            ProviderKind::Codex,
            prompt.permission_mode.as_deref(),
            prompt.work_mode.as_deref(),
            prompt.permission_profile.as_deref(),
            prompt.sandbox_mode.as_deref(),
            prompt.approval_policy.as_deref(),
        ) {
            for (key, value) in [
                ("approvalPolicy", controls.approval_policy),
                ("approvalsReviewer", controls.approvals_reviewer),
                ("sandboxMode", controls.sandbox_mode),
            ] {
                if let Some(value) = value {
                    effective.insert(key.to_owned(), json!(value));
                }
            }
        }
    }
    if effective.is_empty() {
        return None;
    }
    effective.insert("source".to_owned(), json!(source));
    Some(json!({
        "provider": "codex", "turnId": prompt.turn_id,
        "requested": { "permissionMode": prompt.permission_mode, "workMode": prompt.work_mode, "model": prompt.model, "reasoningEffort": prompt.reasoning_effort, "permissionProfile": prompt.permission_profile, "sandboxMode": prompt.sandbox_mode, "approvalPolicy": prompt.approval_policy },
        "effective": effective,
    }))
}

fn codex_sandbox_policy(mode: Option<&str>) -> Value {
    match mode {
        Some("read-only") => json!({ "type": "readOnly", "networkAccess": false }),
        Some("danger-full-access") => json!({ "type": "dangerFullAccess" }),
        _ => json!({ "type": "workspaceWrite", "networkAccess": false }),
    }
}

fn codex_prompt_input(prompt: &DriverPrompt) -> Vec<Value> {
    let mut input = Vec::new();
    if !prompt.text.is_empty() {
        input.push(json!({ "type": "text", "text": prompt.text }));
    }
    for content in &prompt.content {
        match content {
            super::types::DriverPromptContent::LocalImage { path } => {
                input.push(json!({ "type": "localImage", "path": path }))
            }
            super::types::DriverPromptContent::Image { data, mime_type } => input.push(json!({
                "type": "image",
                "url": format!("data:{mime_type};base64,{data}"),
            })),
            // The prompt text names the file; `mention` items select apps.
            super::types::DriverPromptContent::File { .. } => {}
        }
    }
    for skill in &prompt.skills {
        input.push(json!({
            "type": "skill",
            "name": skill.name,
            "path": skill.path,
        }));
    }
    input
}

async fn wait_for_response(
    process: &mut JsonLineProcess,
    request_id: &str,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
) -> Result<Value, AppError> {
    let mut deadline = tokio::time::Instant::now() + super::process::control_timeout()?;
    let mut response = None;
    let mut cancelled = false;
    let mut permission_requests =
        std::collections::HashMap::<String, (Value, String, Value, watch::Sender<bool>)>::new();
    let mut resolved_requests = std::collections::HashSet::<String>::new();
    let mut permissions = tokio::task::JoinSet::<(
        Value,
        String,
        Value,
        Result<super::types::PermissionDecision, AppError>,
    )>::new();
    loop {
        if permissions.is_empty() {
            if cancelled {
                return Err(AppError::TurnCancelled);
            }
            if let Some(response) = response.take() {
                return Ok(response);
            }
        }
        tokio::select! {
            _ = cancel.changed(), if !cancelled => {
                cancelled = true;
                for (key, (id, method, params, provider_cancel)) in &permission_requests {
                    if resolved_requests.insert(key.clone()) {
                        provider_cancel.send_replace(true);
                        process.send(&json!({"id":id,"result":cancelled_permission(method, params)})).await?;
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline), if permissions.is_empty() && !cancelled => {
                return Err(AppError::ProviderUnavailable(format!("Codex request {request_id} timed out")));
            }
            answer = permissions.join_next(), if !permissions.is_empty() => {
                if let Some(Ok((id, method, params, decision))) = answer {
                    let key = jsonrpc_id_key(&id)?;
                    permission_requests.remove(&key);
                    if !resolved_requests.remove(&key) {
                        let decision = decision?;
                        let result = codex_permission_response(&method, &params, decision);
                        process.send(&json!({"id":id,"result":result})).await?;
                        deadline = tokio::time::Instant::now() + super::process::control_timeout()?;
                    }
                }
            }
            message = process.read_frame() => {
                let Some(message) = sink.provider_frame(message?).await? else { return Err(provider_exit_error(process, "Codex app-server closed stdout").await); };
                if message.is_null() { continue; }
                if let Some(outcome) = CODEX_TURN_RPC.outcome(&message, request_id, request_id) {
                    response = Some(outcome?);
                    continue;
                }
                if message.get("method").and_then(Value::as_str) == Some("serverRequest/resolved") {
                    if let Some(id) = message.pointer("/params/requestId") {
                        let key = jsonrpc_id_key(id)?;
                        if let Some((_, _, _, provider_cancel)) = permission_requests.get(&key) {
                            resolved_requests.insert(key);
                            provider_cancel.send_replace(true);
                        }
                    }
                    continue;
                }
                if let (Some(id),Some(method)) = (message.get("id"),message.get("method").and_then(Value::as_str)) {
                    if is_codex_permission_method(method) {
                        let id = id.clone(); let method = method.to_owned(); let params = message.get("params").cloned().unwrap_or(Value::Null);
                        let key = jsonrpc_id_key(&id)?;
                        let (provider_cancel, mut provider_cancel_rx) = watch::channel(false);
                        permission_requests.insert(key, (id.clone(), method.clone(), params.clone(), provider_cancel));
                        let sink = sink.clone(); let mut cancel = cancel.clone();
                        permissions.spawn(async move {
                            let decision = sink.request_permission_with_provider_cancel(jsonrpc_id_text(&id).unwrap_or_default(), codex_permission_kind(&method,&params),
                                codex_permission_title(&method,&params),codex_permission_details(&method,&params),codex_permission_options(&method,&params),Some(&mut provider_cancel_rx),&mut cancel).await;
                            (id,method,params,decision)
                        });
                        continue;
                    }
                }
                handle_codex_message(process, message, sink, cancel, request_id).await?;
            }
        }
    }
}

pub(super) fn cancelled_permission(method: &str, params: &Value) -> Value {
    if method == "mcpServer/elicitation/request" {
        json!({"action":"cancel","content":null,"_meta":null})
    } else {
        codex_permission_response(
            method,
            params,
            super::types::PermissionDecision {
                outcome: PermissionOutcome::RejectOnce,
                option_id: None,
                data: None,
            },
        )
    }
}

async fn handle_codex_message(
    process: &mut JsonLineProcess,
    message: Value,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    turn_id: &str,
) -> Result<(), AppError> {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return Ok(());
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    if let Some(request_id) = message.get("id").cloned() {
        if is_codex_permission_method(method) {
            let decision = sink
                .request_permission(
                    jsonrpc_id_text(&request_id)?,
                    codex_permission_kind(method, &params),
                    codex_permission_title(method, &params),
                    codex_permission_details(method, &params),
                    codex_permission_options(method, &params),
                    cancel,
                )
                .await?;
            let result = codex_permission_response(method, &params, decision);
            process
                .send(&json!({ "id": request_id, "result": result }))
                .await?;
            return Ok(());
        }

        process
            .send(&codex_unhandled_request_reply(request_id, method))
            .await?;
        return Ok(());
    }

    if let Some(notice) = codex_notice_event(method, &params) {
        emit_codex_notice(sink, notice).await?;
        return Ok(());
    }
    if method == "item/autoApprovalReview/started" {
        // Its outcome (`completed`) is the notice; progress is not shown.
        return Ok(());
    }

    if matches!(method, "item/started" | "item/completed") {
        for (event_type, payload) in codex_activity_events(method, &params, turn_id) {
            sink.emit(event_type, payload).await?;
        }
        for payload in codex_completed_reasoning(method, &params, turn_id) {
            sink.emit("thought.completed", payload).await?;
        }
        if let Some((event_type, mut payload)) = codex_item_event(method, &params, turn_id) {
            payload["nativeTurnId"] = params.get("turnId").cloned().unwrap_or(Value::Null);
            payload["nativeSessionId"] = params.get("threadId").cloned().unwrap_or(Value::Null);
            sink.emit(event_type, payload).await?;
        } else {
            // New upstream item variants must survive even before a typed UI exists.
            sink.emit(
                "provider.event",
                json!({"provider":"codex", "providerMethod":method,
                "metadata":params, "turnId":turn_id}),
            )
            .await?;
        }
        return Ok(());
    }

    if method == "account/rateLimits/updated" {
        if let Some(quota) =
            codex_quota_snapshot(params.get("rateLimits").unwrap_or(&params), &params)
        {
            sink.emit("quota.updated", quota).await?;
        }
        return Ok(());
    }

    if method == "thread/name/updated" {
        if let Some(title) = params
            .get("threadName")
            .or_else(|| params.get("name"))
            .or_else(|| params.get("title"))
            .and_then(Value::as_str)
        {
            sink.apply_provider_title(title).await;
        }
        return Ok(());
    }

    if method == "thread/tokenUsage/updated" {
        if let Some(mut payload) = codex_usage_event(&params) {
            payload["turnId"] = json!(turn_id);
            payload["source"] = json!("provider");
            sink.emit("usage.updated", payload).await?;
        } else {
            sink.emit(
                "provider.event",
                json!({
                    "provider": "codex",
                    "providerMethod": method,
                    "metadata": params,
                }),
            )
            .await?;
        }
        return Ok(());
    }

    let (event_type, mut payload) = match method {
        "item/agentMessage/delta" => (
            "message.delta",
            json!({
                "role": "assistant",
                "delta": params.get("delta").cloned().unwrap_or(Value::Null),
                "provider": "codex",
                "block": codex_block(&params, "assistant_final", "delta", turn_id),
            }),
        ),
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => (
            "thought.delta",
            json!({
                "delta": params.get("delta").cloned().unwrap_or(Value::Null),
                "provider": "codex",
                "thought": params.get("delta"),
                "block": codex_reasoning_block(&params, method, "delta", turn_id),
            }),
        ),
        "thread/settings/updated" => (
            "turn.configuration",
            json!({"provider":"codex", "effective":{
                "model":params.pointer("/threadSettings/model"),
                "reasoningEffort":params.pointer("/threadSettings/effort"),
                "approvalPolicy":params.pointer("/threadSettings/approvalPolicy"),
                "source":"provider-confirmed","scope":"subsequent-turns"
            }}),
        ),
        "model/rerouted" => (
            "turn.configuration",
            json!({"provider":"codex","effective":{
                "model":params.get("toModel"),"source":"provider-confirmed","scope":"active-turn"
            }}),
        ),
        "turn/plan/updated" => ("plan.updated", super::plan::codex_plan_payload(&params)),
        "error" => (
            "provider.error",
            json!({ "provider": "codex", "error": params }),
        ),
        "turn/started" | "turn/completed" | "thread/started" => return Ok(()),
        _ => (
            "provider.event",
            json!({
                "provider": "codex",
                "providerMethod": method,
                "metadata": params,
            }),
        ),
    };
    payload["nativeTurnId"] = params.get("turnId").cloned().unwrap_or(Value::Null);
    payload["nativeSessionId"] = params.get("threadId").cloned().unwrap_or(Value::Null);
    match event_type {
        "message.delta" => {
            let key = codex_delta_key(&payload);
            sink.emit_delta_keyed(event_type, payload, key, CODEX_MESSAGE_TEXT)
                .await?
        }
        "thought.delta" => {
            let key = codex_delta_key(&payload);
            sink.emit_delta_keyed(event_type, payload, key, CODEX_THOUGHT_TEXT)
                .await?
        }
        _ => {
            sink.emit(event_type, payload).await?;
        }
    }
    Ok(())
}

/// Text fields of streamed Codex fragments; the rest of the payload (item
/// block, native turn) identifies the stream they merge within.
pub(super) const CODEX_MESSAGE_TEXT: &[&str] = &["/delta"];

/// Merge identity of a streamed Codex fragment: every field besides its
/// text (`provider` is constant).
pub(super) fn codex_delta_key(payload: &Value) -> String {
    serde_json::to_string(&(
        payload.get("role"),
        payload.get("block"),
        payload.get("nativeTurnId"),
        payload.get("nativeSessionId"),
    ))
    .unwrap_or_default()
}
const CODEX_THOUGHT_TEXT: &[&str] = &["/delta", "/thought"];

fn codex_usage_event(params: &Value) -> Option<Value> {
    let usage = params.get("tokenUsage")?.as_object()?;
    let total = codex_usage_breakdown(usage.get("total")?)?;
    let last = codex_usage_breakdown(usage.get("last")?)?;
    Some(json!({
        "provider": "codex",
        "turnId": params.get("turnId"),
        "usage": {
            "cumulative": total,
            "last": last,
        },
        "contextWindow": usage.get("modelContextWindow"),
    }))
}

/// Normalizes a Codex `RateLimitSnapshot` into the shared account-quota
/// payload. `extra` carries the surrounding response/notification fields —
/// `rateLimitsByLimitId`, `rateLimitResetCredits`, `accountId` — when present.
fn codex_quota_snapshot(snapshot: &Value, extra: &Value) -> Option<Value> {
    if !snapshot.is_object() {
        return None;
    }
    let mut windows = Vec::new();
    for id in ["primary", "secondary"] {
        if let Some(window) = snapshot.get(id).filter(|window| window.is_object()) {
            windows.push(json!({
                "id": id,
                "usedPercent": window.get("usedPercent"),
                "resetsAt": window.get("resetsAt"),
                "durationMins": window.get("windowDurationMins"),
            }));
        }
    }
    Some(json!({
        "provider": "codex",
        "scope": "account",
        "planType": snapshot.get("planType"),
        "windows": windows,
        "credits": snapshot.get("credits"),
        "buckets": extra.get("rateLimitsByLimitId"),
        "resetCredits": extra.get("rateLimitResetCredits"),
        "accountId": extra.get("accountId"),
        "raw": { "snapshot": snapshot, "extra": extra },
    }))
}

/// Reads the account rate limits on an ephemeral app-server, the same
/// short-lived pattern `discover_models` uses. Unsupported (older or
/// non-experimental) CLIs surface as an error the endpoint maps to
/// `unavailable`.
pub(crate) async fn fetch_codex_quota(binary: &str, workspace: &Path) -> Result<Value, AppError> {
    let mut spec = CommandSpec::new(binary, workspace);
    spec.args = vec![
        "app-server".to_owned(),
        "--listen".to_owned(),
        "stdio://".to_owned(),
    ];
    let mut process = JsonLineProcess::spawn(&spec).await?;
    let result = async {
        process.send(&codex_initialize_request()).await?;
        log_codex_server(&read_rpc_response(&mut process, "initialize").await?);
        process.send(&json!({"method":"initialized"})).await?;
        process
            .send(&json!({"id":"account","method":"account/read","params":{}}))
            .await?;
        let account = read_rpc_response(&mut process, "account").await.ok();
        process
            .send(&json!({"id":"rateLimits","method":"account/rateLimits/read","params":{}}))
            .await?;
        let rate_limits = read_rpc_response(&mut process, "rateLimits").await?;
        let mut quota = codex_quota_snapshot(
            rate_limits.get("rateLimits").unwrap_or(&rate_limits),
            &rate_limits,
        )
        .ok_or_else(|| {
            AppError::ProviderUnavailable("Codex returned no rate-limit snapshot".to_owned())
        })?;
        if let Some(account) = account {
            quota["account"] = account.get("account").cloned().unwrap_or(Value::Null);
        }
        Ok::<_, AppError>(quota)
    }
    .await;
    process.terminate().await;
    result
}

fn codex_usage_breakdown(value: &Value) -> Option<Value> {
    let usage = value.as_object()?;
    Some(json!({
        "total": usage.get("totalTokens"),
        "input": usage.get("inputTokens"),
        "cacheRead": usage.get("cachedInputTokens"),
        "cacheWrite": usage.get("cacheWriteInputTokens"),
        "output": usage.get("outputTokens"),
        "reasoningOutput": usage.get("reasoningOutputTokens"),
    }))
}

fn codex_activity_events(
    method: &str,
    params: &Value,
    turn_id: &str,
) -> Vec<(&'static str, Value)> {
    let Some(item) = params.get("item") else {
        return Vec::new();
    };
    match item.get("type").and_then(Value::as_str) {
        Some("subAgentActivity") => {
            let event = match item.get("kind").and_then(Value::as_str) {
                Some("started") => "subagent.started",
                Some("completed") => "subagent.completed",
                Some("interrupted") => "subagent.cancelled",
                _ => "subagent.updated",
            };
            vec![(event, json!({"provider":"codex","turnId":turn_id,
                "subagentId":item.get("agentThreadId"), "title":item.get("agentPath"),
                "source":"provider", "providerItemId":item.get("id")}))]
        }
        Some("contextCompaction") => vec![(if method == "item/started" { "compaction.started" } else { "compaction.completed" },
            json!({ "provider": "codex", "turnId": turn_id, "compactionId": item.get("id"), "source": "provider" }))],
        Some("collabAgentToolCall") => item.get("receiverThreadIds").and_then(Value::as_array).into_iter().flatten().filter_map(|id| {
            let id = id.as_str()?;
            let state = item.get("agentsStates").and_then(|states| states.get(id));
            let status = state.and_then(|state| state.get("status")).and_then(Value::as_str);
            let event = match status {
                Some("completed") => "subagent.completed",
                Some("errored" | "notFound") => "subagent.failed",
                Some("interrupted" | "shutdown") => "subagent.cancelled",
                Some("pendingInit") => "subagent.started",
                _ => "subagent.updated",
            };
            Some((event, json!({ "provider": "codex", "turnId": turn_id, "subagentId": id, "parentId": item.get("senderThreadId"), "title": item.get("tool"), "task": item.get("prompt"), "status": status, "result": state.and_then(|state| state.get("message")), "source": "provider", "providerItemId": item.get("id") })))
        }).collect(),
        _ => Vec::new(),
    }
}

fn codex_item_event(method: &str, params: &Value, turn_id: &str) -> Option<(&'static str, Value)> {
    let item = params.get("item")?;
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
    if matches!(item_type, "agentMessage" | "agent_message") {
        let completed = method == "item/completed";
        return Some((
            if completed {
                "message.completed"
            } else {
                "message.created"
            },
            json!({
                "provider":"codex", "role":"assistant", "message":item,
                "block": codex_block(params, if item.get("phase").and_then(Value::as_str) == Some("commentary") {
                    "assistant_progress"
                } else { "assistant_final" }, if completed { "completed" } else { "started" }, turn_id),
            }),
        ));
    }
    if matches!(item_type, "reasoning" | "reasoningItem" | "reasoning_item") {
        // Preserve authoritative summary/content without merging the two streams.
        return Some((
            "provider.event",
            json!({"provider":"codex", "providerMethod":method,
            "metadata":params, "turnId":turn_id}),
        ));
    }
    if !is_codex_tool_item(item_type) {
        return None;
    }
    let (event_type, phase) = if method == "item/completed" {
        ("tool.completed", "completed")
    } else {
        ("tool.started", "started")
    };
    Some((
        event_type,
        json!({
            "provider": "codex",
            "item": item,
            "block": codex_block(params, "tool", phase, turn_id),
        }),
    ))
}

fn is_codex_tool_item(item_type: &str) -> bool {
    matches!(
        item_type,
        "commandExecution"
            | "command_execution"
            | "fileChange"
            | "file_change"
            | "mcpToolCall"
            | "mcp_tool_call"
            | "dynamicToolCall"
            | "dynamic_tool_call"
            | "webSearch"
            | "web_search"
            | "collabAgentToolCall"
            | "collab_agent_tool_call"
            | "imageGeneration"
            | "functionCallOutput"
            | "sleep"
            | "subAgentActivity"
            | "enteredReviewMode"
            | "exitedReviewMode"
    )
}

fn codex_block(params: &Value, category: &str, phase: &str, fallback_turn_id: &str) -> Value {
    let item = params.get("item").unwrap_or(&Value::Null);
    let id = item
        .get("id")
        .or_else(|| params.get("itemId"))
        .or_else(|| params.get("item_id"))
        .and_then(Value::as_str)
        .unwrap_or("current");
    json!({
        "category": category,
        "id": id,
        "turnId": fallback_turn_id,
        "phase": phase,
    })
}

fn codex_completed_reasoning(method: &str, params: &Value, turn_id: &str) -> Vec<Value> {
    if method != "item/completed"
        || params.pointer("/item/type").and_then(Value::as_str) != Some("reasoning")
    {
        return Vec::new();
    }
    let mut events = Vec::new();
    for (field, index_key, native_method) in [
        ("summary", "summaryIndex", "item/reasoning/summaryTextDelta"),
        ("content", "contentIndex", "item/reasoning/textDelta"),
    ] {
        for (index, text) in params
            .get("item")
            .and_then(|item| item.get(field))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            if let Some(text) = text.as_str() {
                let mut params = params.clone();
                params[index_key] = json!(index);
                events.push(json!({"provider":"codex", "thought":text,
                    "block":codex_reasoning_block(&params,native_method,"completed",turn_id)}));
            }
        }
    }
    events
}

fn codex_reasoning_block(params: &Value, method: &str, phase: &str, turn_id: &str) -> Value {
    let mut block = codex_block(params, "reasoning", phase, turn_id);
    let (source, index) = if method == "item/reasoning/summaryTextDelta" {
        ("summary", params.get("summaryIndex"))
    } else {
        ("content", params.get("contentIndex"))
    };
    block["id"] = json!(format!(
        "{}:{source}:{}",
        block["id"].as_str().unwrap_or("current"),
        index.and_then(Value::as_i64).unwrap_or(0)
    ));
    block["contentIndex"] = index.cloned().unwrap_or(json!(0));
    block["source"] = json!(source);
    block
}

fn is_codex_permission_method(method: &str) -> bool {
    matches!(
        method,
        "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/permissions/requestApproval"
            | "item/tool/requestUserInput"
            | "mcpServer/elicitation/request"
    )
}

/// `_meta` of an elicitation Codex raises to approve an MCP tool call (rather
/// than a form an MCP server asks the user to fill).
fn codex_mcp_tool_approval<'a>(method: &str, params: &'a Value) -> Option<&'a Value> {
    (method == "mcpServer/elicitation/request")
        .then(|| params.get("_meta"))
        .flatten()
        .filter(|meta| meta["codex_approval_kind"] == "mcp_tool_call")
}

/// Codex only honours a remembered approval it offered in `_meta.persist`.
/// `always` is not offered: Codex would write it into the user's own
/// `config.toml`.
fn codex_mcp_tool_approval_persists(meta: &Value) -> bool {
    meta["persist"]
        .as_array()
        .is_some_and(|scopes| scopes.iter().any(|scope| scope == "session"))
}

fn codex_permission_kind(method: &str, params: &Value) -> &'static str {
    // Shown as a regular tool approval: clients render `elicitation` as a
    // form with only Submit and Decline.
    if codex_mcp_tool_approval(method, params).is_some() {
        return "tool";
    }
    match method {
        "item/commandExecution/requestApproval" => "command",
        "item/fileChange/requestApproval" => "file_change",
        "item/permissions/requestApproval" => "permissions",
        "item/tool/requestUserInput" => "user_input",
        "mcpServer/elicitation/request" => "elicitation",
        _ => "unknown",
    }
}

fn codex_permission_title(method: &str, params: &Value) -> String {
    params
        .get("reason")
        .or_else(|| params.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(match method {
            "item/commandExecution/requestApproval" => "Allow command execution?",
            "item/fileChange/requestApproval" => "Allow file changes?",
            "item/permissions/requestApproval" => "Grant additional permissions?",
            "item/tool/requestUserInput" => "Codex needs input",
            _ => "Provider permission request",
        })
        .to_owned()
}

/// Request details for clients: the raw request, plus for an MCP tool
/// approval the `tool_name` / `input` fields tool approval cards show.
fn codex_permission_details(method: &str, params: &Value) -> Value {
    let Some(meta) = codex_mcp_tool_approval(method, params) else {
        return params.clone();
    };
    let mut details = params.clone();
    // Computer Use sends the action (`get_app_state`) as `tool_name`.
    if let Some(name) = ["tool_title", "tool_name"]
        .into_iter()
        .find_map(|key| meta[key].as_str().filter(|name| !name.is_empty()))
    {
        details["tool_name"] = json!(name);
    }
    if meta["tool_params"].is_object() {
        details["input"] = meta["tool_params"].clone();
    }
    details
}

fn codex_permission_options(method: &str, params: &Value) -> Value {
    if let Some(meta) = codex_mcp_tool_approval(method, params) {
        let mut options =
            vec![json!({ "id": "allow_once", "kind": "allow_once", "name": "Allow once" })];
        if codex_mcp_tool_approval_persists(meta) {
            options.push(
                json!({ "id": "allow_always", "kind": "allow_always", "name": "Allow for session" }),
            );
        }
        options.push(json!({ "id": "reject_once", "kind": "reject_once", "name": "Reject" }));
        return Value::Array(options);
    }
    if method == "mcpServer/elicitation/request" {
        return json!([
            {"id":"answer", "kind":"answer", "name":"Submit"},
            {"id":"reject_once", "kind":"reject_once", "name":"Decline"}
        ]);
    }
    if method == "item/tool/requestUserInput" {
        return json!([{ "id": "answer", "kind": "answer", "name": "Answer" }]);
    }
    if let Some(options) = codex_offered_options(params) {
        return Value::Array(options);
    }
    let mut options = json!([
        { "id": "allow_once", "kind": "allow_once", "name": "Allow once" },
        { "id": "allow_always", "kind": "allow_always", "name": "Allow for session" },
        { "id": "reject_once", "kind": "reject_once", "name": "Reject" }
    ]);
    if matches!(
        method,
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
    ) {
        options
            .as_array_mut()
            .expect("permission options array")
            .push(
                json!({ "id": "abort_turn", "kind": "abort_turn", "name": "Reject and stop turn" }),
            );
    }
    options
}

/// The options for the decisions an approval request offers
/// (`availableDecisions`, in Codex's order). Amendment decisions, which
/// write lasting rules into the user's Codex config, are not offered.
/// `None` (the fixed options apply) when the request lists none, lists one
/// TodeX does not know, or leaves no way to refuse.
fn codex_offered_options(params: &Value) -> Option<Vec<Value>> {
    let decisions = params.get("availableDecisions")?.as_array()?;
    let mut options = Vec::new();
    for decision in decisions {
        let option = match decision {
            Value::String(name) => match name.as_str() {
                "accept" => {
                    json!({ "id": "allow_once", "kind": "allow_once", "name": "Allow once" })
                }
                "acceptForSession" => {
                    json!({ "id": "allow_always", "kind": "allow_always", "name": "Allow for session" })
                }
                "decline" => {
                    json!({ "id": "reject_once", "kind": "reject_once", "name": "Reject" })
                }
                "cancel" => {
                    json!({ "id": "abort_turn", "kind": "abort_turn", "name": "Reject and stop turn" })
                }
                _ => return codex_unknown_decisions(decisions),
            },
            Value::Object(amendment)
                if amendment.len() == 1
                    && (amendment.contains_key("acceptWithExecpolicyAmendment")
                        || amendment.contains_key("applyNetworkPolicyAmendment")) =>
            {
                continue
            }
            _ => return codex_unknown_decisions(decisions),
        };
        if !options.contains(&option) {
            options.push(option);
        }
    }
    let refusable = options
        .iter()
        .any(|option| matches!(option["kind"].as_str(), Some("reject_once" | "abort_turn")));
    refusable.then_some(options)
}

fn codex_unknown_decisions(decisions: &[Value]) -> Option<Vec<Value>> {
    tracing::warn!(
        count = decisions.len(),
        "Codex offered approval decisions TodeX does not know; showing the default options"
    );
    None
}

/// Whether the request lets the user decline and continue the turn. A
/// request that offers only `cancel` must not be answered `decline`.
fn codex_declines_continue(params: &Value) -> bool {
    params
        .get("availableDecisions")
        .and_then(Value::as_array)
        .is_none_or(|decisions| {
            decisions.iter().any(|decision| decision == "decline")
                || !decisions.iter().any(|decision| decision == "cancel")
        })
}

fn codex_permission_response(
    method: &str,
    params: &Value,
    decision: super::types::PermissionDecision,
) -> Value {
    if let Some(meta) = codex_mcp_tool_approval(method, params) {
        return match decision.outcome {
            PermissionOutcome::AllowAlways if codex_mcp_tool_approval_persists(meta) => {
                json!({"action":"accept", "content":{}, "_meta":{"persist":"session"}})
            }
            PermissionOutcome::AllowOnce
            | PermissionOutcome::AllowAlways
            | PermissionOutcome::Answer => {
                json!({"action":"accept", "content":{}, "_meta":null})
            }
            PermissionOutcome::AbortTurn => {
                json!({"action":"cancel", "content":null, "_meta":null})
            }
            PermissionOutcome::RejectOnce | PermissionOutcome::RejectAlways => {
                json!({"action":"decline", "content":null, "_meta":null})
            }
        };
    }
    if method == "mcpServer/elicitation/request" {
        return match decision.outcome {
            PermissionOutcome::Answer => {
                let content = if params.get("mode").and_then(Value::as_str) == Some("url") {
                    Value::Null
                } else {
                    decision.data.unwrap_or(Value::Null)
                };
                json!({"action":"accept", "content":content, "_meta":null})
            }
            PermissionOutcome::AbortTurn => {
                json!({"action":"cancel", "content":null, "_meta":null})
            }
            _ => json!({"action":"decline", "content":null, "_meta":null}),
        };
    }
    if method == "item/tool/requestUserInput" {
        return decision.data.unwrap_or_else(|| json!({ "answers": {} }));
    }
    if method == "item/permissions/requestApproval" {
        return match decision.outcome {
            PermissionOutcome::AllowOnce | PermissionOutcome::AllowAlways => json!({
                "permissions": params.get("permissions").cloned().unwrap_or_else(|| json!({})),
                "scope": if matches!(decision.outcome, PermissionOutcome::AllowAlways) { "session" } else { "turn" },
            }),
            _ => json!({ "permissions": {}, "scope": "turn" }),
        };
    }
    let decision = match decision.outcome {
        PermissionOutcome::AllowAlways => "acceptForSession",
        PermissionOutcome::AllowOnce => "accept",
        PermissionOutcome::Answer => "decline",
        PermissionOutcome::AbortTurn => "cancel",
        PermissionOutcome::RejectOnce | PermissionOutcome::RejectAlways
            if codex_declines_continue(params) =>
        {
            "decline"
        }
        PermissionOutcome::RejectOnce | PermissionOutcome::RejectAlways => "cancel",
    };
    json!({ "decision": decision })
}

fn turn_completion_status<'a>(
    message: &'a Value,
    native_turn_id: Option<&str>,
) -> Result<Option<&'a str>, AppError> {
    if message.get("method").and_then(Value::as_str) != Some("turn/completed") {
        return Ok(None);
    }
    if native_turn_id.is_some_and(|expected| {
        message.pointer("/params/turn/id").and_then(Value::as_str) != Some(expected)
    }) {
        return Ok(None);
    }
    let status = message
        .pointer("/params/turn/status")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AppError::ProviderUnavailable(
                "Codex turn/completed notification did not include a status".to_owned(),
            )
        })?;
    if !matches!(status, "completed" | "interrupted" | "failed") {
        return Err(AppError::ProviderUnavailable(format!(
            "Codex turn/completed notification used unknown status '{status}'"
        )));
    }
    Ok(Some(status))
}

fn codex_turn_failure(message: &Value) -> AppError {
    let detail = message
        .pointer("/params/turn/error/message")
        .or_else(|| message.pointer("/params/turn/error"))
        .map(safe_error_text)
        .unwrap_or_else(|| "Codex turn failed".to_owned());
    AppError::ProviderUnavailable(detail)
}

fn jsonrpc_id_key(id: &Value) -> Result<String, AppError> {
    match id {
        Value::String(_) | Value::Number(_) => Ok(id.to_string()),
        _ => Err(AppError::InvalidRequest(
            "Codex request id must be a string or number".to_owned(),
        )),
    }
}

fn jsonrpc_id_text(id: &Value) -> Result<String, AppError> {
    match id {
        Value::String(value) => Ok(value.clone()),
        Value::Number(value) => Ok(value.to_string()),
        _ => Err(AppError::InvalidRequest(
            "Codex request id must be a string or number".to_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::conversation::redact_secrets;
    use crate::provider::types::{DriverPromptContent, DriverSkill};

    #[cfg(unix)]
    #[tokio::test]
    async fn streamed_text_merges_per_item_and_flushes_before_item_events() {
        use crate::conversation::{ConversationEventHub, ConversationManifest, ConversationStore};
        use crate::provider::types::PermissionBroker;

        let root = std::env::temp_dir().join(format!(
            "todex-codex-deltas-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let store = ConversationStore::new(root.join("data")).await.unwrap();
        let manifest = store
            .create(ConversationManifest::new(
                ProviderKind::Codex,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let sink = DriverEventSink::new(
            store.clone(),
            ConversationEventHub::default(),
            PermissionBroker::default(),
            &manifest.id,
        )
        .with_turn_id("turn-1");
        let mut process = JsonLineProcess::spawn(&CommandSpec::new("/bin/cat", &root))
            .await
            .unwrap();
        let (_tx, mut cancel) = watch::channel(false);
        let notify = |method: &str, params: Value| json!({"method": method, "params": params});
        for message in [
            notify(
                "item/reasoning/summaryTextDelta",
                json!({"itemId":"r1","summaryIndex":0,"delta":"think ","turnId":"n1","threadId":"th"}),
            ),
            notify(
                "item/reasoning/summaryTextDelta",
                json!({"itemId":"r1","summaryIndex":0,"delta":"hard","turnId":"n1","threadId":"th"}),
            ),
            notify(
                "item/reasoning/summaryTextDelta",
                json!({"itemId":"r1","summaryIndex":1,"delta":"next","turnId":"n1","threadId":"th"}),
            ),
            notify(
                "item/agentMessage/delta",
                json!({"itemId":"m1","delta":"Hel","turnId":"n1","threadId":"th"}),
            ),
            notify(
                "item/agentMessage/delta",
                json!({"itemId":"m1","delta":"lo","turnId":"n1","threadId":"th"}),
            ),
            notify(
                "item/agentMessage/delta",
                json!({"itemId":"m2","delta":"Bye","turnId":"n1","threadId":"th"}),
            ),
            notify(
                "item/completed",
                json!({"item":{"id":"m2","type":"agentMessage","text":"Bye"},"turnId":"n1","threadId":"th"}),
            ),
        ] {
            handle_codex_message(&mut process, message, &sink, &mut cancel, "turn-1")
                .await
                .unwrap();
        }

        let history = store.complete_history(&manifest.id).await.unwrap();
        let deltas: Vec<_> = history
            .iter()
            .filter(|event| event.event_type.ends_with(".delta"))
            .map(|event| {
                (
                    event.event_type.as_str(),
                    event.payload["block"]["id"].clone(),
                    event.payload["delta"].clone(),
                )
            })
            .collect();
        assert_eq!(
            deltas,
            [
                ("thought.delta", json!("r1:summary:0"), json!("think hard")),
                ("thought.delta", json!("r1:summary:1"), json!("next")),
                ("message.delta", json!("m1"), json!("Hello")),
                ("message.delta", json!("m2"), json!("Bye")),
            ]
        );
        // Reasoning renders from `thought`, which must carry the same text.
        assert_eq!(history[0].payload["thought"], "think hard");
        assert!(!history.last().unwrap().event_type.ends_with(".delta"));
        let sequences: Vec<_> = history.iter().map(|event| event.sequence).collect();
        assert_eq!(sequences, (1..=history.len() as u64).collect::<Vec<_>>());
        process.terminate().await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn codex_items_keep_phase_metadata_and_unknown_payloads() {
        let commentary = json!({"item":{"id":"m1","type":"agentMessage","phase":"commentary","text":"working","questions":[{"id":"q"}]}});
        let (_, event) = codex_item_event("item/completed", &commentary, "turn").unwrap();
        assert_eq!(event["block"]["category"], "assistant_progress");
        assert_eq!(event["message"]["questions"][0]["id"], "q");
        let image = json!({"item":{"id":"img","type":"imageGeneration","status":"completed","result":"/tmp/image.png"}});
        assert_eq!(
            codex_item_event("item/completed", &image, "turn")
                .unwrap()
                .1["item"],
            image["item"]
        );
        let summary = codex_reasoning_block(
            &json!({"itemId":"r","summaryIndex":1}),
            "item/reasoning/summaryTextDelta",
            "delta",
            "turn",
        );
        let raw = codex_reasoning_block(
            &json!({"itemId":"r","contentIndex":1}),
            "item/reasoning/textDelta",
            "delta",
            "turn",
        );
        assert_ne!(summary["id"], raw["id"]);
        assert_eq!(summary["contentIndex"], 1);
    }

    #[test]
    fn elicitation_maps_form_answers_and_rejection_to_upstream_shape() {
        assert!(is_codex_permission_method("mcpServer/elicitation/request"));
        assert_eq!(
            codex_permission_kind("mcpServer/elicitation/request", &Value::Null),
            "elicitation"
        );
        let response = codex_permission_response(
            "mcpServer/elicitation/request",
            &json!({"mode":"form","requestedSchema":{"type":"object"}}),
            super::super::types::PermissionDecision {
                outcome: PermissionOutcome::Answer,
                option_id: Some("answer".into()),
                data: Some(json!({"name":"Ada"})),
            },
        );
        assert_eq!(
            response,
            json!({"action":"accept","content":{"name":"Ada"},"_meta":null})
        );
        let rejected = codex_permission_response(
            "mcpServer/elicitation/request",
            &Value::Null,
            super::super::types::PermissionDecision {
                outcome: PermissionOutcome::RejectOnce,
                option_id: Some("reject_once".into()),
                data: None,
            },
        );
        assert_eq!(rejected["action"], "decline");
        assert!(rejected["content"].is_null());
    }

    #[test]
    fn agent_message_completion_is_not_emitted_as_a_tool() {
        let params = json!({ "item": { "type": "agentMessage", "text": "done" } });
        assert_eq!(
            codex_item_event("item/started", &params, "turn-1")
                .unwrap()
                .0,
            "message.created"
        );
        let (event_type, payload) = codex_item_event("item/completed", &params, "turn-1").unwrap();
        assert_eq!(event_type, "message.completed");
        assert_eq!(payload["message"]["text"], "done");
    }

    #[test]
    fn token_usage_notification_is_normalized_without_secret_like_keys() {
        let mut payload = codex_usage_event(&json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "tokenUsage": {
                "total": {
                    "totalTokens": 210,
                    "inputTokens": 120,
                    "cachedInputTokens": 30,
                    "cacheWriteInputTokens": 10,
                    "outputTokens": 40,
                    "reasoningOutputTokens": 8
                },
                "last": {
                    "totalTokens": 70,
                    "inputTokens": 40,
                    "cachedInputTokens": 10,
                    "cacheWriteInputTokens": 0,
                    "outputTokens": 20,
                    "reasoningOutputTokens": 5
                },
                "modelContextWindow": 200000
            }
        }))
        .unwrap();
        redact_secrets(&mut payload);

        assert_eq!(payload["provider"], "codex");
        assert_eq!(payload["turnId"], "turn-1");
        assert_eq!(payload["usage"]["cumulative"]["total"], 210);
        assert_eq!(payload["usage"]["last"]["input"], 40);
        assert_eq!(payload["usage"]["last"]["cacheRead"], 10);
        assert_eq!(payload["usage"]["last"]["output"], 20);
        assert_eq!(payload["usage"]["last"]["reasoningOutput"], 5);
        assert_eq!(payload["contextWindow"], 200000);
        assert!(!payload.to_string().to_ascii_lowercase().contains("token"));
    }

    #[test]
    fn rate_limits_read_response_normalizes_to_quota() {
        let response = json!({
            "rateLimits": {
                "limitId": "codex",
                "primary": {
                    "usedPercent": 2,
                    "windowDurationMins": 43200,
                    "resetsAt": 1792694011
                },
                "secondary": null,
                "credits": { "hasCredits": false, "unlimited": false, "balance": null },
                "planType": "pro"
            },
            "rateLimitsByLimitId": { "codex": { "limitId": "codex" } },
            "accountId": "acct-1"
        });

        let quota = codex_quota_snapshot(&response["rateLimits"], &response).unwrap();
        assert_eq!(quota["provider"], "codex");
        assert_eq!(quota["scope"], "account");
        assert_eq!(quota["planType"], "pro");
        assert_eq!(quota["windows"].as_array().unwrap().len(), 1);
        assert_eq!(quota["windows"][0]["usedPercent"], 2);
        assert_eq!(quota["windows"][0]["durationMins"], 43200);
        assert_eq!(quota["buckets"]["codex"]["limitId"], "codex");
        assert_eq!(quota["accountId"], "acct-1");

        // Notification params nest the snapshot under `rateLimits`.
        let notification = codex_quota_snapshot(&response["rateLimits"], &json!({})).unwrap();
        assert_eq!(notification["windows"][0]["resetsAt"], 1792694011);
        assert!(codex_quota_snapshot(&json!(null), &json!({})).is_none());
    }

    #[test]
    fn command_item_keeps_tool_lifecycle() {
        let params = json!({ "item": { "type": "commandExecution", "command": "pwd" } });
        assert_eq!(
            codex_item_event("item/started", &params, "turn-1")
                .unwrap()
                .0,
            "tool.started"
        );
        assert_eq!(
            codex_item_event("item/completed", &params, "turn-1")
                .unwrap()
                .0,
            "tool.completed"
        );
    }

    #[test]
    fn user_message_item_is_not_emitted_as_a_tool() {
        let params = json!({ "item": { "type": "userMessage", "content": [] } });
        assert!(codex_item_event("item/started", &params, "turn-1").is_none());
        assert!(codex_item_event("item/completed", &params, "turn-1").is_none());
    }

    #[test]
    fn image_view_item_is_not_emitted_as_a_tool() {
        let params = json!({
            "item": { "type": "imageView", "path": "/tmp/image.png" }
        });
        assert!(codex_item_event("item/started", &params, "turn-1").is_none());
        assert!(codex_item_event("item/completed", &params, "turn-1").is_none());
    }

    #[test]
    fn block_metadata_keeps_provider_item_identity() {
        let block = codex_block(
            &json!({ "turnId": "turn-1", "item": { "id": "item-2" } }),
            "tool",
            "completed",
            "fallback-turn",
        );
        assert_eq!(block["category"], "tool");
        assert_eq!(block["id"], "item-2");
        assert_eq!(block["turnId"], "fallback-turn");
        assert_eq!(block["phase"], "completed");
    }

    #[test]
    fn request_ids_accept_strings_and_numbers_without_quoting() {
        assert!(id_matches(&json!({ "id": "42" }), "42"));
        assert!(id_matches(&json!({ "id": 42 }), "42"));
        assert_eq!(jsonrpc_id_text(&json!("request-1")).unwrap(), "request-1");
        assert_eq!(jsonrpc_id_text(&json!(42)).unwrap(), "42");
        assert!(jsonrpc_id_text(&Value::Null).is_err());
    }

    #[test]
    fn turn_terminal_status_is_authoritative_and_turn_scoped() {
        let failed = json!({
            "method": "turn/completed",
            "params": { "turn": { "id": "turn-1", "status": "failed", "error": "boom" } }
        });
        assert_eq!(
            turn_completion_status(&failed, Some("turn-1")).unwrap(),
            Some("failed")
        );
        assert!(turn_completion_status(&failed, Some("turn-2"))
            .unwrap()
            .is_none());
        assert!(codex_turn_failure(&failed).to_string().contains("boom"));

        let interrupted = json!({
            "method": "turn/completed",
            "params": { "turn": { "id": "turn-1", "status": "interrupted" } }
        });
        assert_eq!(
            turn_completion_status(&interrupted, Some("turn-1")).unwrap(),
            Some("interrupted")
        );

        let missing_status = json!({
            "method": "turn/completed",
            "params": { "turn": { "id": "turn-1" } }
        });
        assert!(turn_completion_status(&missing_status, Some("turn-1")).is_err());
    }

    #[test]
    fn typed_prompt_content_maps_to_codex_input_items() {
        let prompt = DriverPrompt {
            turn_id: "turn-1".to_owned(),
            text: "inspect these".to_owned(),
            content: vec![
                DriverPromptContent::LocalImage {
                    path: PathBuf::from("/workspace/image.png"),
                },
                DriverPromptContent::File {
                    path: PathBuf::from("/workspace/readme.md"),
                },
            ],
            skills: vec![DriverSkill {
                name: "review".to_owned(),
                path: PathBuf::from("/skills/review/SKILL.md"),
                content: "unused by the native item".to_owned(),
            }],
            model: None,
            reasoning_effort: None,
            permission_mode: None,
            work_mode: None,
            permission_profile: None,
            sandbox_mode: None,
            approval_policy: None,
            after_plan: None,
            replan: None,
        };
        let input = codex_prompt_input(&prompt);
        assert_eq!(input[0]["type"], "text");
        assert_eq!(input[1]["type"], "localImage");
        assert_eq!(input[2]["type"], "skill");
        assert_eq!(input.len(), 3);
    }
    #[test]
    fn sandbox_wire_and_answer_rejection_match_protocol() {
        assert_eq!(
            super::codex_sandbox_policy(Some("read-only"))["type"],
            "readOnly"
        );
        assert_eq!(
            super::codex_sandbox_policy(Some("danger-full-access"))["type"],
            "dangerFullAccess"
        );
        let response = super::codex_permission_response(
            "item/commandExecution/requestApproval",
            &json!({}),
            super::super::types::PermissionDecision {
                outcome: super::PermissionOutcome::Answer,
                option_id: None,
                data: None,
            },
        );
        assert_eq!(response["decision"], "decline");
    }

    #[test]
    fn native_activity_keeps_child_identity_and_independent_status() {
        let events = super::codex_activity_events(
            "item/completed",
            &json!({"item": {"type":"collabAgentToolCall", "id":"tool", "senderThreadId":"parent", "receiverThreadIds":["child"], "status":"completed", "agentsStates":{"child":{"status":"running"}}}}),
            "turn",
        );
        assert_eq!(events[0].0, "subagent.updated");
        assert_eq!(events[0].1["subagentId"], "child");
        assert_eq!(events[0].1["parentId"], "parent");
        assert_eq!(
            super::codex_activity_events(
                "item/completed",
                &json!({"item":{"type":"contextCompaction","id":"compact"}}),
                "turn"
            )[0]
            .0,
            "compaction.completed"
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn model_catalog_follows_pages_and_respects_input_modalities() {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("todex-codex-models-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let script = root.join("fake-codex");
        tokio::fs::write(&script, r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '{"id":"initialize","result":{}}\n' ;;
    *'"cursor":null'*) printf '{"id":"models","result":{"data":[{"model":"text-model","displayName":"Text","inputModalities":["text"],"supportedReasoningEfforts":[{"reasoningEffort":"low"}],"defaultReasoningEffort":"low"}],"nextCursor":"next-page"}}\n' ;;
    *'"cursor":"next-page"'*) printf '{"id":"models","result":{"data":[{"model":"image-model","displayName":"Vision","inputModalities":["text","image"],"supportedReasoningEfforts":[{"reasoningEffort":"high"}],"defaultReasoningEffort":"high"}],"nextCursor":null}}\n' ;;
  esac
done
"#).await.unwrap();
        tokio::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
            .await
            .unwrap();
        let driver = CodexDriver {
            binary: script.display().to_string(),
            sessions: runtime::Sessions::new(),
            control_probe: ControlProbeCache::default(),
            models: CatalogCache::new(ProviderKind::Codex, PROFILE.discovery_cache_ttl),
        };
        let catalog = driver.discover_models(&root).await.unwrap();
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog[0].image_input, Some(false));
        assert_eq!(catalog[1].image_input, Some(true));
        assert_eq!(catalog[1].default_reasoning_effort.as_deref(), Some("high"));
        assert!(matches!(
            driver.descriptor().capabilities.image_input_mode,
            ImageInputMode::Model
        ));
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_wire_preserves_controls_resume_fork_and_compact() {
        use crate::conversation::{
            ConversationEventHub, ConversationManifest, ConversationStore, ProviderState,
        };
        use crate::provider::types::PermissionBroker;
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("todex-codex-wire-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let root = tokio::fs::canonicalize(root).await.unwrap();
        let script = root.join("fake-codex");
        tokio::fs::write(&script, r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> wire.jsonl
  id=$(printf '%s' "$line" | /usr/bin/sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) printf '{"id":"%s","result":{}}\n' "$id" ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*) printf '{"id":"%s","result":{"thread":{"id":"native"},"model":"fixture-model"}}\n' "$id" ;;
    *'"method":"turn/start"'*)
      printf '{"id":"%s","result":{"turn":{"id":"native-turn"}}}\n' "$id"
      printf '{"method":"turn/completed","params":{"threadId":"native","turn":{"id":"native-turn","status":"completed"}}}\n' ;;
    *'"method":"thread/fork"'*) printf '{"id":"%s","result":{"thread":{"id":"forked"}}}\n' "$id" ;;
    *'"method":"thread/compact/start"'*)
      printf '{"method":"item/completed","params":{"threadId":"native","item":{"type":"contextCompaction","id":"compact-item"}}}\n'
      printf '{"id":"%s","result":{}}\n' "$id" ;;
  esac
done
"#).await.unwrap();
        tokio::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
            .await
            .unwrap();
        let store = ConversationStore::new(root.join("data")).await.unwrap();
        let manifest = store
            .create(ConversationManifest::new(
                ProviderKind::Codex,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let sink = DriverEventSink::new(
            store,
            ConversationEventHub::default(),
            PermissionBroker::default(),
            manifest.id.clone(),
        );
        let driver = CodexDriver {
            binary: script.display().to_string(),
            sessions: runtime::Sessions::new(),
            control_probe: ControlProbeCache::default(),
            models: CatalogCache::new(ProviderKind::Codex, PROFILE.discovery_cache_ttl),
        };
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let mut provider_state = ProviderState::new(ProviderKind::Codex);
        for (sandbox, permission_mode, work_mode) in [
            (Some("read-only"), None, None),
            (Some("danger-full-access"), None, None),
            (None, Some("auto"), Some("plan")),
            (None, Some("ask"), Some("implement")),
        ] {
            driver
                .run_turn(
                    DriverContext {
                        manifest: manifest.clone(),
                        provider_state: provider_state.clone(),
                        agent_mcp: None,
                        instructions: Some(crate::agent_presets::SessionInstructions::for_test(
                            "Be a product designer.",
                            &root,
                        )),
                        handles: Default::default(),
                    },
                    DriverPrompt {
                        turn_id: "turn".to_owned(),
                        text: "hello".to_owned(),
                        content: vec![],
                        skills: vec![],
                        model: None,
                        reasoning_effort: None,
                        permission_mode: permission_mode.map(str::to_owned),
                        work_mode: work_mode.map(str::to_owned),
                        permission_profile: None,
                        sandbox_mode: sandbox.map(str::to_owned),
                        approval_policy: sandbox.map(|_| "never".to_owned()),
                        after_plan: None,
                        replan: None,
                    },
                    sink.clone(),
                    cancel_rx.clone(),
                )
                .await
                .unwrap();
            provider_state.native_session_id = Some("native".to_owned());
        }
        // A new process (a daemon restart) resumes the thread, again with
        // the preset's system prompt.
        let restarted = CodexDriver {
            binary: script.display().to_string(),
            sessions: runtime::Sessions::new(),
            control_probe: ControlProbeCache::default(),
            models: CatalogCache::new(ProviderKind::Codex, PROFILE.discovery_cache_ttl),
        };
        restarted
            .run_turn(
                DriverContext {
                    manifest: manifest.clone(),
                    provider_state: provider_state.clone(),
                    agent_mcp: None,
                    instructions: Some(crate::agent_presets::SessionInstructions::for_test(
                        "Be a product designer.",
                        &root,
                    )),
                    handles: Default::default(),
                },
                DriverPrompt {
                    turn_id: "turn".to_owned(),
                    text: "hello".to_owned(),
                    content: vec![],
                    skills: vec![],
                    model: None,
                    reasoning_effort: None,
                    permission_mode: None,
                    work_mode: None,
                    permission_profile: None,
                    sandbox_mode: None,
                    approval_policy: None,
                    after_plan: None,
                    replan: None,
                },
                sink.clone(),
                cancel_rx.clone(),
            )
            .await
            .unwrap();
        let context = DriverContext {
            manifest,
            provider_state,
            agent_mcp: None,
            instructions: None,
            handles: Default::default(),
        };
        let fork = driver.fork_session(context.clone()).await.unwrap();
        assert_eq!(fork.native_session_id.as_deref(), Some("forked"));
        driver
            .compact_session(context, None, cancel_rx)
            .await
            .unwrap();
        let wire = tokio::fs::read_to_string(root.join("wire.jsonl"))
            .await
            .unwrap();
        let messages: Vec<Value> = wire
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let requests = |method: &str| {
            messages
                .iter()
                .filter(|message| message["method"] == method)
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            requests("thread/start")[0]["params"]["sandbox"],
            "read-only"
        );
        assert_eq!(
            requests("thread/start")[0]["params"]["approvalPolicy"],
            "never"
        );
        assert!(requests("thread/resume")
            .iter()
            .all(|request| request["params"]["threadId"] == "native"));
        // An agent preset's system prompt goes with the thread, on start and
        // on every resume of a turn.
        assert_eq!(
            requests("thread/start")[0]["params"]["developerInstructions"],
            "Be a product designer."
        );
        let turn_resumes = requests("thread/resume")
            .into_iter()
            .filter(|request| request["params"].get("approvalPolicy").is_some())
            .collect::<Vec<_>>();
        assert!(!turn_resumes.is_empty());
        assert!(turn_resumes.iter().all(|request| {
            request["params"]["developerInstructions"] == "Be a product designer."
        }));
        assert_eq!(
            requests("turn/start")[0]["params"]["sandboxPolicy"]["type"],
            "readOnly"
        );
        assert_eq!(
            requests("turn/start")[1]["params"]["sandboxPolicy"]["type"],
            "dangerFullAccess"
        );
        let plan_params = &requests("turn/start")[2]["params"];
        assert_eq!(plan_params["approvalsReviewer"], "auto_review");
        assert_eq!(plan_params["approvalPolicy"], "on-request");
        assert_eq!(plan_params["sandboxPolicy"]["type"], "workspaceWrite");
        assert_eq!(plan_params["collaborationMode"]["mode"], "plan");
        assert_eq!(
            plan_params["collaborationMode"]["settings"]["model"],
            "fixture-model"
        );
        let implement_params = &requests("turn/start")[3]["params"];
        assert_eq!(implement_params["approvalsReviewer"], "user");
        assert_eq!(implement_params["collaborationMode"]["mode"], "default");
        assert_eq!(requests("thread/fork")[0]["params"]["threadId"], "native");
        assert_eq!(requests("thread/compact/start").len(), 1);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }
    #[test]
    fn mcp_tool_approval_offers_session_approval_only_when_codex_does() {
        let method = "mcpServer/elicitation/request";
        // As sent by Codex 0.153.4.
        let params = json!({
            "threadId": "t", "turnId": "u", "serverName": "probe", "mode": "form",
            "_meta": {
                "codex_approval_kind": "mcp_tool_call",
                "persist": ["session", "always"],
                "tool_description": "Returns pong.",
                "tool_params": {"n": 1},
                "tool_params_display": [{"name": "n", "value": 1, "display_name": "n"}]
            },
            "message": "Allow the probe MCP server to run tool \"ping\"?",
            "requestedSchema": {"type": "object", "properties": {}}
        });
        let decide = |params: &Value, outcome, option_id: &str| {
            codex_permission_response(
                method,
                params,
                super::super::types::PermissionDecision {
                    outcome,
                    option_id: Some(option_id.to_owned()),
                    data: None,
                },
            )
        };
        let kinds = |params: &Value| -> Vec<String> {
            codex_permission_options(method, params)
                .as_array()
                .unwrap()
                .iter()
                .map(|option| option["kind"].as_str().unwrap().to_owned())
                .collect()
        };

        assert_eq!(codex_permission_kind(method, &params), "tool");
        assert_eq!(
            codex_permission_details(method, &params)["input"],
            json!({"n": 1})
        );
        assert_eq!(
            kinds(&params),
            ["allow_once", "allow_always", "reject_once"]
        );
        assert_eq!(
            decide(&params, PermissionOutcome::AllowAlways, "allow_always"),
            json!({"action":"accept","content":{},"_meta":{"persist":"session"}})
        );
        assert_eq!(
            decide(&params, PermissionOutcome::AllowOnce, "allow_once"),
            json!({"action":"accept","content":{},"_meta":null})
        );
        assert_eq!(
            decide(&params, PermissionOutcome::RejectOnce, "reject_once")["action"],
            "decline"
        );

        // Without `persist`, Codex ignores a remembered approval: not offered.
        let mut once_only = params.clone();
        once_only["_meta"]
            .as_object_mut()
            .unwrap()
            .remove("persist");
        assert_eq!(kinds(&once_only), ["allow_once", "reject_once"]);
        assert_eq!(
            decide(&once_only, PermissionOutcome::AllowAlways, "allow_always")["_meta"],
            Value::Null
        );

        // Other elicitations stay forms.
        let mut form = params.clone();
        form.as_object_mut().unwrap().remove("_meta");
        assert_eq!(codex_permission_kind(method, &form), "elicitation");
        assert_eq!(kinds(&form), ["answer", "reject_once"]);
        assert_eq!(codex_permission_details(method, &form), form);
    }

    #[test]
    fn abort_turn_is_only_advertised_for_supported_codex_requests() {
        for method in [
            "item/commandExecution/requestApproval",
            "item/fileChange/requestApproval",
        ] {
            assert!(codex_permission_options(method, &Value::Null)
                .as_array()
                .unwrap()
                .iter()
                .any(|option| option["kind"] == "abort_turn"));
            assert_eq!(
                codex_permission_response(
                    method,
                    &json!({}),
                    crate::provider::types::PermissionDecision {
                        outcome: PermissionOutcome::AbortTurn,
                        option_id: Some("abort_turn".to_owned()),
                        data: None
                    }
                )["decision"],
                "cancel"
            );
        }
        assert!(
            !codex_permission_options("item/permissions/requestApproval", &Value::Null)
                .as_array()
                .unwrap()
                .iter()
                .any(|option| option["kind"] == "abort_turn")
        );
    }

    fn option_kinds(params: &Value) -> Vec<String> {
        codex_permission_options("item/commandExecution/requestApproval", params)
            .as_array()
            .unwrap()
            .iter()
            .map(|option| option["kind"].as_str().unwrap().to_owned())
            .collect()
    }

    fn reject(params: &Value) -> Value {
        codex_permission_response(
            "item/commandExecution/requestApproval",
            params,
            crate::provider::types::PermissionDecision {
                outcome: PermissionOutcome::RejectOnce,
                option_id: None,
                data: None,
            },
        )["decision"]
            .clone()
    }

    #[test]
    fn command_approval_offers_only_the_decisions_codex_lists() {
        // Recorded from codex-cli 0.169 with a read-only sandbox.
        let params = json!({"availableDecisions": [
            "accept",
            {"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["/bin/zsh", "-lc", "echo hi"]}},
            "cancel"
        ]});
        assert_eq!(option_kinds(&params), ["allow_once", "abort_turn"]);
        // A request that cannot be declined is refused by cancelling the turn.
        assert_eq!(reject(&params), "cancel");

        let params =
            json!({"availableDecisions": ["accept", "acceptForSession", "decline", "cancel"]});
        assert_eq!(
            option_kinds(&params),
            ["allow_once", "allow_always", "reject_once", "abort_turn"]
        );
        assert_eq!(reject(&params), "decline");
    }

    #[test]
    fn command_approval_keeps_default_options_without_usable_decisions() {
        let defaults = ["allow_once", "allow_always", "reject_once", "abort_turn"];
        for params in [
            json!({}),
            json!({"availableDecisions": null}),
            json!({"availableDecisions": []}),
            json!({"availableDecisions": ["accept", "approveSomehow", "decline"]}),
            json!({"availableDecisions": ["accept", {"somethingNew": {}}]}),
            // Nothing left to refuse with.
            json!({"availableDecisions": ["accept", "acceptForSession"]}),
        ] {
            assert_eq!(option_kinds(&params), defaults, "{params}");
            assert_eq!(reject(&params), "decline", "{params}");
        }
    }

    #[test]
    fn warnings_and_auto_reviews_become_provider_notices() {
        let notice = codex_notice_event(
            "configWarning",
            &json!({"summary": "Codex is ignoring 1 unrecognized configuration setting.",
                "details": null, "path": "/home/u/.codex/config.toml"}),
        )
        .unwrap();
        assert_eq!(notice["providerMethod"], "provider_warning");
        assert_eq!(notice["nativeMethod"], "configWarning");
        assert_eq!(
            notice["metadata"],
            json!({"kind": "config", "path": "/home/u/.codex/config.toml",
                "reason": "Codex is ignoring 1 unrecognized configuration setting."})
        );
        for (method, kind, key) in [
            ("deprecationNotice", "deprecation", "summary"),
            ("warning", "warning", "message"),
            ("guardianWarning", "guardian", "message"),
        ] {
            let notice =
                codex_notice_event(method, &json!({ key: "careful", "threadId": "t" })).unwrap();
            assert_eq!(notice["metadata"]["kind"], kind);
            assert_eq!(notice["metadata"]["reason"], "careful");
            assert_eq!(notice["nativeSessionId"], "t");
        }
        assert!(codex_notice_event("warning", &json!({"message": "  "})).is_none());

        let review = codex_notice_event(
            "item/autoApprovalReview/completed",
            &json!({"threadId": "t", "turnId": "u", "reviewId": "r", "targetItemId": "exec-1",
                "startedAtMs": 1, "completedAtMs": 2, "decisionSource": "agent",
                "action": {"type": "command", "command": "rm -rf build", "cwd": "/w", "source": "shell"},
                "review": {"status": "denied", "riskLevel": "high", "rationale": "deletes files"}}),
        )
        .unwrap();
        assert_eq!(review["providerMethod"], "auto_review");
        assert_eq!(review["nativeTurnId"], "u");
        assert_eq!(
            review["metadata"],
            json!({"status": "denied", "reason": "rm -rf build", "riskLevel": "high",
                "rationale": "deletes files", "targetItemId": "exec-1"})
        );
        let strict = codex_notice_event(
            "autoApprovalReview/strictReviewRequired",
            &json!({"threadId": "t", "turnId": "u", "startedAtMs": 1}),
        )
        .unwrap();
        assert_eq!(
            strict["metadata"],
            json!({"status": "strictReviewRequired"})
        );
        assert!(codex_notice_event("item/autoApprovalReview/started", &json!({})).is_none());
    }

    #[test]
    fn auto_review_subjects_name_what_was_reviewed() {
        for (action, subject) in [
            (
                json!({"type": "execve", "program": "git", "argv": ["git", "push"]}),
                "git push",
            ),
            (
                json!({"type": "applyPatch", "files": ["/w/a.rs", "/w/b.rs"]}),
                "/w/a.rs, /w/b.rs",
            ),
            (
                json!({"type": "networkAccess", "target": "example.com:443", "host": "example.com"}),
                "example.com:443",
            ),
            (
                json!({"type": "mcpToolCall", "server": "fs", "toolName": "write"}),
                "fs: write",
            ),
            (
                json!({"type": "requestPermissions", "reason": "needs network"}),
                "needs network",
            ),
        ] {
            assert_eq!(
                codex_review_subject(Some(&action)).as_deref(),
                Some(subject)
            );
        }
        assert_eq!(codex_review_subject(Some(&json!({"type": "future"}))), None);
    }

    #[test]
    fn failed_control_probe_retries_after_its_cooldown() {
        let cache = ControlProbeCache::default();
        let stamp = None;
        let failed = capabilities::ControlProbe {
            live: false,
            queue: false,
            verified: false,
            diagnostic: json!({"status":"unavailable"}),
        };
        *cache.current.lock().unwrap() = Some(CachedControlProbe {
            stamp: stamp.clone(),
            probe: failed,
            retry_at: Some(std::time::Instant::now() + std::time::Duration::from_secs(15)),
        });
        assert!(cache.probed(&stamp));
        cache.current.lock().unwrap().as_mut().unwrap().retry_at =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
        assert!(!cache.probed(&stamp));
        {
            let cached = cache.current.lock().unwrap();
            let cached = cached.as_ref().unwrap();
            assert!(!cached.probe.verified);
            assert!(cached.retry_at.is_some());
        }
        cache
            .current
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .probe
            .verified = true;
        cache.current.lock().unwrap().as_mut().unwrap().retry_at = None;
        assert!(cache.probed(&stamp));
    }

    #[test]
    fn initialize_opts_out_of_unused_notifications_only() {
        let request = codex_initialize_request();
        assert_eq!(request["params"]["capabilities"]["experimentalApi"], true);
        let opted_out = request["params"]["capabilities"]["optOutNotificationMethods"]
            .as_array()
            .unwrap();
        assert!(!opted_out.is_empty());
        for consumed in [
            "error",
            "turn/started",
            "turn/completed",
            "turn/plan/updated",
            "item/started",
            "item/completed",
            "item/agentMessage/delta",
            "item/reasoning/textDelta",
            "item/reasoning/summaryTextDelta",
            "thread/tokenUsage/updated",
            "thread/settings/updated",
            "serverRequest/resolved",
            "thread/goal/updated",
            "thread/goal/cleared",
            "account/rateLimits/updated",
            "model/rerouted",
            "mcpServer/startupStatus/updated",
            "configWarning",
            "warning",
            "deprecationNotice",
            "guardianWarning",
            "item/autoApprovalReview/completed",
            "autoApprovalReview/strictReviewRequired",
        ] {
            assert!(!opted_out.contains(&json!(consumed)), "{consumed}");
        }
    }

    #[test]
    fn request_id_key_preserves_json_type() {
        assert_eq!(jsonrpc_id_key(&json!(42)).unwrap(), "42");
        assert_eq!(jsonrpc_id_key(&json!("42")).unwrap(), "\"42\"");
    }

    #[test]
    fn current_time_requests_are_answered_and_others_refused() {
        let reply = codex_unhandled_request_reply(json!(3), "currentTime/read");
        assert_eq!(reply["id"], 3);
        assert!(reply["result"]["currentTimeAt"].as_u64().unwrap() > 1_700_000_000);
        let reply = codex_unhandled_request_reply(json!(4), "item/tool/call");
        assert_eq!(reply["error"]["code"], -32601);
    }
}
