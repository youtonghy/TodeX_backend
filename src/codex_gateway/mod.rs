#![allow(dead_code)]

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, OnceLock},
};

use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use dashmap::DashMap;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::{
    fs::{self, OpenOptions},
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStderr, ChildStdin, ChildStdout},
    sync::{mpsc, oneshot, Mutex as AsyncMutex, RwLock},
    task::JoinHandle,
    time::{sleep, Duration, Instant},
};
use uuid::Uuid;

use crate::{
    config::expand_home,
    conversation::redact_secrets,
    error::{AppError, Result},
    event::{EventBus, EventRecord},
    provider::process::{
        classify_line, kill_process_group, kill_process_tree, provider_command, read_bounded_line,
        ProviderRead, MAX_PROTOCOL_LINE_BYTES,
    },
    provider::process_registry::{self, TrackedProcess},
};

use crate::server::protocol::{CodexLocalErrorCode, CodexLocalErrorPayload};

pub type GatewayRequestId = String;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(Default)]
pub enum CodexReviewDelivery {
    #[default]
    Inline,
    Detached,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum CodexReviewTarget {
    UncommittedChanges,
    BaseBranch {
        branch: String,
    },
    Commit {
        sha: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    Custom {
        instructions: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexApprovalOutcome {
    Pending,
    Accepted,
    Denied,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexMcpOutcome {
    Pending,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexMcpElicitationOutcome {
    Pending,
    Accepted,
    Declined,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMcpElicitationResolution {
    pub request_id: GatewayRequestId,
    pub outcome: CodexMcpElicitationOutcome,
    pub response_type: String,
    pub response: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexApprovalResolution {
    pub request_id: GatewayRequestId,
    pub outcome: CodexApprovalOutcome,
    pub response_type: String,
    pub response: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexBackendKind {
    AppServer,
    Mcp,
    CloudTask,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodexGatewayRequest {
    pub id: GatewayRequestId,
    pub backend: CodexBackendKind,
    #[serde(rename = "type")]
    pub request_type: String,
    pub payload: Value,
}

impl CodexGatewayRequest {
    pub fn new(
        id: impl Into<GatewayRequestId>,
        backend: CodexBackendKind,
        request_type: impl Into<String>,
        payload: Value,
    ) -> Self {
        Self {
            id: id.into(),
            backend,
            request_type: request_type.into(),
            payload,
        }
    }

    pub fn turn_start(
        id: impl Into<GatewayRequestId>,
        thread_id: impl Into<String>,
        input: Value,
        collaboration_mode: Option<CodexCollaborationMode>,
    ) -> Self {
        let mut payload = serde_json::Map::new();
        payload.insert("threadId".to_string(), Value::String(thread_id.into()));
        payload.insert("input".to_string(), input);
        if let Some(collaboration_mode) = collaboration_mode {
            payload.insert(
                "collaborationMode".to_string(),
                serde_json::to_value(collaboration_mode)
                    .expect("serializing collaboration mode cannot fail"),
            );
        }

        Self::new(
            id,
            CodexBackendKind::AppServer,
            "codex.turn.start",
            Value::Object(payload),
        )
    }

    pub fn turn_input(
        id: impl Into<GatewayRequestId>,
        thread_id: impl Into<String>,
        turn_id: impl Into<String>,
        input: Value,
    ) -> Self {
        Self::new(
            id,
            CodexBackendKind::AppServer,
            "codex.turn.input",
            json!({
                "threadId": thread_id.into(),
                "turnId": turn_id.into(),
                "input": input,
            }),
        )
    }

    pub fn turn_steer(
        id: impl Into<GatewayRequestId>,
        thread_id: impl Into<String>,
        turn_id: impl Into<String>,
        expected_turn_id: Option<String>,
        input: Value,
    ) -> Self {
        let mut payload = serde_json::Map::new();
        payload.insert("threadId".to_string(), Value::String(thread_id.into()));
        payload.insert("turnId".to_string(), Value::String(turn_id.into()));
        payload.insert("input".to_string(), input);
        if let Some(expected_turn_id) = expected_turn_id {
            payload.insert(
                "expectedTurnId".to_string(),
                Value::String(expected_turn_id),
            );
        }
        Self::new(
            id,
            CodexBackendKind::AppServer,
            "codex.turn.steer",
            Value::Object(payload),
        )
    }

    pub fn turn_interrupt(
        id: impl Into<GatewayRequestId>,
        thread_id: impl Into<String>,
        turn_id: Option<String>,
    ) -> Self {
        let mut payload = serde_json::Map::new();
        payload.insert("threadId".to_string(), Value::String(thread_id.into()));
        if let Some(turn_id) = turn_id {
            payload.insert("turnId".to_string(), Value::String(turn_id));
        }
        Self::new(
            id,
            CodexBackendKind::AppServer,
            "codex.turn.interrupt",
            Value::Object(payload),
        )
    }

    pub fn review_start(
        id: impl Into<GatewayRequestId>,
        thread_id: impl Into<String>,
        target: CodexReviewTarget,
        delivery: CodexReviewDelivery,
    ) -> Self {
        Self::new(
            id,
            CodexBackendKind::AppServer,
            "codex.review.start",
            json!({
                "threadId": thread_id.into(),
                "target": target,
                "delivery": delivery,
            }),
        )
    }

    pub fn mcp_tool_call(
        id: impl Into<GatewayRequestId>,
        thread_id: impl Into<String>,
        server: impl Into<String>,
        tool: impl Into<String>,
        arguments: Option<Value>,
    ) -> Self {
        let mut payload = serde_json::Map::new();
        payload.insert("threadId".to_string(), Value::String(thread_id.into()));
        payload.insert("server".to_string(), Value::String(server.into()));
        payload.insert("tool".to_string(), Value::String(tool.into()));
        if let Some(arguments) = arguments {
            payload.insert("arguments".to_string(), arguments);
        }

        Self::new(
            id,
            CodexBackendKind::Mcp,
            "codex.mcp.tool.call",
            Value::Object(payload),
        )
    }

    pub fn cloud_task_create(
        id: impl Into<GatewayRequestId>,
        env_id: impl Into<String>,
        prompt: impl Into<String>,
        git_ref: impl Into<String>,
        qa_mode: bool,
        best_of_n: usize,
    ) -> Self {
        Self::new(
            id,
            CodexBackendKind::CloudTask,
            "codex.cloudTask.create",
            json!({
                "envId": env_id.into(),
                "prompt": prompt.into(),
                "gitRef": git_ref.into(),
                "qaMode": qa_mode,
                "bestOfN": best_of_n,
            }),
        )
    }

    pub fn cloud_task_list(
        id: impl Into<GatewayRequestId>,
        env: Option<String>,
        limit: Option<i64>,
        cursor: Option<String>,
    ) -> Self {
        Self::new(
            id,
            CodexBackendKind::CloudTask,
            "codex.cloudTask.list",
            json!({ "env": env, "limit": limit, "cursor": cursor }),
        )
    }

    pub fn cloud_task_get(
        id: impl Into<GatewayRequestId>,
        request_type: impl Into<String>,
        task_id: impl Into<String>,
    ) -> Self {
        Self::new(
            id,
            CodexBackendKind::CloudTask,
            request_type,
            json!({ "taskId": task_id.into() }),
        )
    }

    pub fn cloud_task_list_sibling_attempts(
        id: impl Into<GatewayRequestId>,
        task_id: impl Into<String>,
        turn_id: impl Into<String>,
    ) -> Self {
        Self::new(
            id,
            CodexBackendKind::CloudTask,
            "codex.cloudTask.listSiblingAttempts",
            json!({ "taskId": task_id.into(), "turnId": turn_id.into() }),
        )
    }

    pub fn cloud_task_apply(
        id: impl Into<GatewayRequestId>,
        request_type: impl Into<String>,
        task_id: impl Into<String>,
        diff_override: Option<String>,
        turn_id: Option<String>,
        attempt_placement: Option<i64>,
    ) -> Self {
        Self::new(
            id,
            CodexBackendKind::CloudTask,
            request_type,
            json!({
                "taskId": task_id.into(),
                "diffOverride": diff_override,
                "turnId": turn_id,
                "attemptPlacement": attempt_placement,
            }),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CodexCloudTaskStatus {
    Pending,
    Ready,
    Applied,
    Error,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CodexCloudTaskAttemptStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
    Cancelled,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexCloudTaskDiffSummary {
    pub files_changed: usize,
    pub lines_added: usize,
    pub lines_removed: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexCloudTaskSummary {
    pub id: String,
    pub title: String,
    pub status: CodexCloudTaskStatus,
    #[serde(with = "crate::time::serde_timestamp")]
    pub updated_at: Timestamp,
    pub environment_id: Option<String>,
    pub environment_label: Option<String>,
    pub summary: CodexCloudTaskDiffSummary,
    #[serde(default)]
    pub is_review: bool,
    #[serde(default)]
    pub attempt_total: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexCloudTaskTurnAttempt {
    pub turn_id: String,
    pub attempt_placement: Option<i64>,
    #[serde(default, with = "crate::time::serde_optional_timestamp")]
    pub created_at: Option<Timestamp>,
    pub status: CodexCloudTaskAttemptStatus,
    pub diff: Option<String>,
    pub messages: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexCloudTaskApplyStatus {
    Success,
    Partial,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexCloudTaskApplyOutcome {
    pub applied: bool,
    pub status: CodexCloudTaskApplyStatus,
    pub message: String,
    #[serde(default)]
    pub skipped_paths: Vec<String>,
    #[serde(default)]
    pub conflict_paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_placement: Option<i64>,
    #[serde(default)]
    pub preflight: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexModeKind {
    Default,
    Plan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexCollaborationSettings {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub developer_instructions: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexCollaborationMode {
    pub mode: CodexModeKind,
    pub settings: CodexCollaborationSettings,
}

impl CodexCollaborationMode {
    pub fn is_plan_mode(&self) -> bool {
        self.mode == CodexModeKind::Plan
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodexGatewayResponse {
    pub id: GatewayRequestId,
    #[serde(rename = "type")]
    pub response_type: String,
    pub payload: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodexGatewayEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub payload: Value,
}

impl CodexGatewayEvent {
    pub fn new(event_type: impl Into<String>, payload: Value) -> Self {
        Self {
            event_type: event_type.into(),
            payload,
        }
    }

    pub fn from_codex_notification(method: &str, payload: Value) -> Self {
        let event_type = match method {
            "error" => "codex.error",
            "thread/started" => "codex.thread.started",
            "thread/status/changed" => "codex.thread.statusChanged",
            "turn/started" => "codex.turn.started",
            "turn/completed" => "codex.turn.completed",
            "turn/diff/updated" => "codex.turn.diffUpdated",
            "turn/plan/updated" => "codex.turn.planUpdated",
            "serverRequest/resolved" => "codex.serverRequest.resolved",
            "item/agentMessage/delta" => "codex.item.agentMessage.delta",
            "item/plan/delta" => "codex.plan.delta",
            "item/started" => "codex.item.started",
            "item/completed" => "codex.item.completed",
            "item/commandExecution/outputDelta" => "codex.item.commandExecution.outputDelta",
            "item/commandExecution/terminalInteraction" => {
                "codex.item.commandExecution.terminalInteraction"
            }
            "item/commandExecution/requestApproval" => "codex.approval.commandExecution.request",
            "item/fileChange/requestApproval" => "codex.approval.fileChange.request",
            "item/permissions/requestApproval" => "codex.approval.permissions.request",
            "item/tool/requestUserInput" => "codex.tool.requestUserInput.request",
            "item/tool/call" => "codex.tool.call.request",
            "item/mcpToolCall/progress" => "codex.mcp.tool.progress",
            "mcpServer/elicitation/request" => "codex.mcp.elicitation.request",
            "mcpServer/startupStatus/updated" => "codex.mcp.server.statusUpdated",
            "mcpServer/oauthLogin/completed" => "codex.mcp.oauth.completed",
            _ => method,
        };
        Self::new(event_type, payload)
    }
}

pub type CodexGatewaySessionId = String;
pub type CodexGatewayEventId = String;
pub type CodexGatewayCursor = u64;

pub type CodexLocalAdapterCommandId = String;

const CODEX_LOCAL_ADAPTER_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const CODEX_LOCAL_ADAPTER_IDLE_SHUTDOWN_AFTER: Duration = Duration::from_secs(5 * 60);
const CODEX_LOCAL_ADAPTER_IDLE_REAP_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexLocalAdapterLifecycleState {
    Idle,
    Starting,
    Ready,
    Busy,
    WaitingForApproval,
    Stopping,
    Stopped,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexLocalAdapterLifecycleErrorKind {
    InvalidTransition,
    AdapterUnavailable,
    CommandLaneBusy,
    SessionMismatch,
    MissingChildProcess,
    ChildProcessAlreadyOwned,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "camelCase")]
#[error("{kind:?}: {message}")]
pub struct CodexLocalAdapterLifecycleError {
    pub kind: CodexLocalAdapterLifecycleErrorKind,
    pub codex_session_id: CodexGatewaySessionId,
    pub state: CodexLocalAdapterLifecycleState,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_flight_command_id: Option<CodexLocalAdapterCommandId>,
}

impl CodexLocalAdapterLifecycleError {
    fn invalid_transition(
        codex_session_id: &str,
        state: CodexLocalAdapterLifecycleState,
        next_state: CodexLocalAdapterLifecycleState,
    ) -> Self {
        Self {
            kind: CodexLocalAdapterLifecycleErrorKind::InvalidTransition,
            codex_session_id: codex_session_id.to_owned(),
            state,
            message: format!(
                "cannot transition local CodeX adapter from {state:?} to {next_state:?}"
            ),
            in_flight_command_id: None,
        }
    }

    fn adapter_unavailable(codex_session_id: &str, state: CodexLocalAdapterLifecycleState) -> Self {
        Self {
            kind: CodexLocalAdapterLifecycleErrorKind::AdapterUnavailable,
            codex_session_id: codex_session_id.to_owned(),
            state,
            message: format!("local CodeX adapter is not ready; current state is {state:?}"),
            in_flight_command_id: None,
        }
    }

    fn command_lane_busy(
        codex_session_id: &str,
        state: CodexLocalAdapterLifecycleState,
        command_id: &str,
    ) -> Self {
        Self {
            kind: CodexLocalAdapterLifecycleErrorKind::CommandLaneBusy,
            codex_session_id: codex_session_id.to_owned(),
            state,
            message: format!(
                "local CodeX adapter already has in-flight command {command_id}; concurrent mutating commands are rejected"
            ),
            in_flight_command_id: Some(command_id.to_owned()),
        }
    }

    fn session_mismatch(
        codex_session_id: &str,
        state: CodexLocalAdapterLifecycleState,
        requested_session_id: &str,
    ) -> Self {
        Self {
            kind: CodexLocalAdapterLifecycleErrorKind::SessionMismatch,
            codex_session_id: codex_session_id.to_owned(),
            state,
            message: format!(
                "local CodeX adapter for session {codex_session_id} cannot own request for session {requested_session_id}"
            ),
            in_flight_command_id: None,
        }
    }

    fn missing_child_process(
        codex_session_id: &str,
        state: CodexLocalAdapterLifecycleState,
    ) -> Self {
        Self {
            kind: CodexLocalAdapterLifecycleErrorKind::MissingChildProcess,
            codex_session_id: codex_session_id.to_owned(),
            state,
            message: "local CodeX adapter cannot become ready without an owned child process"
                .to_owned(),
            in_flight_command_id: None,
        }
    }

    fn child_process_already_owned(
        codex_session_id: &str,
        state: CodexLocalAdapterLifecycleState,
    ) -> Self {
        Self {
            kind: CodexLocalAdapterLifecycleErrorKind::ChildProcessAlreadyOwned,
            codex_session_id: codex_session_id.to_owned(),
            state,
            message: "local CodeX adapter already owns one child process".to_owned(),
            in_flight_command_id: None,
        }
    }
}

pub type CodexLocalAdapterLifecycleResult<T> =
    std::result::Result<T, CodexLocalAdapterLifecycleError>;

// Boxed: the error carries six owned fields, and every fixture step returns it.
pub type CodexLocalFixtureResult<T> = std::result::Result<T, Box<CodexLocalFixtureError>>;

#[derive(Debug)]
enum CodexLocalAdapterReaderMessage {
    Event(CodexGatewayEvent),
    ServerRequest(CodexServerRequest),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CodexLocalFixtureScenario {
    HappyPath,
    MalformedEvent,
    DelayedReadyTimeout,
    Crash,
}

impl CodexLocalFixtureScenario {
    pub fn name(self) -> &'static str {
        match self {
            Self::HappyPath => "happy-path",
            Self::MalformedEvent => "malformed-event",
            Self::DelayedReadyTimeout => "delayed-ready-timeout",
            Self::Crash => "crash",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodexLocalFixtureFrame {
    Event(CodexGatewayEvent),
    ServerRequest(CodexServerRequest),
    Outbound(CodexOutboundMessage),
    Error(CodexLocalErrorPayload),
}

impl CodexLocalFixtureFrame {
    pub fn event_type(&self) -> Option<&str> {
        match self {
            Self::Event(event) => Some(&event.event_type),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "camelCase")]
#[error("{code:?}: {message}")]
pub struct CodexLocalFixtureError {
    pub code: CodexLocalErrorCode,
    pub message: String,
    pub codex_session_id: CodexGatewaySessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_request_id: Option<String>,
}

impl CodexLocalFixtureError {
    fn new(
        code: CodexLocalErrorCode,
        message: impl Into<String>,
        codex_session_id: &str,
        request_id: Option<&str>,
        operation: Option<&str>,
        upstream_request_id: Option<&str>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            codex_session_id: codex_session_id.to_owned(),
            request_id: request_id.map(ToOwned::to_owned),
            operation: operation.map(ToOwned::to_owned),
            upstream_request_id: upstream_request_id.map(ToOwned::to_owned),
        }
    }

    pub fn payload(&self) -> CodexLocalErrorPayload {
        CodexLocalErrorPayload {
            code: self.code,
            message: self.message.clone(),
            codex_session_id: self.codex_session_id.clone(),
            request_id: self.request_id.clone(),
            operation: self.operation.clone(),
            upstream_request_id: self.upstream_request_id.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexLocalFixtureTranscript {
    pub scenario: CodexLocalFixtureScenario,
    pub codex_session_id: CodexGatewaySessionId,
    pub frames: Vec<CodexLocalFixtureFrame>,
}

#[derive(Clone, Debug)]
pub struct CodexLocalFixture {
    scenario: CodexLocalFixtureScenario,
    runtime: CodexLocalAdapterRuntime,
    thread_id: String,
    turn_id: String,
    next_upstream_id: usize,
    frames: Vec<CodexLocalFixtureFrame>,
}

impl CodexLocalFixture {
    pub fn new(
        scenario: CodexLocalFixtureScenario,
        codex_session_id: impl Into<CodexGatewaySessionId>,
    ) -> Self {
        Self {
            scenario,
            runtime: CodexLocalAdapterRuntime::new(codex_session_id),
            thread_id: "thread-fixture-1".to_owned(),
            turn_id: "turn-fixture-1".to_owned(),
            next_upstream_id: 1,
            frames: Vec::new(),
        }
    }

    pub fn state(&self) -> CodexLocalAdapterLifecycleState {
        self.runtime.state
    }

    pub fn frames(&self) -> &[CodexLocalFixtureFrame] {
        &self.frames
    }

    pub fn into_transcript(self) -> CodexLocalFixtureTranscript {
        CodexLocalFixtureTranscript {
            scenario: self.scenario,
            codex_session_id: self.runtime.codex_session_id,
            frames: self.frames,
        }
    }

    pub fn start(&mut self, request_id: &str) -> CodexLocalFixtureResult<()> {
        self.runtime.start().map_err(|error| {
            CodexLocalFixtureError::new(
                CodexLocalErrorCode::UnsupportedAction,
                error.message,
                &self.runtime.codex_session_id,
                Some(request_id),
                Some("codex.local.start"),
                None,
            )
        })?;
        self.push_lifecycle_event(
            "codex.local.lifecycle",
            Some(request_id),
            "codex.local.start",
        );

        match self.scenario {
            CodexLocalFixtureScenario::DelayedReadyTimeout => {
                let error = CodexLocalFixtureError::new(
                    CodexLocalErrorCode::StartupTimeout,
                    "fixture delayed ready scenario timed out before ready",
                    &self.runtime.codex_session_id,
                    Some(request_id),
                    Some("codex.local.start"),
                    None,
                );
                self.runtime.fail();
                self.push_error(error.clone());
                Err(Box::new(error))
            }
            CodexLocalFixtureScenario::Crash => {
                self.runtime
                    .attach_child_process(CodexLocalAdapterChildProcess { pid: 4242 })
                    .map_err(|error| {
                        CodexLocalFixtureError::new(
                            CodexLocalErrorCode::UnsupportedAction,
                            error.message,
                            &self.runtime.codex_session_id,
                            Some(request_id),
                            Some("codex.local.start"),
                            None,
                        )
                    })?;
                self.push_lifecycle_event(
                    "codex.local.lifecycle",
                    Some(request_id),
                    "codex.local.ready",
                );
                let error = CodexLocalFixtureError::new(
                    CodexLocalErrorCode::AdapterCrash,
                    "fixture crash scenario closed the structured app-server channel",
                    &self.runtime.codex_session_id,
                    Some(request_id),
                    Some("codex.local.start"),
                    None,
                );
                self.runtime.fail();
                self.push_error(error.clone());
                Err(Box::new(error))
            }
            _ => {
                self.runtime
                    .attach_child_process(CodexLocalAdapterChildProcess { pid: 4242 })
                    .map_err(|error| {
                        CodexLocalFixtureError::new(
                            CodexLocalErrorCode::UnsupportedAction,
                            error.message,
                            &self.runtime.codex_session_id,
                            Some(request_id),
                            Some("codex.local.start"),
                            None,
                        )
                    })?;
                self.push_lifecycle_event(
                    "codex.local.lifecycle",
                    Some(request_id),
                    "codex.local.ready",
                );
                Ok(())
            }
        }
    }

    pub fn run_turn(&mut self, request_id: &str) -> CodexLocalFixtureResult<()> {
        if self.scenario == CodexLocalFixtureScenario::MalformedEvent {
            let upstream_request_id = self.next_upstream_request_id();
            let error = CodexLocalFixtureError::new(
                CodexLocalErrorCode::MalformedEvent,
                "fixture emitted malformed app-server event without a type field",
                &self.runtime.codex_session_id,
                Some(request_id),
                Some("codex.local.turn"),
                Some(&upstream_request_id),
            );
            self.runtime.fail();
            self.push_error(error.clone());
            return Err(Box::new(error));
        }

        self.runtime
            .begin_mutating_command(request_id)
            .map_err(|error| {
                self.fixture_error_from_lifecycle(error, request_id, "codex.local.turn")
            })?;
        self.push_event(
            "codex.turn.started",
            json!({
                "requestId": request_id,
                "threadId": self.thread_id,
                "turnId": self.turn_id,
                "lifecycleState": self.runtime.state,
                "input": [{ "type": "text", "text": "fixture turn input" }]
            }),
        );
        self.push_event(
            "codex.item.agentMessage.delta",
            json!({
                "requestId": request_id,
                "threadId": self.thread_id,
                "turnId": self.turn_id,
                "itemId": "agent-message-fixture-1",
                "delta": "fixture output chunk 1"
            }),
        );
        self.push_event(
            "codex.item.agentMessage.delta",
            json!({
                "requestId": request_id,
                "threadId": self.thread_id,
                "turnId": self.turn_id,
                "itemId": "agent-message-fixture-1",
                "delta": "fixture output chunk 2"
            }),
        );
        self.push_event(
            "codex.turn.planUpdated",
            json!({
                "requestId": request_id,
                "threadId": self.thread_id,
                "turnId": self.turn_id,
                "planId": "plan-fixture-1",
                "items": [
                    { "text": "Use deterministic local fixture", "status": "completed" }
                ],
                "explanation": "fixture plan update"
            }),
        );
        self.runtime.wait_for_approval().map_err(|error| {
            self.fixture_error_from_lifecycle(error, request_id, "codex.local.turn")
        })?;
        self.push_server_request(CodexServerRequest {
            id: "approval-fixture-1".to_owned(),
            wire_id: None,
            request_type: "codex.approval.commandExecution.request".to_owned(),
            payload: json!({
                "requestId": "approval-fixture-1",
                "threadId": self.thread_id,
                "turnId": self.turn_id,
                "command": "cargo test fixture",
                "outcome": "pending"
            }),
        });
        Ok(())
    }

    pub fn steer(&mut self, request_id: &str) -> CodexLocalFixtureResult<()> {
        self.push_outbound(CodexOutboundMessage::Request(CodexGatewayRequest::new(
            request_id,
            CodexBackendKind::AppServer,
            "codex.turn.steer",
            json!({
                "threadId": self.thread_id,
                "turnId": self.turn_id,
                "expectedTurnId": self.turn_id,
                "input": [{ "type": "text", "text": "fixture steering input" }]
            }),
        )));
        self.push_event(
            "codex.turn.steerUpdated",
            json!({
                "requestId": request_id,
                "threadId": self.thread_id,
                "turnId": self.turn_id,
                "expectedTurnId": self.turn_id,
                "input": [{ "type": "text", "text": "fixture steering input" }]
            }),
        );
        Ok(())
    }

    pub fn respond_to_approval(&mut self, request_id: &str) -> CodexLocalFixtureResult<()> {
        self.runtime.resume_after_approval().map_err(|error| {
            self.fixture_error_from_lifecycle(error, request_id, "codex.local.approval.respond")
        })?;
        self.push_outbound(CodexOutboundMessage::ServerResponse(CodexServerResponse {
            id: "approval-fixture-1".to_owned(),
            wire_id: None,
            response_type: "codex.approval.commandExecution.respond".to_owned(),
            payload: json!({ "decision": "accept" }),
        }));
        self.push_event(
            "codex.serverRequest.resolved",
            json!({
                "requestId": "approval-fixture-1",
                "threadId": self.thread_id,
                "turnId": self.turn_id,
                "outcome": "accepted",
                "responseType": "codex.approval.commandExecution.respond",
                "response": { "decision": "accept" }
            }),
        );
        self.runtime.complete_mutating_command().map_err(|error| {
            self.fixture_error_from_lifecycle(error, request_id, "codex.local.approval.respond")
        })?;
        self.push_event(
            "codex.turn.completed",
            json!({
                "requestId": request_id,
                "threadId": self.thread_id,
                "turnId": self.turn_id,
                "lifecycleState": self.runtime.state
            }),
        );
        Ok(())
    }

    pub fn start_review(&mut self, request_id: &str) -> CodexLocalFixtureResult<()> {
        self.push_outbound(CodexOutboundMessage::Request(
            CodexGatewayRequest::review_start(
                request_id,
                &self.thread_id,
                CodexReviewTarget::Custom {
                    instructions: "fixture review".to_owned(),
                },
                CodexReviewDelivery::Inline,
            ),
        ));
        self.push_event(
            "codex.review.started",
            json!({
                "requestId": request_id,
                "threadId": self.thread_id,
                "target": { "type": "custom", "instructions": "fixture review" },
                "delivery": "inline"
            }),
        );
        self.push_event(
            "codex.review.start.result",
            json!({
                "requestId": request_id,
                "threadId": self.thread_id,
                "reviewThreadId": self.thread_id,
                "turn": { "id": self.turn_id, "status": "completed" }
            }),
        );
        Ok(())
    }

    pub fn interrupt(&mut self, request_id: &str) -> CodexLocalFixtureResult<()> {
        self.push_outbound(CodexOutboundMessage::Request(CodexGatewayRequest::new(
            request_id,
            CodexBackendKind::AppServer,
            "codex.turn.interrupt",
            json!({
                "threadId": self.thread_id,
                "turnId": self.turn_id
            }),
        )));
        self.push_event(
            "codex.turn.interrupted",
            json!({
                "requestId": request_id,
                "threadId": self.thread_id,
                "turnId": self.turn_id,
                "status": "interrupted"
            }),
        );
        Ok(())
    }

    pub fn stop(&mut self, request_id: &str) -> CodexLocalFixtureResult<()> {
        self.runtime.begin_stopping().map_err(|error| {
            self.fixture_error_from_lifecycle(error, request_id, "codex.local.stop")
        })?;
        self.push_lifecycle_event(
            "codex.local.lifecycle",
            Some(request_id),
            "codex.local.stopping",
        );
        self.runtime.finish_stopping().map_err(|error| {
            self.fixture_error_from_lifecycle(error, request_id, "codex.local.stop")
        })?;
        self.push_lifecycle_event(
            "codex.local.lifecycle",
            Some(request_id),
            "codex.local.stopped",
        );
        Ok(())
    }

    fn fixture_error_from_lifecycle(
        &self,
        error: CodexLocalAdapterLifecycleError,
        request_id: &str,
        operation: &str,
    ) -> CodexLocalFixtureError {
        let code = match error.kind {
            CodexLocalAdapterLifecycleErrorKind::CommandLaneBusy => {
                CodexLocalErrorCode::SessionBusy
            }
            CodexLocalAdapterLifecycleErrorKind::AdapterUnavailable
            | CodexLocalAdapterLifecycleErrorKind::InvalidTransition
            | CodexLocalAdapterLifecycleErrorKind::SessionMismatch
            | CodexLocalAdapterLifecycleErrorKind::MissingChildProcess
            | CodexLocalAdapterLifecycleErrorKind::ChildProcessAlreadyOwned => {
                CodexLocalErrorCode::UnsupportedAction
            }
        };
        CodexLocalFixtureError::new(
            code,
            error.message,
            &self.runtime.codex_session_id,
            Some(request_id),
            Some(operation),
            None,
        )
    }

    fn next_upstream_request_id(&mut self) -> String {
        let id = format!("fixture-upstream-{}", self.next_upstream_id);
        self.next_upstream_id += 1;
        id
    }

    fn push_lifecycle_event(
        &mut self,
        event_type: &str,
        request_id: Option<&str>,
        operation: &str,
    ) {
        self.push_event(
            event_type,
            json!({
                "requestId": request_id,
                "operation": operation,
                "codexSessionId": self.runtime.codex_session_id,
                "lifecycleState": self.runtime.state,
                "scenario": self.scenario.name()
            }),
        );
    }

    fn push_event(&mut self, event_type: &str, payload: Value) {
        self.frames
            .push(CodexLocalFixtureFrame::Event(CodexGatewayEvent::new(
                event_type, payload,
            )));
    }

    fn push_server_request(&mut self, request: CodexServerRequest) {
        self.frames
            .push(CodexLocalFixtureFrame::ServerRequest(request));
    }

    fn push_outbound(&mut self, message: CodexOutboundMessage) {
        self.frames.push(CodexLocalFixtureFrame::Outbound(message));
    }

    fn push_error(&mut self, error: CodexLocalFixtureError) {
        self.frames
            .push(CodexLocalFixtureFrame::Error(error.payload()));
        self.push_lifecycle_event(
            "codex.local.lifecycle",
            error.request_id.as_deref(),
            "fixture.error",
        );
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexLocalAdapterChildProcess {
    pub pid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexLocalAdapterCommandLane {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_flight_command_id: Option<CodexLocalAdapterCommandId>,
}

impl CodexLocalAdapterCommandLane {
    pub fn is_idle(&self) -> bool {
        self.in_flight_command_id.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexLocalAdapterRuntime {
    pub codex_session_id: CodexGatewaySessionId,
    pub state: CodexLocalAdapterLifecycleState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_process: Option<CodexLocalAdapterChildProcess>,
    pub command_lane: CodexLocalAdapterCommandLane,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexLocalAdapterStartOptions {
    pub codex_session_id: CodexGatewaySessionId,
    pub request_id: String,
    pub cwd: PathBuf,
    pub binary: String,
    #[serde(default = "default_codex_local_adapter_startup_timeout_ms")]
    pub startup_timeout_ms: u64,
}

impl CodexLocalAdapterStartOptions {
    pub fn new(
        codex_session_id: impl Into<CodexGatewaySessionId>,
        request_id: impl Into<String>,
        cwd: impl Into<PathBuf>,
        binary: impl Into<String>,
    ) -> Self {
        Self {
            codex_session_id: codex_session_id.into(),
            request_id: request_id.into(),
            cwd: cwd.into(),
            binary: binary.into(),
            startup_timeout_ms: CODEX_LOCAL_ADAPTER_STARTUP_TIMEOUT.as_millis() as u64,
        }
    }

    fn startup_timeout(&self) -> Duration {
        Duration::from_millis(self.startup_timeout_ms)
    }
}

fn default_codex_local_adapter_startup_timeout_ms() -> u64 {
    CODEX_LOCAL_ADAPTER_STARTUP_TIMEOUT.as_millis() as u64
}

/// The optional `turn/start` settings a client may override for one turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexLocalTurnOverrides {
    pub approvals_reviewer: Option<String>,
    pub approval_policy: Option<Value>,
    pub sandbox_policy: Option<Value>,
    pub service_tier: Option<Value>,
    pub collaboration_mode: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{payload:?}")]
pub struct CodexLocalAdapterProcessError {
    // Boxed so the many `Result`s that carry this error stay small.
    pub payload: Box<CodexLocalErrorPayload>,
}

impl CodexLocalAdapterProcessError {
    fn new(
        code: CodexLocalErrorCode,
        message: impl Into<String>,
        codex_session_id: &str,
        request_id: Option<&str>,
        operation: &str,
    ) -> Self {
        Self {
            payload: Box::new(CodexLocalErrorPayload {
                code,
                message: message.into(),
                codex_session_id: codex_session_id.to_owned(),
                request_id: request_id.map(ToOwned::to_owned),
                operation: Some(operation.to_owned()),
                upstream_request_id: None,
            }),
        }
    }
}

pub type CodexLocalAdapterProcessResult<T> = std::result::Result<T, CodexLocalAdapterProcessError>;

#[derive(Clone)]
pub struct CodexLocalAdapterSupervisor {
    adapters: Arc<DashMap<CodexGatewaySessionId, Arc<LocalCodexAdapter>>>,
    store: CodexGatewayStore,
    events: EventBus,
    idle_shutdown_after: Duration,
    cli_execution_gate: Arc<RwLock<()>>,
    /// Codex's lock: an adapter start waits while Codex is upgraded.
    cli_locks: crate::provider::CliLocks,
}

impl CodexLocalAdapterSupervisor {
    pub fn new(store: CodexGatewayStore, events: EventBus) -> Self {
        Self::new_with_execution_gate(store, events, Arc::new(RwLock::new(())))
    }

    pub fn new_with_execution_gate(
        store: CodexGatewayStore,
        events: EventBus,
        cli_execution_gate: Arc<RwLock<()>>,
    ) -> Self {
        Self::new_with_idle_shutdown_after_and_gate(
            store,
            events,
            CODEX_LOCAL_ADAPTER_IDLE_SHUTDOWN_AFTER,
            cli_execution_gate,
        )
    }

    pub fn has_active_adapters(&self) -> bool {
        !self.adapters.is_empty()
    }

    fn new_with_idle_shutdown_after(
        store: CodexGatewayStore,
        events: EventBus,
        idle_shutdown_after: Duration,
    ) -> Self {
        Self::new_with_idle_shutdown_after_and_gate(
            store,
            events,
            idle_shutdown_after,
            Arc::new(RwLock::new(())),
        )
    }

    fn new_with_idle_shutdown_after_and_gate(
        store: CodexGatewayStore,
        events: EventBus,
        idle_shutdown_after: Duration,
        cli_execution_gate: Arc<RwLock<()>>,
    ) -> Self {
        Self {
            adapters: Arc::new(DashMap::new()),
            store,
            events,
            idle_shutdown_after,
            cli_execution_gate,
            cli_locks: crate::provider::CliLocks::default(),
        }
    }

    pub fn with_cli_locks(mut self, cli_locks: crate::provider::CliLocks) -> Self {
        self.cli_locks = cli_locks;
        self
    }

    pub async fn start(
        &self,
        options: CodexLocalAdapterStartOptions,
    ) -> CodexLocalAdapterProcessResult<Arc<LocalCodexAdapter>> {
        // Codex's lock before the shared gate, as for conversation turns.
        let cli_start_permit = (
            self.cli_locks
                .read(&[crate::provider::ManagedCli::Codex])
                .await,
            self.cli_execution_gate.read().await,
        );
        if let Some(adapter) = self
            .adapters
            .get(&options.codex_session_id)
            .map(|entry| entry.value().clone())
        {
            adapter.acknowledge_start(&options.request_id).await?;
            return Ok(adapter);
        }

        let adapter =
            LocalCodexAdapter::start(options.clone(), self.store.clone(), self.events.clone())
                .await?;
        let adapter = Arc::new(adapter);
        if let Some(existing) = self
            .adapters
            .get(&options.codex_session_id)
            .map(|entry| entry.value().clone())
        {
            let _ = adapter.stop(&options.request_id, true).await;
            existing.acknowledge_start(&options.request_id).await?;
            drop(cli_start_permit);
            Ok(existing)
        } else {
            self.adapters
                .insert(options.codex_session_id.clone(), adapter.clone());
            self.spawn_idle_shutdown_task(options.codex_session_id.clone(), adapter.clone());
            drop(cli_start_permit);
            Ok(adapter)
        }
    }

    fn spawn_idle_shutdown_task(
        &self,
        codex_session_id: CodexGatewaySessionId,
        adapter: Arc<LocalCodexAdapter>,
    ) {
        let adapters = self.adapters.clone();
        let idle_shutdown_after = self.idle_shutdown_after;
        tokio::spawn(async move {
            loop {
                sleep(CODEX_LOCAL_ADAPTER_IDLE_REAP_INTERVAL.min(idle_shutdown_after)).await;
                if adapters.get(&codex_session_id).is_none() {
                    break;
                }
                if !adapter.is_idle_shutdown_due(idle_shutdown_after).await {
                    continue;
                }
                let Some(registered_adapter) = adapters
                    .get(&codex_session_id)
                    .map(|entry| entry.value().clone())
                else {
                    break;
                };
                if !Arc::ptr_eq(&registered_adapter, &adapter) {
                    continue;
                }
                let _ = adapter.stop("idle-shutdown", false).await;
                adapters.remove_if(&codex_session_id, |_, registered| {
                    Arc::ptr_eq(registered, &adapter)
                });
                break;
            }
        });
    }

    pub fn get(&self, codex_session_id: &str) -> Option<Arc<LocalCodexAdapter>> {
        self.adapters
            .get(codex_session_id)
            .map(|entry| entry.value().clone())
    }

    pub async fn stop(
        &self,
        codex_session_id: &str,
        request_id: &str,
        force: bool,
    ) -> CodexLocalAdapterProcessResult<CodexLocalAdapterRuntime> {
        let Some((_, adapter)) = self.adapters.remove(codex_session_id) else {
            return Err(CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::UnsupportedAction,
                "local Codex adapter is not running for this session",
                codex_session_id,
                Some(request_id),
                "codex.local.stop",
            ));
        };
        adapter.stop(request_id, force).await
    }

    pub async fn run_turn(
        &self,
        codex_session_id: &str,
        request_id: &str,
        thread_id: &str,
        input: Value,
        overrides: CodexLocalTurnOverrides,
    ) -> CodexLocalAdapterProcessResult<()> {
        let Some(adapter) = self.get(codex_session_id) else {
            return Err(CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::UnsupportedAction,
                "local Codex adapter is not running for this session",
                codex_session_id,
                Some(request_id),
                "codex.local.turn",
            ));
        };
        adapter
            .run_turn(request_id, thread_id, input, overrides)
            .await
    }

    pub async fn send_input(
        &self,
        codex_session_id: &str,
        request_id: &str,
        thread_id: &str,
        turn_id: &str,
        input: Value,
    ) -> CodexLocalAdapterProcessResult<()> {
        let Some(adapter) = self.get(codex_session_id) else {
            return Err(CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::UnsupportedAction,
                "local Codex adapter is not running for this session",
                codex_session_id,
                Some(request_id),
                "codex.local.input",
            ));
        };
        adapter
            .send_input(request_id, thread_id, turn_id, input)
            .await
    }

    pub async fn steer(
        &self,
        codex_session_id: &str,
        request_id: &str,
        thread_id: &str,
        turn_id: &str,
        expected_turn_id: Option<String>,
        input: Value,
    ) -> CodexLocalAdapterProcessResult<()> {
        let Some(adapter) = self.get(codex_session_id) else {
            return Err(CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::UnsupportedAction,
                "local Codex adapter is not running for this session",
                codex_session_id,
                Some(request_id),
                "codex.local.steer",
            ));
        };
        adapter
            .steer(request_id, thread_id, turn_id, expected_turn_id, input)
            .await
    }

    pub async fn interrupt(
        &self,
        codex_session_id: &str,
        request_id: &str,
        thread_id: &str,
        turn_id: Option<String>,
    ) -> CodexLocalAdapterProcessResult<()> {
        let Some(adapter) = self.get(codex_session_id) else {
            return Err(CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::UnsupportedAction,
                "local Codex adapter is not running for this session",
                codex_session_id,
                Some(request_id),
                "codex.local.interrupt",
            ));
        };
        adapter.interrupt(request_id, thread_id, turn_id).await
    }

    pub async fn respond_to_approval(
        &self,
        codex_session_id: &str,
        request_id: &str,
        upstream_request_id: &str,
        response_type: &str,
        response: Value,
    ) -> CodexLocalAdapterProcessResult<()> {
        let Some(adapter) = self.get(codex_session_id) else {
            return Err(CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::UnsupportedAction,
                "local Codex adapter is not running for this session",
                codex_session_id,
                Some(request_id),
                "codex.local.approval.respond",
            ));
        };
        adapter
            .respond_to_approval(request_id, upstream_request_id, response_type, response)
            .await
    }

    pub async fn send_request(
        &self,
        codex_session_id: &str,
        request_id: &str,
        method: &str,
        params: Value,
    ) -> CodexLocalAdapterProcessResult<()> {
        let Some(adapter) = self.get(codex_session_id) else {
            return Err(CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::UnsupportedAction,
                "local Codex adapter is not running for this session",
                codex_session_id,
                Some(request_id),
                "codex.local.request",
            ));
        };
        adapter.send_request(request_id, method, params).await
    }

    pub async fn shutdown_all(&self) {
        let adapters = self
            .adapters
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect::<Vec<_>>();
        for (session_id, adapter) in adapters {
            self.adapters.remove(&session_id);
            let _ = adapter.stop("shutdown", true).await;
        }
    }

    pub fn len(&self) -> usize {
        self.adapters.len()
    }
}

pub struct LocalCodexAdapter {
    runtime: Arc<AsyncMutex<CodexLocalAdapterRuntime>>,
    idle_state: Arc<AsyncMutex<LocalCodexAdapterIdleState>>,
    /// The app-server and its crash-cleanup record, dropped once reaped.
    child: Arc<AsyncMutex<Option<TrackedChild>>>,
    stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
    stderr_task: Arc<AsyncMutex<Option<JoinHandle<()>>>>,
    store: CodexGatewayStore,
    events: EventBus,
    pending_server_requests: Arc<DashMap<GatewayRequestId, CodexServerRequest>>,
}

/// The app-server and its crash-cleanup record. Dropping it without a stop
/// (or with the app-server already exited) still kills the process group,
/// so helpers the app-server started cannot outlive it.
struct TrackedChild {
    child: Child,
    tracked: Option<TrackedProcess>,
}

impl Drop for TrackedChild {
    fn drop(&mut self) {
        kill_process_group(&self.child);
    }
}

impl std::fmt::Debug for LocalCodexAdapter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalCodexAdapter")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
struct LocalCodexAdapterIdleState {
    last_input_at: Instant,
    completed_idle_since: Option<Instant>,
}

impl LocalCodexAdapterIdleState {
    fn new() -> Self {
        Self {
            last_input_at: Instant::now(),
            completed_idle_since: None,
        }
    }

    fn record_input(&mut self) {
        self.last_input_at = Instant::now();
        self.completed_idle_since = None;
    }

    fn record_turn_finished(&mut self) {
        self.completed_idle_since = Some(Instant::now());
    }

    fn is_shutdown_due(&self, idle_shutdown_after: Duration) -> bool {
        let Some(completed_idle_since) = self.completed_idle_since else {
            return false;
        };
        completed_idle_since.elapsed() >= idle_shutdown_after
            && self.last_input_at <= completed_idle_since
    }
}

fn spawn_local_stderr_drain(mut stderr: ChildStderr) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut chunk = [0_u8; 4096];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    })
}

impl LocalCodexAdapter {
    async fn start(
        options: CodexLocalAdapterStartOptions,
        store: CodexGatewayStore,
        events: EventBus,
    ) -> CodexLocalAdapterProcessResult<Self> {
        let mut options = options;
        options.cwd = normalize_local_codex_cwd(options.cwd);
        validate_local_codex_cwd(&options)?;

        let mut initial_runtime = CodexLocalAdapterRuntime::new(options.codex_session_id.clone());
        initial_runtime.start().map_err(|error| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::UnsupportedAction,
                error.message,
                &options.codex_session_id,
                Some(&options.request_id),
                "codex.local.start",
            )
        })?;
        append_local_lifecycle_event(
            &store,
            &initial_runtime,
            Some(&options.request_id),
            "codex.control.starting",
            "codex.local.start",
        )
        .await?;
        let runtime = Arc::new(AsyncMutex::new(initial_runtime));

        // Same launch as every provider process: own process group, killed
        // with the daemon, recorded for crash cleanup.
        let mut command = provider_command(&options.binary);
        let spawn_result = command
            .arg("app-server")
            .arg("--listen")
            .arg("stdio://")
            .current_dir(&options.cwd)
            .spawn();
        let mut child = match spawn_result {
            Ok(child) => child,
            Err(error) => {
                return Err(fail_local_start(&store, &runtime, spawn_error(&options, error)).await);
            }
        };
        let tracked = match child.id() {
            Some(pid) => process_registry::track(pid, &options.binary).await,
            None => None,
        };

        let startup_error = |message: String| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::AdapterCrash,
                message,
                &options.codex_session_id,
                Some(&options.request_id),
                "codex.local.start",
            )
        };
        let Some(mut stdin) = child.stdin.take() else {
            let error = startup_error("spawned Codex app-server did not expose stdin".to_owned());
            return Err(fail_local_start(&store, &runtime, error).await);
        };
        let Some(stdout) = child.stdout.take() else {
            let error = startup_error("spawned Codex app-server did not expose stdout".to_owned());
            return Err(fail_local_start(&store, &runtime, error).await);
        };
        let stderr_task = child.stderr.take().map(spawn_local_stderr_drain);
        // A binary that exits immediately closes its stdin before this write,
        // so the broken pipe must still be journaled as a failed start.
        if let Err(error) = write_json_line_to_child_stdin(
            &mut stdin,
            &codex_initialize_request(&options.request_id),
            &options.codex_session_id,
            Some(&options.request_id),
            "codex.local.start",
        )
        .await
        {
            return Err(fail_local_start(&store, &runtime, error).await);
        }

        let pid = child.id().unwrap_or_default();
        let pending_server_requests = Arc::new(DashMap::new());
        let idle_state = Arc::new(AsyncMutex::new(LocalCodexAdapterIdleState::new()));
        let (ready_tx, ready_rx) = oneshot::channel();
        spawn_local_stdout_reader(
            options.codex_session_id.clone(),
            options.request_id.clone(),
            stdout,
            store.clone(),
            events.clone(),
            runtime.clone(),
            idle_state.clone(),
            pending_server_requests.clone(),
            ready_tx,
        );
        enum StartupOutcome {
            ChildExited(std::io::Result<std::process::ExitStatus>),
            Ready(std::result::Result<std::result::Result<(), String>, oneshot::error::RecvError>),
            TimedOut,
        }

        let startup_outcome = tokio::select! {
            biased;
            status = child.wait() => StartupOutcome::ChildExited(status),
            ready = ready_rx => StartupOutcome::Ready(ready),
            _ = sleep(options.startup_timeout()) => StartupOutcome::TimedOut,
        };
        match startup_outcome {
            StartupOutcome::Ready(Ok(Ok(()))) => {
                if let Err(error) = write_json_line_to_child_stdin(
                    &mut stdin,
                    &json!({
                        "method": "initialized"
                    }),
                    &options.codex_session_id,
                    Some(&options.request_id),
                    "codex.local.start",
                )
                .await
                {
                    kill_process_tree(&mut child).await;
                    return Err(fail_local_start(&store, &runtime, error).await);
                }
                let mut runtime_guard = runtime.lock().await;
                if let Err(error) =
                    runtime_guard.attach_child_process(CodexLocalAdapterChildProcess { pid })
                {
                    drop(runtime_guard);
                    kill_process_tree(&mut child).await;
                    let error = CodexLocalAdapterProcessError::new(
                        CodexLocalErrorCode::UnsupportedAction,
                        error.message,
                        &options.codex_session_id,
                        Some(&options.request_id),
                        "codex.local.start",
                    );
                    return Err(fail_local_start(&store, &runtime, error).await);
                }
                append_local_lifecycle_event(
                    &store,
                    &runtime_guard,
                    Some(&options.request_id),
                    "codex.control.ready",
                    "codex.local.start",
                )
                .await?;
                drop(runtime_guard);
                Ok(Self {
                    runtime,
                    idle_state,
                    child: Arc::new(AsyncMutex::new(Some(TrackedChild { child, tracked }))),
                    stdin: Arc::new(AsyncMutex::new(Some(stdin))),
                    stderr_task: Arc::new(AsyncMutex::new(stderr_task)),
                    store,
                    events,
                    pending_server_requests,
                })
            }
            StartupOutcome::Ready(Ok(Err(error))) => {
                kill_process_tree(&mut child).await;
                Err(fail_local_start(&store, &runtime, startup_error(error)).await)
            }
            StartupOutcome::Ready(Err(_)) => {
                kill_process_tree(&mut child).await;
                let error =
                    startup_error("Codex app-server stdout reader stopped before ready".to_owned());
                Err(fail_local_start(&store, &runtime, error).await)
            }
            StartupOutcome::ChildExited(exit_status) => {
                let message = match exit_status {
                    Ok(status) => format!(
                        "Codex app-server exited with status {status} before emitting structured codex.control.ready"
                    ),
                    Err(error) => {
                        format!("failed to wait for Codex app-server during startup: {error}")
                    }
                };
                Err(fail_local_start(&store, &runtime, startup_error(message)).await)
            }
            StartupOutcome::TimedOut => {
                let exit_status = child.try_wait().map_err(|error| error.to_string());
                if !matches!(exit_status, Ok(Some(_))) {
                    kill_process_tree(&mut child).await;
                }
                let (code, message) = match exit_status {
                    Ok(Some(status)) => (
                        CodexLocalErrorCode::AdapterCrash,
                        format!(
                            "Codex app-server exited with status {status} before emitting structured codex.control.ready"
                        ),
                    ),
                    Ok(None) => (
                        CodexLocalErrorCode::StartupTimeout,
                        "Codex app-server did not emit structured codex.control.ready before startup timeout"
                            .to_owned(),
                    ),
                    Err(error) => (
                        CodexLocalErrorCode::AdapterCrash,
                        format!(
                            "failed to inspect Codex app-server after startup timeout: {error}"
                        ),
                    ),
                };
                let process_error = CodexLocalAdapterProcessError::new(
                    code,
                    message,
                    &options.codex_session_id,
                    Some(&options.request_id),
                    "codex.local.start",
                );
                Err(fail_local_start(&store, &runtime, process_error).await)
            }
        }
    }

    pub async fn runtime(&self) -> CodexLocalAdapterRuntime {
        self.runtime.lock().await.clone()
    }

    async fn acknowledge_start(&self, request_id: &str) -> CodexLocalAdapterProcessResult<()> {
        let runtime = self.runtime.lock().await;
        if runtime.state != CodexLocalAdapterLifecycleState::Ready {
            return Err(CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::UnsupportedAction,
                format!(
                    "local Codex adapter cannot acknowledge start while in state {:?}",
                    runtime.state
                ),
                &runtime.codex_session_id,
                Some(request_id),
                "codex.local.start",
            ));
        }
        append_local_lifecycle_event(
            &self.store,
            &runtime,
            Some(request_id),
            "codex.control.ready",
            "codex.local.start",
        )
        .await
    }

    async fn is_idle_shutdown_due(&self, idle_shutdown_after: Duration) -> bool {
        let runtime = self.runtime.lock().await;
        if runtime.state != CodexLocalAdapterLifecycleState::Ready
            || !runtime.command_lane.is_idle()
        {
            return false;
        }
        drop(runtime);
        self.idle_state
            .lock()
            .await
            .is_shutdown_due(idle_shutdown_after)
    }

    pub async fn run_turn(
        &self,
        request_id: &str,
        thread_id: &str,
        input: Value,
        overrides: CodexLocalTurnOverrides,
    ) -> CodexLocalAdapterProcessResult<()> {
        let CodexLocalTurnOverrides {
            approvals_reviewer,
            approval_policy,
            sandbox_policy,
            service_tier,
            collaboration_mode,
        } = overrides;
        let codex_session_id = self.runtime.lock().await.codex_session_id.clone();
        if approvals_reviewer
            .as_deref()
            .is_some_and(|reviewer| !matches!(reviewer, "user" | "auto_review"))
        {
            return Err(CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::MalformedEvent,
                "unsupported approvals reviewer",
                &codex_session_id,
                Some(request_id),
                "codex.local.turn",
            ));
        }
        let collaboration_mode = collaboration_mode
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| {
                CodexLocalAdapterProcessError::new(
                    CodexLocalErrorCode::MalformedEvent,
                    error.to_string(),
                    &codex_session_id,
                    Some(request_id),
                    "codex.local.turn",
                )
            })?;
        let mut request =
            CodexGatewayRequest::turn_start(request_id, thread_id, input, collaboration_mode);
        apply_turn_start_overrides(
            &mut request.payload,
            approvals_reviewer,
            approval_policy,
            sandbox_policy,
            service_tier,
        );
        self.idle_state.lock().await.record_input();
        self.dispatch_mutating_request(request_id, "codex.local.turn", request)
            .await
    }

    pub async fn send_input(
        &self,
        request_id: &str,
        thread_id: &str,
        turn_id: &str,
        input: Value,
    ) -> CodexLocalAdapterProcessResult<()> {
        let request = CodexGatewayRequest::turn_input(request_id, thread_id, turn_id, input);
        self.idle_state.lock().await.record_input();
        self.dispatch_mutating_request(request_id, "codex.local.input", request)
            .await
    }

    pub async fn steer(
        &self,
        request_id: &str,
        thread_id: &str,
        turn_id: &str,
        expected_turn_id: Option<String>,
        input: Value,
    ) -> CodexLocalAdapterProcessResult<()> {
        let request = CodexGatewayRequest::turn_steer(
            request_id,
            thread_id,
            turn_id,
            expected_turn_id,
            input,
        );
        self.idle_state.lock().await.record_input();
        self.dispatch_control_request(request_id, "codex.local.steer", request)
            .await
    }

    pub async fn interrupt(
        &self,
        request_id: &str,
        thread_id: &str,
        turn_id: Option<String>,
    ) -> CodexLocalAdapterProcessResult<()> {
        let request = CodexGatewayRequest::turn_interrupt(request_id, thread_id, turn_id);
        self.dispatch_control_request(request_id, "codex.local.interrupt", request)
            .await
    }

    pub async fn respond_to_approval(
        &self,
        request_id: &str,
        upstream_request_id: &str,
        response_type: &str,
        response: Value,
    ) -> CodexLocalAdapterProcessResult<()> {
        let runtime = self.runtime.lock().await.clone();
        let request = {
            let Some(request) = self.pending_server_requests.get(upstream_request_id) else {
                return Err(CodexLocalAdapterProcessError::new(
                    CodexLocalErrorCode::UnsupportedAction,
                    "local Codex adapter has no pending server request for that response",
                    &runtime.codex_session_id,
                    Some(request_id),
                    "codex.local.approval.respond",
                ));
            };
            request.clone()
        };
        let message = CodexOutboundMessage::ServerResponse(CodexServerResponse {
            id: upstream_request_id.to_string(),
            wire_id: request.wire_id.clone(),
            response_type: response_type.to_string(),
            payload: response.clone(),
        });
        let resolved_event = match request.request_type.as_str() {
            "codex.tool.requestUserInput.request" => Some(CodexGatewayEvent::new(
                "codex.serverRequest.resolved",
                json!({
                    "requestId": upstream_request_id,
                    "threadId": payload_string(&request.payload, &["threadId", "thread_id", "codexThreadId"]),
                }),
            )),
            "codex.mcp.elicitation.request" => {
                CodexGatewayEvent::elicitation_resolved(&CodexServerResponse {
                    id: upstream_request_id.to_string(),
                    wire_id: request.wire_id.clone(),
                    response_type: response_type.to_string(),
                    payload: response.clone(),
                })
                .map_err(|error| {
                    CodexLocalAdapterProcessError::new(
                        CodexLocalErrorCode::MalformedEvent,
                        error.to_string(),
                        &runtime.codex_session_id,
                        Some(request_id),
                        "codex.local.approval.respond",
                    )
                })?
            }
            _ => CodexGatewayEvent::approval_resolved(&CodexServerResponse {
                id: upstream_request_id.to_string(),
                wire_id: request.wire_id.clone(),
                response_type: response_type.to_string(),
                payload: response.clone(),
            })
            .map_err(|error| {
                CodexLocalAdapterProcessError::new(
                    CodexLocalErrorCode::MalformedEvent,
                    error.to_string(),
                    &runtime.codex_session_id,
                    Some(request_id),
                    "codex.local.approval.respond",
                )
            })?,
        };
        self.write_outbound(message).await?;
        self.pending_server_requests.remove(upstream_request_id);

        if let Some(event) = resolved_event {
            let record = self
                .store
                .append_event(&runtime.codex_session_id, event)
                .await
                .map_err(|error| {
                    CodexLocalAdapterProcessError::new(
                        CodexLocalErrorCode::AdapterCrash,
                        error.to_string(),
                        &runtime.codex_session_id,
                        Some(request_id),
                        "codex.local.approval.respond",
                    )
                })?;
            publish_codex_gateway_record_to_bus(&self.events, record).await;
        }
        append_local_request_accepted_event(
            &self.store,
            &runtime,
            request_id,
            "codex.local.approval.respond",
            &json!({
                "requestId": upstream_request_id,
                "responseType": response_type,
                "responseOmitted": true,
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn send_request(
        &self,
        request_id: &str,
        method: &str,
        params: Value,
    ) -> CodexLocalAdapterProcessResult<()> {
        let message = CodexOutboundMessage::Request(CodexGatewayRequest::new(
            request_id.to_owned(),
            codex_backend_kind_for_method(method),
            codex_method_to_request_type(method),
            params,
        ));
        let runtime = self.runtime.lock().await.clone();
        append_local_request_accepted_event(
            &self.store,
            &runtime,
            request_id,
            "codex.local.request",
            &json!({ "method": method }),
        )
        .await?;
        self.write_outbound(message).await
    }

    async fn dispatch_mutating_request(
        &self,
        request_id: &str,
        operation: &str,
        request: CodexGatewayRequest,
    ) -> CodexLocalAdapterProcessResult<()> {
        let runtime_after_accept = {
            let mut runtime = self.runtime.lock().await;
            if let Err(error) = runtime.begin_mutating_command(request_id) {
                let process_error =
                    local_process_error_from_lifecycle(error, request_id, operation);
                append_local_request_rejected_event(&self.store, &runtime, &process_error.payload)
                    .await?;
                return Err(process_error);
            }
            runtime.clone()
        };

        append_local_request_accepted_event(
            &self.store,
            &runtime_after_accept,
            request_id,
            operation,
            &request.payload,
        )
        .await?;

        if let Err(error) = self
            .write_outbound(CodexOutboundMessage::Request(request))
            .await
        {
            let mut runtime = self.runtime.lock().await;
            runtime.fail();
            append_local_error_event(&self.store, &runtime, &error.payload).await?;
            return Err(error);
        }

        Ok(())
    }

    async fn dispatch_control_request(
        &self,
        request_id: &str,
        operation: &str,
        request: CodexGatewayRequest,
    ) -> CodexLocalAdapterProcessResult<()> {
        let runtime = self.runtime.lock().await.clone();
        append_local_request_accepted_event(
            &self.store,
            &runtime,
            request_id,
            operation,
            &request.payload,
        )
        .await?;
        self.write_outbound(CodexOutboundMessage::Request(request))
            .await
    }

    async fn write_outbound(
        &self,
        message: CodexOutboundMessage,
    ) -> CodexLocalAdapterProcessResult<()> {
        let codex_session_id = self.runtime.lock().await.codex_session_id.clone();
        let mut stdin = self.stdin.lock().await;
        let Some(stdin) = stdin.as_mut() else {
            return Err(CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::AdapterCrash,
                "local Codex adapter stdin is closed",
                &codex_session_id,
                outbound_request_id(&message).as_deref(),
                outbound_operation(&message)
                    .as_deref()
                    .unwrap_or("codex.local.turn"),
            ));
        };
        let wire_message = outbound_message_to_jsonrpc(message.clone());
        let line = serde_json::to_vec(&wire_message).map_err(|error| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::MalformedEvent,
                error.to_string(),
                &codex_session_id,
                outbound_request_id(&message).as_deref(),
                outbound_operation(&message)
                    .as_deref()
                    .unwrap_or("codex.local.turn"),
            )
        })?;
        stdin.write_all(&line).await.map_err(|error| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::AdapterCrash,
                error.to_string(),
                &codex_session_id,
                outbound_request_id(&message).as_deref(),
                outbound_operation(&message)
                    .as_deref()
                    .unwrap_or("codex.local.turn"),
            )
        })?;
        stdin.write_all(b"\n").await.map_err(|error| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::AdapterCrash,
                error.to_string(),
                &codex_session_id,
                outbound_request_id(&message).as_deref(),
                outbound_operation(&message)
                    .as_deref()
                    .unwrap_or("codex.local.turn"),
            )
        })?;
        stdin.flush().await.map_err(|error| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::AdapterCrash,
                error.to_string(),
                &codex_session_id,
                outbound_request_id(&message).as_deref(),
                outbound_operation(&message)
                    .as_deref()
                    .unwrap_or("codex.local.turn"),
            )
        })
    }

    /// Stops the app-server and every process in its group. `_force` is
    /// kept for callers; both kinds of stop kill the group.
    pub async fn stop(
        &self,
        request_id: &str,
        _force: bool,
    ) -> CodexLocalAdapterProcessResult<CodexLocalAdapterRuntime> {
        let mut runtime = self.runtime.lock().await;
        runtime.begin_stopping().map_err(|error| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::UnsupportedAction,
                error.message,
                &runtime.codex_session_id,
                Some(request_id),
                "codex.local.stop",
            )
        })?;
        append_local_lifecycle_event(
            &self.store,
            &runtime,
            Some(request_id),
            "codex.control.stopping",
            "codex.local.stop",
        )
        .await?;

        self.stdin.lock().await.take();
        if let Some(task) = self.stderr_task.lock().await.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(mut owned) = self.child.lock().await.take() {
            // Always signal the group, also when the app-server itself
            // already exited: its children would otherwise be left behind.
            kill_process_tree(&mut owned.child).await;
            let _ = owned.child.wait().await;
            owned.tracked.take();
        }

        runtime.finish_stopping().map_err(|error| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::UnsupportedAction,
                error.message,
                &runtime.codex_session_id,
                Some(request_id),
                "codex.local.stop",
            )
        })?;
        append_local_lifecycle_event(
            &self.store,
            &runtime,
            Some(request_id),
            "codex.control.stopped",
            "codex.local.stop",
        )
        .await?;
        Ok(runtime.clone())
    }
}

fn validate_local_codex_cwd(
    options: &CodexLocalAdapterStartOptions,
) -> CodexLocalAdapterProcessResult<()> {
    match std::fs::metadata(&options.cwd) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(CodexLocalAdapterProcessError::new(
            CodexLocalErrorCode::InvalidCwd,
            format!(
                "local Codex cwd is not a directory: {}",
                options.cwd.display()
            ),
            &options.codex_session_id,
            Some(&options.request_id),
            "codex.local.start",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::PermissionDenied,
                format!(
                    "permission denied accessing local Codex cwd: {}",
                    options.cwd.display()
                ),
                &options.codex_session_id,
                Some(&options.request_id),
                "codex.local.start",
            ))
        }
        Err(_) => Err(CodexLocalAdapterProcessError::new(
            CodexLocalErrorCode::InvalidCwd,
            format!("local Codex cwd does not exist: {}", options.cwd.display()),
            &options.codex_session_id,
            Some(&options.request_id),
            "codex.local.start",
        )),
    }
}

fn normalize_local_codex_cwd(path: PathBuf) -> PathBuf {
    let path = expand_home(path);
    resolve_case_insensitive_path(&path).unwrap_or(path)
}

fn resolve_case_insensitive_path(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    let first = components.next()?;
    let mut resolved = PathBuf::from(first.as_os_str());

    for component in components {
        let segment = component.as_os_str();
        let candidate = resolved.join(segment);
        if let Some(corrected) = unique_case_insensitive_child(&resolved, segment) {
            resolved = corrected;
            continue;
        }
        if candidate.exists() {
            resolved = candidate;
            continue;
        }
        return None;
    }

    Some(resolved)
}

fn unique_case_insensitive_child(parent: &Path, target: &OsStr) -> Option<PathBuf> {
    let target = target.to_string_lossy();
    let mut matches = std::fs::read_dir(parent)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(&target)
        })
        .map(|entry| entry.path())
        .collect::<Vec<_>>();

    if matches.len() == 1 {
        matches.pop()
    } else {
        None
    }
}

fn spawn_error(
    options: &CodexLocalAdapterStartOptions,
    error: std::io::Error,
) -> CodexLocalAdapterProcessError {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => CodexLocalErrorCode::MissingBinary,
        std::io::ErrorKind::PermissionDenied => CodexLocalErrorCode::PermissionDenied,
        _ => CodexLocalErrorCode::AdapterCrash,
    };
    CodexLocalAdapterProcessError::new(
        code,
        format!(
            "failed to spawn Codex app-server '{}': {error}",
            options.binary
        ),
        &options.codex_session_id,
        Some(&options.request_id),
        "codex.local.start",
    )
}

fn structured_ready_event(value: &Value) -> bool {
    if value.get("id").and_then(Value::as_str) == Some("initialize")
        && value.get("result").is_some()
    {
        return true;
    }
    value.get("type").and_then(Value::as_str) == Some("codex.control.ready")
        || (value.get("kind").and_then(Value::as_str) == Some("event")
            && value
                .get("event")
                .and_then(|event| event.get("type"))
                .and_then(Value::as_str)
                == Some("codex.control.ready"))
        || (value.get("kind").and_then(Value::as_str) == Some("event")
            && value.get("type").and_then(Value::as_str) == Some("codex.control.ready"))
}

fn codex_initialize_request(_request_id: &str) -> Value {
    json!({
        "id": "initialize",
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "todex-agentd",
                "title": "TodeX Agent Daemon",
                "version": crate::version::APP_VERSION
            },
            "capabilities": {
                "experimentalApi": true,
                "optOutNotificationMethods": null
            }
        }
    })
}

async fn write_json_line_to_child_stdin(
    stdin: &mut ChildStdin,
    value: &Value,
    codex_session_id: &str,
    request_id: Option<&str>,
    operation: &str,
) -> CodexLocalAdapterProcessResult<()> {
    let line = serde_json::to_vec(value).map_err(|error| {
        CodexLocalAdapterProcessError::new(
            CodexLocalErrorCode::MalformedEvent,
            error.to_string(),
            codex_session_id,
            request_id,
            operation,
        )
    })?;
    stdin.write_all(&line).await.map_err(|error| {
        CodexLocalAdapterProcessError::new(
            CodexLocalErrorCode::AdapterCrash,
            error.to_string(),
            codex_session_id,
            request_id,
            operation,
        )
    })?;
    stdin.write_all(b"\n").await.map_err(|error| {
        CodexLocalAdapterProcessError::new(
            CodexLocalErrorCode::AdapterCrash,
            error.to_string(),
            codex_session_id,
            request_id,
            operation,
        )
    })?;
    stdin.flush().await.map_err(|error| {
        CodexLocalAdapterProcessError::new(
            CodexLocalErrorCode::AdapterCrash,
            error.to_string(),
            codex_session_id,
            request_id,
            operation,
        )
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "the spawned reader task owns every handle it needs"
)]
fn spawn_local_stdout_reader(
    codex_session_id: String,
    startup_request_id: String,
    stdout: ChildStdout,
    store: CodexGatewayStore,
    events: EventBus,
    runtime: Arc<AsyncMutex<CodexLocalAdapterRuntime>>,
    idle_state: Arc<AsyncMutex<LocalCodexAdapterIdleState>>,
    pending_server_requests: Arc<DashMap<GatewayRequestId, CodexServerRequest>>,
    ready_tx: oneshot::Sender<std::result::Result<(), String>>,
) {
    tokio::spawn(async move {
        let mut ready_tx = Some(ready_tx);
        let mut stdout = BufReader::new(stdout);
        let mut pending = Vec::new();
        let mut discarding = None;
        loop {
            let line = read_bounded_line(
                &mut stdout,
                &mut pending,
                &mut discarding,
                MAX_PROTOCOL_LINE_BYTES,
            )
            .await;
            match line {
                Ok(Some(line)) => {
                    // Banners, stray prints and oversized frames are logged
                    // and skipped: one bad line must not end the session.
                    let value = match classify_line(line) {
                        ProviderRead::Frame(Value::Null) => continue,
                        ProviderRead::Frame(value) => value,
                        ProviderRead::Invalid { preview } => {
                            tracing::warn!(
                                codex_session_id = %codex_session_id,
                                preview = %preview,
                                "skipping Codex app-server stdout line that is not JSON"
                            );
                            continue;
                        }
                        ProviderRead::Oversized { bytes } => {
                            tracing::warn!(
                                codex_session_id = %codex_session_id,
                                bytes,
                                "skipping oversized Codex app-server stdout line"
                            );
                            continue;
                        }
                    };
                    if structured_ready_event(&value) {
                        if let Some(sender) = ready_tx.take() {
                            let _ = sender.send(Ok(()));
                        }
                        continue;
                    }
                    if ready_tx.is_some() {
                        continue;
                    }
                    match parse_local_reader_message(value) {
                        Ok(Some(CodexLocalAdapterReaderMessage::Event(event))) => {
                            apply_reader_event_runtime(&runtime, &idle_state, &event).await;
                            if let Ok(record) = store.append_event(&codex_session_id, event).await {
                                publish_codex_gateway_record_to_bus(&events, record).await;
                            }
                        }
                        Ok(Some(CodexLocalAdapterReaderMessage::ServerRequest(request))) => {
                            apply_reader_server_request_runtime(&runtime, &request).await;
                            pending_server_requests.insert(request.id.clone(), request.clone());
                            let event = CodexGatewayEvent::approval_pending(&request)
                                .or_else(|| CodexGatewayEvent::elicitation_pending(&request))
                                .unwrap_or_else(|| {
                                    CodexGatewayEvent::new(
                                        request.request_type.clone(),
                                        with_request_metadata(request.payload, &request.id),
                                    )
                                });
                            if let Ok(record) = store.append_event(&codex_session_id, event).await {
                                publish_codex_gateway_record_to_bus(&events, record).await;
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            append_reader_error(
                                &store,
                                &runtime,
                                CodexLocalErrorCode::MalformedEvent,
                                error,
                                Some(&startup_request_id),
                                "codex.local.turn",
                            )
                            .await;
                            break;
                        }
                    }
                }
                Ok(None) => {
                    if let Some(sender) = ready_tx.take() {
                        let _ = sender.send(Err(
                            "Codex app-server stdout closed before ready".to_string()
                        ));
                    } else if !reader_runtime_is_stopping_or_stopped(&runtime).await {
                        append_reader_error(
                            &store,
                            &runtime,
                            CodexLocalErrorCode::AdapterCrash,
                            "Codex app-server stdout closed".to_string(),
                            Some(&startup_request_id),
                            "codex.local.turn",
                        )
                        .await;
                    }
                    break;
                }
                Err(error) => {
                    if let Some(sender) = ready_tx.take() {
                        let _ = sender.send(Err(error.to_string()));
                    }
                    append_reader_error(
                        &store,
                        &runtime,
                        CodexLocalErrorCode::AdapterCrash,
                        error.to_string(),
                        Some(&startup_request_id),
                        "codex.local.turn",
                    )
                    .await;
                    break;
                }
            }
        }
    });
}

async fn reader_runtime_is_stopping_or_stopped(
    runtime: &Arc<AsyncMutex<CodexLocalAdapterRuntime>>,
) -> bool {
    matches!(
        runtime.lock().await.state,
        CodexLocalAdapterLifecycleState::Stopping | CodexLocalAdapterLifecycleState::Stopped
    )
}

fn parse_local_reader_message(
    value: Value,
) -> std::result::Result<Option<CodexLocalAdapterReaderMessage>, String> {
    if let Some(kind) = value.get("kind").and_then(Value::as_str) {
        return match kind {
            "event" => {
                let event_type = value
                    .get("type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "local Codex event frame missing type".to_string())?;
                let payload = value.get("payload").cloned().unwrap_or(Value::Null);
                Ok(Some(CodexLocalAdapterReaderMessage::Event(
                    CodexGatewayEvent::new(event_type, payload),
                )))
            }
            "server_request" => Ok(Some(CodexLocalAdapterReaderMessage::ServerRequest(
                serde_json::from_value(value).map_err(|error| error.to_string())?,
            ))),
            "response" => Ok(None),
            _ => Err(format!("unsupported local Codex frame kind: {kind}")),
        };
    }
    if let Some(method) = value.get("method").and_then(Value::as_str) {
        let payload = value.get("params").cloned().unwrap_or(Value::Null);
        if value.get("id").is_some() {
            let id = value_to_request_id(value.get("id")).unwrap_or_default();
            return Ok(Some(CodexLocalAdapterReaderMessage::ServerRequest(
                CodexServerRequest {
                    id,
                    wire_id: value.get("id").cloned(),
                    request_type: app_server_server_request_method_to_codex(method),
                    payload,
                },
            )));
        }
        return Ok(Some(CodexLocalAdapterReaderMessage::Event(
            CodexGatewayEvent::from_codex_notification(method, payload),
        )));
    }
    if value.get("id").is_some() && value.get("result").is_some() {
        return Ok(Some(CodexLocalAdapterReaderMessage::Event(
            CodexGatewayEvent::new(
                "codex.control.response",
                json!({
                    "requestId": value_to_request_id(value.get("id")).unwrap_or_default(),
                    "result": value.get("result").cloned().unwrap_or(Value::Null),
                }),
            ),
        )));
    }
    if value.get("id").is_some() && value.get("error").is_some() {
        return Ok(Some(CodexLocalAdapterReaderMessage::Event(
            CodexGatewayEvent::new(
                "codex.control.error",
                json!({
                    "requestId": value_to_request_id(value.get("id")).unwrap_or_default(),
                    "error": value.get("error").cloned().unwrap_or(Value::Null),
                }),
            ),
        )));
    }
    if let Some(event_type) = value.get("type").and_then(Value::as_str) {
        let payload = value.get("payload").cloned().unwrap_or_else(|| {
            let mut object = value.as_object().cloned().unwrap_or_default();
            object.remove("type");
            Value::Object(object)
        });
        return Ok(Some(CodexLocalAdapterReaderMessage::Event(
            CodexGatewayEvent::new(event_type, payload),
        )));
    }
    Err("local Codex frame missing kind, method, or type".to_string())
}

fn value_to_request_id(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(id)) => Some(id.clone()),
        Some(Value::Number(id)) => Some(id.to_string()),
        _ => None,
    }
}

fn app_server_server_request_method_to_codex(method: &str) -> String {
    match method {
        "item/commandExecution/requestApproval" => "codex.approval.commandExecution.request",
        "item/fileChange/requestApproval" => "codex.approval.fileChange.request",
        "item/permissions/requestApproval" => "codex.approval.permissions.request",
        "item/tool/requestUserInput" => "codex.tool.requestUserInput.request",
        "item/tool/call" => "codex.tool.call.request",
        "mcpServer/elicitation/request" => "codex.mcp.elicitation.request",
        "account/chatgptAuthTokens/refresh" => "codex.account.chatgptAuthTokens.refresh",
        other => other,
    }
    .to_string()
}

async fn apply_reader_event_runtime(
    runtime: &Arc<AsyncMutex<CodexLocalAdapterRuntime>>,
    idle_state: &Arc<AsyncMutex<LocalCodexAdapterIdleState>>,
    event: &CodexGatewayEvent,
) {
    let mut runtime = runtime.lock().await;
    match event.event_type.as_str() {
        "codex.turn.completed" => {
            if runtime.complete_mutating_command().is_ok() {
                idle_state.lock().await.record_turn_finished();
            }
        }
        "codex.turn.interrupted" => {
            if runtime.complete_mutating_command().is_ok() {
                idle_state.lock().await.record_turn_finished();
            }
        }
        "codex.control.error" => {
            if runtime.complete_mutating_command().is_ok() {
                idle_state.lock().await.record_turn_finished();
            }
        }
        "codex.turn.failed" | "codex.error" => runtime.fail(),
        _ => {}
    }
}

async fn apply_reader_server_request_runtime(
    runtime: &Arc<AsyncMutex<CodexLocalAdapterRuntime>>,
    request: &CodexServerRequest,
) {
    if is_approval_request_type(&request.request_type)
        || request.request_type == "codex.tool.requestUserInput.request"
        || request.request_type == "codex.mcp.elicitation.request"
    {
        let mut runtime = runtime.lock().await;
        let _ = runtime.wait_for_approval();
    }
}

async fn append_reader_error(
    store: &CodexGatewayStore,
    runtime: &Arc<AsyncMutex<CodexLocalAdapterRuntime>>,
    code: CodexLocalErrorCode,
    message: String,
    request_id: Option<&str>,
    operation: &str,
) {
    let mut runtime = runtime.lock().await;
    runtime.fail();
    let payload = CodexLocalErrorPayload {
        code,
        message,
        codex_session_id: runtime.codex_session_id.clone(),
        request_id: request_id.map(ToOwned::to_owned),
        operation: Some(operation.to_string()),
        upstream_request_id: None,
    };
    let _ = append_local_error_event(store, &runtime, &payload).await;
}

async fn publish_codex_gateway_record_to_bus(events: &EventBus, record: CodexGatewayEventRecord) {
    events
        .publish(EventRecord {
            time: record.time,
            event_id: record.event_id,
            event_type: record.event_type,
            workspace_id: None,
            window_id: None,
            pane_id: None,
            payload: json!({
                "cursor": record.cursor,
                "codex_session_id": record.session_id,
                "codex_thread_id": record.codex_thread_id,
                "codex_turn_id": record.codex_turn_id,
                "data": record.payload,
            }),
        })
        .await;
}

fn outbound_request_id(message: &CodexOutboundMessage) -> Option<String> {
    match message {
        CodexOutboundMessage::Request(request) => Some(request.id.clone()),
        CodexOutboundMessage::ServerResponse(response) => Some(response.id.clone()),
    }
}

fn outbound_operation(message: &CodexOutboundMessage) -> Option<String> {
    match message {
        CodexOutboundMessage::Request(request) => Some(match request.request_type.as_str() {
            "codex.turn.start" => "codex.local.turn".to_string(),
            "codex.turn.input" => "codex.local.input".to_string(),
            "codex.turn.steer" => "codex.local.steer".to_string(),
            "codex.turn.interrupt" => "codex.local.interrupt".to_string(),
            request_type => request_type.to_string(),
        }),
        CodexOutboundMessage::ServerResponse(response) => Some(response.response_type.clone()),
    }
}

fn outbound_message_to_jsonrpc(message: CodexOutboundMessage) -> Value {
    match message {
        CodexOutboundMessage::Request(request) => {
            let request_id = request.id.clone();
            let (method, params) = codex_request_to_app_server_method_and_params(request);
            json!({
                "id": request_id,
                "method": method,
                "params": params,
            })
        }
        CodexOutboundMessage::ServerResponse(response) => json!({
            "id": response.wire_id.unwrap_or(Value::String(response.id)),
            "result": response.payload,
        }),
    }
}

fn codex_backend_kind_for_method(method: &str) -> CodexBackendKind {
    match method {
        "mcpServer/tool/call"
        | "mcpServer/resource/read"
        | "mcpServer/oauth/login"
        | "mcpServerStatus/list"
        | "config/mcpServer/reload" => CodexBackendKind::Mcp,
        _ => CodexBackendKind::AppServer,
    }
}

fn codex_method_to_request_type(method: &str) -> String {
    match method {
        "turn/start" => "codex.turn.start".to_string(),
        "turn/steer" => "codex.turn.steer".to_string(),
        "turn/interrupt" => "codex.turn.interrupt".to_string(),
        "review/start" => "codex.review.start".to_string(),
        "item/commandExecution/requestApproval" => {
            "codex.approval.commandExecution.request".to_string()
        }
        "item/fileChange/requestApproval" => "codex.approval.fileChange.request".to_string(),
        "item/permissions/requestApproval" => "codex.approval.permissions.request".to_string(),
        "item/tool/requestUserInput" => "codex.tool.requestUserInput.request".to_string(),
        "mcpServer/elicitation/request" => "codex.mcp.elicitation.request".to_string(),
        "mcpServer/tool/call" => "codex.mcp.tool.call".to_string(),
        "mcpServer/resource/read" => "codex.mcp.resource.read".to_string(),
        "mcpServer/oauth/login" => "codex.mcp.oauth.login".to_string(),
        "mcpServerStatus/list" => "codex.mcp.server.listStatus".to_string(),
        "config/mcpServer/reload" => "codex.mcp.server.refresh".to_string(),
        other => other.to_string(),
    }
}

fn codex_request_to_app_server_method_and_params(request: CodexGatewayRequest) -> (String, Value) {
    let mut params = request.payload;
    let method = match request.request_type.as_str() {
        "codex.turn.start" => {
            normalize_turn_start_params(&mut params);
            "turn/start".to_string()
        }
        "codex.turn.input" => {
            normalize_turn_input_as_steer(&mut params);
            "turn/steer".to_string()
        }
        "codex.turn.steer" => {
            normalize_turn_steer_params(&mut params);
            "turn/steer".to_string()
        }
        "codex.turn.interrupt" => "turn/interrupt".to_string(),
        "codex.review.start" => "review/start".to_string(),
        "codex.mcp.server.listStatus" => "mcpServerStatus/list".to_string(),
        "codex.mcp.resource.read" => "mcpServer/resource/read".to_string(),
        "codex.mcp.tool.call" => "mcpServer/tool/call".to_string(),
        "codex.mcp.server.refresh" => "config/mcpServer/reload".to_string(),
        "codex.mcp.oauth.login" => "mcpServer/oauth/login".to_string(),
        other => other.to_string(),
    };
    (method, params)
}

fn apply_turn_start_overrides(
    params: &mut Value,
    approvals_reviewer: Option<String>,
    approval_policy: Option<Value>,
    sandbox_policy: Option<Value>,
    service_tier: Option<Value>,
) {
    let Some(object) = params.as_object_mut() else {
        return;
    };
    if let Some(reviewer) = approvals_reviewer {
        object.insert("approvalsReviewer".to_string(), json!(reviewer));
    }
    if let Some(approval_policy) = approval_policy {
        object.insert("approvalPolicy".to_string(), approval_policy);
    }
    if let Some(sandbox_policy) = sandbox_policy {
        object.insert("sandboxPolicy".to_string(), sandbox_policy);
    }
    if let Some(service_tier) = service_tier {
        object.insert("serviceTier".to_string(), service_tier);
    }
}

fn normalize_turn_start_params(params: &mut Value) {
    let Some(object) = params.as_object_mut() else {
        return;
    };
    // The outer API is camelCase, but upstream CollaborationMode::Settings
    // uses snake_case. Preserve the mode and its instructions on the wire.
    let Some(settings) = object
        .get_mut("collaborationMode")
        .and_then(|mode| mode.get_mut("settings"))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    for (client, wire) in [
        ("reasoningEffort", "reasoning_effort"),
        ("developerInstructions", "developer_instructions"),
    ] {
        if let Some(value) = settings.remove(client) {
            settings.insert(wire.to_owned(), value);
        }
    }
    settings
        .entry("developer_instructions".to_owned())
        .or_insert(Value::Null);
    settings
        .entry("reasoning_effort".to_owned())
        .or_insert(Value::Null);
}

fn normalize_turn_input_as_steer(params: &mut Value) {
    let Some(object) = params.as_object_mut() else {
        return;
    };
    if let Some(turn_id) = object.remove("turnId") {
        object.insert("expectedTurnId".to_string(), turn_id);
    }
}

fn normalize_turn_steer_params(params: &mut Value) {
    let Some(object) = params.as_object_mut() else {
        return;
    };
    if let Some(turn_id) = object.remove("turnId") {
        object.entry("expectedTurnId".to_owned()).or_insert(turn_id);
    }
}

async fn append_local_lifecycle_event(
    store: &CodexGatewayStore,
    runtime: &CodexLocalAdapterRuntime,
    request_id: Option<&str>,
    event_type: &str,
    operation: &str,
) -> CodexLocalAdapterProcessResult<()> {
    store
        .append_event(
            &runtime.codex_session_id,
            CodexGatewayEvent::new(
                event_type,
                json!({
                    "requestId": request_id,
                    "operation": operation,
                    "codexSessionId": &runtime.codex_session_id,
                    "lifecycleState": runtime.state,
                    "childProcess": &runtime.child_process,
                }),
            ),
        )
        .await
        .map(|_| ())
        .map_err(|error| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::AdapterCrash,
                error.to_string(),
                &runtime.codex_session_id,
                request_id,
                operation,
            )
        })
}

/// Marks a start attempt failed and journals its `codex.control.error`, so every
/// startup failure after `codex.control.starting` is recoverable from storage.
async fn fail_local_start(
    store: &CodexGatewayStore,
    runtime: &AsyncMutex<CodexLocalAdapterRuntime>,
    process_error: CodexLocalAdapterProcessError,
) -> CodexLocalAdapterProcessError {
    let mut runtime = runtime.lock().await;
    runtime.fail();
    match append_local_error_event(store, &runtime, &process_error.payload).await {
        Ok(()) => process_error,
        Err(persist_error) => persist_error,
    }
}

async fn append_local_error_event(
    store: &CodexGatewayStore,
    runtime: &CodexLocalAdapterRuntime,
    payload: &CodexLocalErrorPayload,
) -> CodexLocalAdapterProcessResult<()> {
    store
        .append_event(
            &runtime.codex_session_id,
            CodexGatewayEvent::new(
                "codex.control.error",
                json!({
                    "requestId": &payload.request_id,
                    "operation": &payload.operation,
                    "codexSessionId": &runtime.codex_session_id,
                    "lifecycleState": runtime.state,
                    "error": payload,
                }),
            ),
        )
        .await
        .map(|_| ())
        .map_err(|error| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::AdapterCrash,
                error.to_string(),
                &runtime.codex_session_id,
                payload.request_id.as_deref(),
                payload.operation.as_deref().unwrap_or("codex.local.start"),
            )
        })
}

async fn append_local_request_accepted_event(
    store: &CodexGatewayStore,
    runtime: &CodexLocalAdapterRuntime,
    request_id: &str,
    operation: &str,
    request_payload: &Value,
) -> CodexLocalAdapterProcessResult<()> {
    let mut payload = json!({
        "requestId": request_id,
        "operation": operation,
        "codexSessionId": &runtime.codex_session_id,
        "lifecycleState": runtime.state,
        "commandLane": &runtime.command_lane,
    });
    if let Some(object) = payload.as_object_mut() {
        for key in ["threadId", "turnId", "collaborationMode"] {
            if let Some(value) = request_payload.get(key) {
                object.insert(key.to_string(), value.clone());
            }
        }
    }
    store
        .append_event(
            &runtime.codex_session_id,
            CodexGatewayEvent::new("codex.control.request.accepted", payload),
        )
        .await
        .map(|_| ())
        .map_err(|error| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::AdapterCrash,
                error.to_string(),
                &runtime.codex_session_id,
                Some(request_id),
                operation,
            )
        })
}

async fn append_local_request_rejected_event(
    store: &CodexGatewayStore,
    runtime: &CodexLocalAdapterRuntime,
    payload: &CodexLocalErrorPayload,
) -> CodexLocalAdapterProcessResult<()> {
    store
        .append_event(
            &runtime.codex_session_id,
            CodexGatewayEvent::new(
                "codex.control.request.rejected",
                json!({
                    "requestId": &payload.request_id,
                    "operation": &payload.operation,
                    "codexSessionId": &runtime.codex_session_id,
                    "lifecycleState": runtime.state,
                    "commandLane": &runtime.command_lane,
                    "error": payload,
                }),
            ),
        )
        .await
        .map(|_| ())
        .map_err(|error| {
            CodexLocalAdapterProcessError::new(
                CodexLocalErrorCode::AdapterCrash,
                error.to_string(),
                &runtime.codex_session_id,
                payload.request_id.as_deref(),
                payload.operation.as_deref().unwrap_or("codex.local.turn"),
            )
        })
}

fn local_process_error_from_lifecycle(
    error: CodexLocalAdapterLifecycleError,
    request_id: &str,
    operation: &str,
) -> CodexLocalAdapterProcessError {
    let code = match error.kind {
        CodexLocalAdapterLifecycleErrorKind::CommandLaneBusy => CodexLocalErrorCode::SessionBusy,
        CodexLocalAdapterLifecycleErrorKind::AdapterUnavailable
        | CodexLocalAdapterLifecycleErrorKind::InvalidTransition
        | CodexLocalAdapterLifecycleErrorKind::SessionMismatch
        | CodexLocalAdapterLifecycleErrorKind::MissingChildProcess
        | CodexLocalAdapterLifecycleErrorKind::ChildProcessAlreadyOwned => {
            CodexLocalErrorCode::UnsupportedAction
        }
    };
    CodexLocalAdapterProcessError::new(
        code,
        error.message,
        &error.codex_session_id,
        Some(request_id),
        operation,
    )
}

impl CodexLocalAdapterRuntime {
    pub fn new(codex_session_id: impl Into<CodexGatewaySessionId>) -> Self {
        Self {
            codex_session_id: codex_session_id.into(),
            state: CodexLocalAdapterLifecycleState::Idle,
            child_process: None,
            command_lane: CodexLocalAdapterCommandLane {
                in_flight_command_id: None,
            },
        }
    }

    pub fn ensure_session(&self, codex_session_id: &str) -> CodexLocalAdapterLifecycleResult<()> {
        if self.codex_session_id == codex_session_id {
            Ok(())
        } else {
            Err(CodexLocalAdapterLifecycleError::session_mismatch(
                &self.codex_session_id,
                self.state,
                codex_session_id,
            ))
        }
    }

    pub fn start(&mut self) -> CodexLocalAdapterLifecycleResult<()> {
        match self.state {
            CodexLocalAdapterLifecycleState::Idle
            | CodexLocalAdapterLifecycleState::Stopped
            | CodexLocalAdapterLifecycleState::Failed => {
                self.child_process = None;
                self.command_lane.in_flight_command_id = None;
                self.state = CodexLocalAdapterLifecycleState::Starting;
                Ok(())
            }
            state => Err(CodexLocalAdapterLifecycleError::invalid_transition(
                &self.codex_session_id,
                state,
                CodexLocalAdapterLifecycleState::Starting,
            )),
        }
    }

    pub fn attach_child_process(
        &mut self,
        child_process: CodexLocalAdapterChildProcess,
    ) -> CodexLocalAdapterLifecycleResult<()> {
        if self.state != CodexLocalAdapterLifecycleState::Starting {
            return Err(CodexLocalAdapterLifecycleError::invalid_transition(
                &self.codex_session_id,
                self.state,
                CodexLocalAdapterLifecycleState::Ready,
            ));
        }
        if self.child_process.is_some() {
            return Err(
                CodexLocalAdapterLifecycleError::child_process_already_owned(
                    &self.codex_session_id,
                    self.state,
                ),
            );
        }

        self.child_process = Some(child_process);
        self.state = CodexLocalAdapterLifecycleState::Ready;
        Ok(())
    }

    pub fn fail(&mut self) {
        self.state = CodexLocalAdapterLifecycleState::Failed;
        self.command_lane.in_flight_command_id = None;
    }

    pub fn begin_mutating_command(
        &mut self,
        command_id: impl Into<CodexLocalAdapterCommandId>,
    ) -> CodexLocalAdapterLifecycleResult<()> {
        if self.state != CodexLocalAdapterLifecycleState::Ready {
            if let Some(command_id) = &self.command_lane.in_flight_command_id {
                return Err(CodexLocalAdapterLifecycleError::command_lane_busy(
                    &self.codex_session_id,
                    self.state,
                    command_id,
                ));
            }
            return Err(CodexLocalAdapterLifecycleError::adapter_unavailable(
                &self.codex_session_id,
                self.state,
            ));
        }
        if self.child_process.is_none() {
            return Err(CodexLocalAdapterLifecycleError::missing_child_process(
                &self.codex_session_id,
                self.state,
            ));
        }
        if let Some(command_id) = &self.command_lane.in_flight_command_id {
            return Err(CodexLocalAdapterLifecycleError::command_lane_busy(
                &self.codex_session_id,
                self.state,
                command_id,
            ));
        }

        self.command_lane.in_flight_command_id = Some(command_id.into());
        self.state = CodexLocalAdapterLifecycleState::Busy;
        Ok(())
    }

    pub fn wait_for_approval(&mut self) -> CodexLocalAdapterLifecycleResult<()> {
        if self.state != CodexLocalAdapterLifecycleState::Busy {
            return Err(CodexLocalAdapterLifecycleError::invalid_transition(
                &self.codex_session_id,
                self.state,
                CodexLocalAdapterLifecycleState::WaitingForApproval,
            ));
        }
        self.state = CodexLocalAdapterLifecycleState::WaitingForApproval;
        Ok(())
    }

    pub fn resume_after_approval(&mut self) -> CodexLocalAdapterLifecycleResult<()> {
        if self.state != CodexLocalAdapterLifecycleState::WaitingForApproval {
            return Err(CodexLocalAdapterLifecycleError::invalid_transition(
                &self.codex_session_id,
                self.state,
                CodexLocalAdapterLifecycleState::Busy,
            ));
        }
        self.state = CodexLocalAdapterLifecycleState::Busy;
        Ok(())
    }

    pub fn complete_mutating_command(&mut self) -> CodexLocalAdapterLifecycleResult<()> {
        match self.state {
            CodexLocalAdapterLifecycleState::Busy
            | CodexLocalAdapterLifecycleState::WaitingForApproval => {
                self.command_lane.in_flight_command_id = None;
                self.state = CodexLocalAdapterLifecycleState::Ready;
                Ok(())
            }
            state => Err(CodexLocalAdapterLifecycleError::invalid_transition(
                &self.codex_session_id,
                state,
                CodexLocalAdapterLifecycleState::Ready,
            )),
        }
    }

    pub fn begin_stopping(&mut self) -> CodexLocalAdapterLifecycleResult<()> {
        match self.state {
            CodexLocalAdapterLifecycleState::Starting
            | CodexLocalAdapterLifecycleState::Ready
            | CodexLocalAdapterLifecycleState::Busy
            | CodexLocalAdapterLifecycleState::WaitingForApproval
            | CodexLocalAdapterLifecycleState::Failed => {
                self.command_lane.in_flight_command_id = None;
                self.state = CodexLocalAdapterLifecycleState::Stopping;
                Ok(())
            }
            state => Err(CodexLocalAdapterLifecycleError::invalid_transition(
                &self.codex_session_id,
                state,
                CodexLocalAdapterLifecycleState::Stopping,
            )),
        }
    }

    pub fn finish_stopping(&mut self) -> CodexLocalAdapterLifecycleResult<()> {
        if self.state != CodexLocalAdapterLifecycleState::Stopping {
            return Err(CodexLocalAdapterLifecycleError::invalid_transition(
                &self.codex_session_id,
                self.state,
                CodexLocalAdapterLifecycleState::Stopped,
            ));
        }
        self.child_process = None;
        self.command_lane.in_flight_command_id = None;
        self.state = CodexLocalAdapterLifecycleState::Stopped;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodexGatewayEventRecord {
    pub session_id: CodexGatewaySessionId,
    pub event_id: CodexGatewayEventId,
    pub cursor: CodexGatewayCursor,
    #[serde(with = "crate::time::serde_timestamp")]
    pub time: Timestamp,
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_turn_id: Option<String>,
    pub payload: Value,
}

impl CodexGatewayEvent {
    pub fn review_started(request: &CodexGatewayRequest) -> Option<Self> {
        if request.request_type != "codex.review.start" {
            return None;
        }

        Some(Self {
            event_type: "codex.review.started".to_string(),
            payload: with_request_metadata(request.payload.clone(), &request.id),
        })
    }

    pub fn review_start_result(response: &CodexGatewayResponse) -> Option<Self> {
        if response.response_type != "codex.review.start.result" {
            return None;
        }

        let mut payload = response.payload.clone();
        if let Some(object) = payload.as_object_mut() {
            object.insert("requestId".to_string(), Value::String(response.id.clone()));
        }
        Some(Self {
            event_type: response.response_type.clone(),
            payload,
        })
    }

    pub fn mcp_request_dispatched(request: &CodexGatewayRequest) -> Option<Self> {
        if request.backend != CodexBackendKind::Mcp || !is_mcp_request_type(&request.request_type) {
            return None;
        }

        let event_type = match request.request_type.as_str() {
            "codex.mcp.tool.call" => "codex.mcp.tool.call.started",
            "codex.mcp.resource.read" => "codex.mcp.resource.read.started",
            "codex.mcp.server.listStatus" => "codex.mcp.server.listStatus.started",
            "codex.mcp.server.refresh" => "codex.mcp.server.refresh.started",
            "codex.mcp.oauth.login" => "codex.mcp.oauth.login.started",
            _ => return None,
        };

        let mut payload = with_request_metadata(request.payload.clone(), &request.id);
        if request.request_type == "codex.mcp.tool.call" {
            payload = with_mcp_metadata(payload, CodexMcpOutcome::Pending);
        }
        Some(Self::new(event_type, payload))
    }

    pub fn mcp_response_received(response: &CodexGatewayResponse) -> Result<Option<Self>> {
        if !is_mcp_response_type(&response.response_type) {
            return Ok(None);
        }

        let mut payload = response.payload.clone();
        if let Some(object) = payload.as_object_mut() {
            object.insert("requestId".to_string(), Value::String(response.id.clone()));
        }

        if response.response_type == "codex.mcp.tool.call.result" {
            payload = with_mcp_metadata(payload, mcp_outcome_from_response(response));
            return Ok(Some(Self::new("codex.mcp.tool.call.result", payload)));
        }

        Ok(Some(Self::new(response.response_type.clone(), payload)))
    }

    pub fn approval_pending(request: &CodexServerRequest) -> Option<Self> {
        if !is_approval_request_type(&request.request_type) {
            return None;
        }

        Some(Self {
            event_type: request.request_type.clone(),
            payload: with_approval_metadata(
                request.payload.clone(),
                &request.id,
                CodexApprovalOutcome::Pending,
            ),
        })
    }

    pub fn elicitation_pending(request: &CodexServerRequest) -> Option<Self> {
        if request.request_type != "codex.mcp.elicitation.request" {
            return None;
        }

        Some(Self::new(
            request.request_type.clone(),
            with_elicitation_metadata(
                request.payload.clone(),
                &request.id,
                CodexMcpElicitationOutcome::Pending,
            ),
        ))
    }

    pub fn approval_resolved(response: &CodexServerResponse) -> Result<Option<Self>> {
        if !is_approval_response_type(&response.response_type) {
            return Ok(None);
        }

        let outcome = approval_outcome_from_response(response)?;
        Ok(Some(Self {
            event_type: "codex.serverRequest.resolved".to_string(),
            payload: serde_json::to_value(CodexApprovalResolution {
                request_id: response.id.clone(),
                outcome,
                response_type: response.response_type.clone(),
                response: Value::String("[REDACTED]".to_owned()),
            })?,
        }))
    }

    pub fn elicitation_resolved(response: &CodexServerResponse) -> Result<Option<Self>> {
        if response.response_type != "codex.mcp.elicitation.respond" {
            return Ok(None);
        }

        let outcome = elicitation_outcome_from_response(response)?;
        Ok(Some(Self::new(
            "codex.mcp.elicitation.resolved",
            serde_json::to_value(CodexMcpElicitationResolution {
                request_id: response.id.clone(),
                outcome,
                response_type: response.response_type.clone(),
                response: Value::String("[REDACTED]".to_owned()),
            })?,
        )))
    }
}

impl CodexGatewayEventRecord {
    fn new(
        session_id: impl Into<CodexGatewaySessionId>,
        cursor: CodexGatewayCursor,
        event: CodexGatewayEvent,
    ) -> Self {
        let payload = event.payload;
        Self {
            session_id: session_id.into(),
            event_id: format!("evt_{}", Uuid::new_v4().simple()),
            cursor,
            time: Timestamp::now(),
            event_type: event.event_type,
            codex_thread_id: payload_string(&payload, &["threadId", "thread_id", "codexThreadId"]),
            codex_turn_id: payload_string(&payload, &["turnId", "turn_id", "codexTurnId"]),
            payload,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodexGatewayReplay {
    pub session_id: CodexGatewaySessionId,
    pub from_cursor: Option<CodexGatewayCursor>,
    pub next_cursor: Option<CodexGatewayCursor>,
    pub events: Vec<CodexGatewayEventRecord>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CodexGatewaySessionState {
    pub session_id: CodexGatewaySessionId,
    pub last_cursor: CodexGatewayCursor,
    pub threads: BTreeMap<String, Value>,
    pub turns: BTreeMap<String, Value>,
    pub reviews: BTreeMap<String, Value>,
    pub approvals: BTreeMap<String, Value>,
    pub plans: BTreeMap<String, Value>,
    pub mcp_servers: BTreeMap<String, Value>,
    pub mcp_resources: BTreeMap<String, Value>,
    pub mcp_tool_calls: BTreeMap<String, Value>,
    pub mcp_elicitations: BTreeMap<String, Value>,
    pub collaboration_modes: BTreeMap<String, CodexCollaborationMode>,
    pub plan_states: BTreeMap<String, CodexPlanState>,
    pub cloud_tasks: BTreeMap<String, Value>,
    pub cloud_task_attempts: BTreeMap<String, Vec<CodexCloudTaskTurnAttempt>>,
    pub cloud_task_apply_outcomes: BTreeMap<String, CodexCloudTaskApplyOutcome>,
    pub local_adapters: BTreeMap<String, Value>,
    pub events: BTreeMap<CodexGatewayEventId, CodexGatewayCursor>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexPlanState {
    pub plan_id: String,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub item_id: Option<String>,
    pub explanation: Option<String>,
    pub items: Vec<CodexPlanItem>,
    pub deltas: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexPlanItem {
    pub text: String,
    pub status: CodexPlanItemStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CodexPlanItemStatus {
    Pending,
    InProgress,
    Completed,
}

impl CodexGatewaySessionState {
    pub fn new(session_id: impl Into<CodexGatewaySessionId>) -> Self {
        Self {
            session_id: session_id.into(),
            ..Self::default()
        }
    }

    fn apply(&mut self, record: &CodexGatewayEventRecord) {
        self.last_cursor = self.last_cursor.max(record.cursor);
        self.events.insert(record.event_id.clone(), record.cursor);

        if let Some(thread_id) = &record.codex_thread_id {
            self.threads
                .insert(thread_id.clone(), record.payload.clone());
        }
        if let Some(turn_id) = &record.codex_turn_id {
            self.turns.insert(turn_id.clone(), record.payload.clone());
            if let Some(collaboration_mode) = record
                .payload
                .get("collaborationMode")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok())
            {
                self.collaboration_modes
                    .insert(turn_id.clone(), collaboration_mode);
            }
        }
        if record.event_type.contains("review") {
            if let Some(review_id) = payload_string(
                &record.payload,
                &[
                    "requestId",
                    "request_id",
                    "reviewId",
                    "review_id",
                    "reviewThreadId",
                    "review_thread_id",
                ],
            ) {
                self.reviews.insert(review_id, record.payload.clone());
            }
        }
        if record.event_type.contains("approval")
            || record.event_type.contains("permissions")
            || record.event_type == "codex.serverRequest.resolved"
        {
            if let Some(request_id) =
                payload_string(&record.payload, &["requestId", "request_id", "id"])
            {
                self.approvals.insert(request_id, record.payload.clone());
            }
        }
        if record.event_type.starts_with("codex.mcp.server")
            || record.event_type.starts_with("codex.mcp.oauth")
        {
            if let Some(server_name) =
                payload_string(&record.payload, &["server", "name", "serverName"])
            {
                self.mcp_servers.insert(server_name, record.payload.clone());
            } else if let Some(request_id) =
                payload_string(&record.payload, &["requestId", "request_id"])
            {
                self.mcp_servers.insert(request_id, record.payload.clone());
            }
        }
        if record.event_type.starts_with("codex.mcp.resource") {
            if let Some(resource_id) = payload_string(
                &record.payload,
                &["uri", "resourceUri", "requestId", "request_id"],
            ) {
                self.mcp_resources
                    .insert(resource_id, record.payload.clone());
            }
        }
        if record.event_type.starts_with("codex.mcp.tool") {
            if let Some(request_id) =
                payload_string(&record.payload, &["requestId", "request_id", "id"])
            {
                self.mcp_tool_calls
                    .insert(request_id, record.payload.clone());
            }
        }
        if record.event_type.starts_with("codex.mcp.elicitation") {
            if let Some(request_id) =
                payload_string(&record.payload, &["requestId", "request_id", "id"])
            {
                self.mcp_elicitations
                    .insert(request_id, record.payload.clone());
            }
        }
        if record.event_type == "codex.turn.planUpdated" {
            let plan_id = plan_id_for_payload(&record.payload, &record.event_id);
            let plan_state =
                self.plan_states
                    .entry(plan_id.clone())
                    .or_insert_with(|| CodexPlanState {
                        plan_id: plan_id.clone(),
                        thread_id: payload_string(&record.payload, &["threadId", "thread_id"]),
                        turn_id: payload_string(&record.payload, &["turnId", "turn_id"]),
                        item_id: payload_string(&record.payload, &["itemId", "item_id"]),
                        ..CodexPlanState::default()
                    });
            plan_state.thread_id = payload_string(&record.payload, &["threadId", "thread_id"]);
            plan_state.turn_id = payload_string(&record.payload, &["turnId", "turn_id"]);
            plan_state.explanation = payload_string(&record.payload, &["explanation"]);
            plan_state.items = plan_items_from_payload(&record.payload);
            self.plans.insert(plan_id, record.payload.clone());
        } else if record.event_type == "codex.plan.delta" {
            let plan_id = plan_id_for_payload(&record.payload, &record.event_id);
            let plan_state =
                self.plan_states
                    .entry(plan_id.clone())
                    .or_insert_with(|| CodexPlanState {
                        plan_id: plan_id.clone(),
                        thread_id: payload_string(&record.payload, &["threadId", "thread_id"]),
                        turn_id: payload_string(&record.payload, &["turnId", "turn_id"]),
                        item_id: payload_string(&record.payload, &["itemId", "item_id"]),
                        ..CodexPlanState::default()
                    });
            if let Some(delta) = payload_string(&record.payload, &["delta"]) {
                plan_state.deltas.push(delta);
            }
            self.plans.insert(plan_id, record.payload.clone());
        } else if record.event_type == "codex.item.completed"
            && is_completed_plan_item(&record.payload)
        {
            let plan_id = plan_id_for_payload(&record.payload, &record.event_id);
            self.plans.insert(plan_id.clone(), record.payload.clone());
            let item = record.payload.get("item").unwrap_or(&record.payload);
            let plan_state =
                self.plan_states
                    .entry(plan_id.clone())
                    .or_insert_with(|| CodexPlanState {
                        plan_id: plan_id.clone(),
                        thread_id: payload_string(&record.payload, &["threadId", "thread_id"]),
                        turn_id: payload_string(&record.payload, &["turnId", "turn_id"]),
                        item_id: payload_string(item, &["id"]),
                        ..CodexPlanState::default()
                    });
            plan_state.thread_id = payload_string(&record.payload, &["threadId", "thread_id"]);
            plan_state.turn_id = payload_string(&record.payload, &["turnId", "turn_id"]);
            plan_state.item_id = payload_string(item, &["id"]);
            plan_state.items = vec![CodexPlanItem {
                text: payload_string(item, &["text"]).unwrap_or_default(),
                status: CodexPlanItemStatus::Completed,
            }];
        }
        if record.event_type.starts_with("codex.cloudTask.") {
            self.apply_cloud_task_event(record);
        }
        if record.event_type.starts_with("codex.control.") {
            self.apply_local_adapter_event(record);
        }
    }

    fn apply_cloud_task_event(&mut self, record: &CodexGatewayEventRecord) {
        if let Some(task_id) = cloud_task_id_from_payload(&record.payload) {
            self.cloud_tasks
                .insert(task_id.clone(), record.payload.clone());

            if let Some(attempts) = record.payload.get("attempts").cloned().and_then(|value| {
                serde_json::from_value::<Vec<CodexCloudTaskTurnAttempt>>(value).ok()
            }) {
                self.cloud_task_attempts.insert(task_id.clone(), attempts);
            }

            if let Some(outcome) = cloud_task_apply_outcome_from_payload(&record.payload) {
                let key = payload_string(&record.payload, &["requestId", "request_id"])
                    .unwrap_or_else(|| task_id.clone());
                self.cloud_task_apply_outcomes.insert(key, outcome);
            }
        }
    }

    fn apply_local_adapter_event(&mut self, record: &CodexGatewayEventRecord) {
        if let Some(codex_session_id) = payload_string(&record.payload, &["codexSessionId"]) {
            self.local_adapters
                .insert(codex_session_id, record.payload.clone());
        }
    }
}

fn cloud_task_id_from_payload(payload: &Value) -> Option<String> {
    payload_string(payload, &["taskId", "task_id", "id"]).or_else(|| {
        payload
            .get("task")
            .and_then(|task| payload_string(task, &["taskId", "task_id", "id"]))
    })
}

fn cloud_task_apply_outcome_from_payload(payload: &Value) -> Option<CodexCloudTaskApplyOutcome> {
    let mut outcome: CodexCloudTaskApplyOutcome = payload
        .get("outcome")
        .cloned()
        .or_else(|| payload.get("applyOutcome").cloned())
        .and_then(|value| serde_json::from_value(value).ok())?;
    if outcome.task_id.is_none() {
        outcome.task_id = cloud_task_id_from_payload(payload);
    }
    if outcome.turn_id.is_none() {
        outcome.turn_id = payload_string(payload, &["turnId", "turn_id"]);
    }
    if outcome.attempt_placement.is_none() {
        outcome.attempt_placement = payload
            .get("attemptPlacement")
            .or_else(|| payload.get("attempt_placement"))
            .and_then(Value::as_i64);
    }
    if payload
        .get("preflight")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        outcome.preflight = true;
    }
    Some(outcome)
}

fn plan_id_for_payload(payload: &Value, fallback: &str) -> String {
    payload_string(payload, &["planId", "plan_id", "itemId", "item_id"])
        .or_else(|| {
            payload
                .get("item")
                .and_then(|item| payload_string(item, &["id"]))
        })
        .unwrap_or_else(|| fallback.to_string())
}

fn plan_items_from_payload(payload: &Value) -> Vec<CodexPlanItem> {
    payload
        .get("plan")
        .or_else(|| payload.get("items"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let text = payload_string(item, &["step", "text"])?;
                    let status = match payload_string(item, &["status"])
                        .unwrap_or_else(|| "pending".to_string())
                        .as_str()
                    {
                        "inProgress" | "in_progress" => CodexPlanItemStatus::InProgress,
                        "completed" => CodexPlanItemStatus::Completed,
                        _ => CodexPlanItemStatus::Pending,
                    };
                    Some(CodexPlanItem { text, status })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn is_completed_plan_item(payload: &Value) -> bool {
    let item = payload.get("item").unwrap_or(payload);
    payload_string(item, &["type"]).as_deref() == Some("plan")
}

#[derive(Clone)]
pub struct CodexGatewayStore {
    data_dir: PathBuf,
}

impl CodexGatewayStore {
    /// Opens the store, restricting any existing `codex_gateway` tree (which
    /// holds session transcripts) to the owner.
    pub fn new(data_dir: PathBuf) -> Self {
        let root = data_dir.join("codex_gateway");
        if let Err(error) = restrict_tree_to_owner(&root) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    path = %root.display(),
                    error = %error,
                    "failed to restrict CodeX gateway data to the owner"
                );
            }
        }
        Self { data_dir }
    }

    /// Creates the session directory and its `codex_gateway/sessions`
    /// parents owner-only (0700).
    async fn ensure_session_dir(&self, dir: &Path) -> Result<()> {
        if fs::try_exists(dir).await? {
            return Ok(());
        }
        let root = self.data_dir.join("codex_gateway");
        let dirs = [root.clone(), root.join("sessions"), dir.to_path_buf()];
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            for dir in dirs {
                crate::secure_fs::ensure_owner_only_dir(&dir)?;
            }
            Ok(())
        })
        .await
        .map_err(|error| AppError::Anyhow(error.into()))??;
        Ok(())
    }

    pub async fn append_event(
        &self,
        session_id: &str,
        mut event: CodexGatewayEvent,
    ) -> Result<CodexGatewayEventRecord> {
        redact_secrets(&mut event.payload);
        let lock = self.session_lock(session_id).lock_owned().await;
        let mut state = self.recover_session_locked(session_id).await?;
        let record = CodexGatewayEventRecord::new(session_id, state.last_cursor + 1, event);
        let dir = self.session_dir(session_id);
        self.ensure_session_dir(&dir).await?;
        let mut file = owner_only_options()
            .create(true)
            .append(true)
            .open(dir.join("events.jsonl"))
            .await?;
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        file.write_all(&line).await?;
        // `tokio::fs::File` finishes writes on the blocking pool; without the
        // flush a write could still be pending after the lock is released and
        // the next append could land before it.
        file.flush().await?;
        state.apply(&record);
        self.save_session_state(&state).await?;
        drop(lock);
        Ok(record)
    }

    pub async fn replay_events(
        &self,
        session_id: &str,
        after_cursor: Option<CodexGatewayCursor>,
        limit: usize,
    ) -> Result<CodexGatewayReplay> {
        let lock = self.session_lock(session_id).lock_owned().await;
        let events = self.read_events(session_id).await?;
        drop(lock);
        let from_cursor = after_cursor.unwrap_or(0);
        let mut replayed = events
            .into_iter()
            .filter(|event| event.cursor > from_cursor)
            .collect::<Vec<_>>();
        if replayed.len() > limit {
            replayed.truncate(limit);
        }
        let next_cursor = replayed.last().map(|event| event.cursor);
        Ok(CodexGatewayReplay {
            session_id: session_id.to_string(),
            from_cursor: after_cursor,
            next_cursor,
            events: replayed,
        })
    }

    pub async fn recover_session(&self, session_id: &str) -> Result<CodexGatewaySessionState> {
        let lock = self.session_lock(session_id).lock_owned().await;
        let state = self.recover_session_locked(session_id).await?;
        drop(lock);
        Ok(state)
    }

    pub async fn session_exists(&self, session_id: &str) -> Result<bool> {
        let dir = self.session_dir(session_id);
        Ok(fs::try_exists(dir.join("events.jsonl")).await?
            || fs::try_exists(dir.join("state.json")).await?)
    }

    async fn recover_session_locked(&self, session_id: &str) -> Result<CodexGatewaySessionState> {
        let mut state = CodexGatewaySessionState::new(session_id);
        for record in self.read_events(session_id).await? {
            state.apply(&record);
        }
        Ok(state)
    }

    async fn save_session_state(&self, state: &CodexGatewaySessionState) -> Result<()> {
        let dir = self.session_dir(&state.session_id);
        self.ensure_session_dir(&dir).await?;
        let mut file = owner_only_options()
            .create(true)
            .write(true)
            .truncate(true)
            .open(dir.join("state.json"))
            .await?;
        file.write_all(&serde_json::to_vec_pretty(state)?).await?;
        file.flush().await?;
        Ok(())
    }

    async fn read_events(&self, session_id: &str) -> Result<Vec<CodexGatewayEventRecord>> {
        let path = self.session_dir(session_id).join("events.jsonl");
        let file = match fs::File::open(path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut lines = BufReader::new(file).lines();
        let mut events = Vec::new();
        while let Some(line) = lines.next_line().await? {
            if !line.trim().is_empty() {
                let record: CodexGatewayEventRecord = serde_json::from_str(&line)?;
                if record.session_id != session_id {
                    return Err(AppError::InvalidRequest(format!(
                        "CodeX gateway event session mismatch: expected {session_id}, found {}",
                        record.session_id
                    )));
                }
                let expected_cursor = events.len() as u64 + 1;
                if record.cursor != expected_cursor {
                    return Err(AppError::InvalidRequest(format!(
                        "CodeX gateway cursor gap in session {session_id}: expected {expected_cursor}, found {}",
                        record.cursor
                    )));
                }
                events.push(record);
            }
        }
        Ok(events)
    }

    fn session_lock(&self, session_id: &str) -> Arc<AsyncMutex<()>> {
        static LOCKS: OnceLock<StdMutex<BTreeMap<PathBuf, Arc<AsyncMutex<()>>>>> = OnceLock::new();
        let key = self.session_dir(session_id);
        let mut locks = LOCKS
            .get_or_init(|| StdMutex::new(BTreeMap::new()))
            .lock()
            .expect("CodeX gateway lock registry is poisoned");
        locks
            .entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    fn session_dir(&self, session_id: &str) -> PathBuf {
        let component = legacy_session_component(session_id);
        self.data_dir
            .join("codex_gateway")
            .join("sessions")
            .join(component)
    }
}

/// Open options that create files owner-only (0600 on Unix).
fn owner_only_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    options
}

/// Restricts `root` and everything below it to the owner: directories 0700,
/// files 0600. Symlinks are neither followed nor changed. Entries removed
/// during the walk are skipped; only a missing `root` is an error.
fn restrict_tree_to_owner(root: &Path) -> std::io::Result<()> {
    restrict_tree_with(root, &mut crate::secure_fs::set_owner_only)
}

fn restrict_tree_with(
    root: &Path,
    restrict: &mut impl FnMut(&Path, bool) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(root)?;
    if metadata.is_dir() {
        restrict(root, true)?;
        for entry in std::fs::read_dir(root)? {
            let walked = entry.and_then(|entry| restrict_tree_with(&entry.path(), restrict));
            match walked {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                walked => walked?,
            }
        }
    } else if metadata.is_file() {
        restrict(root, false)?;
    }
    Ok(())
}

fn legacy_session_component(session_id: &str) -> String {
    let safe = !session_id.is_empty()
        && session_id.len() <= 128
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        && session_id != "."
        && session_id != "..";
    if safe {
        return session_id.to_owned();
    }

    let digest = Sha256::digest(session_id.as_bytes());
    format!("legacy_{}", URL_SAFE_NO_PAD.encode(digest))
}

fn with_request_metadata(mut payload: Value, request_id: &str) -> Value {
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "requestId".to_string(),
            Value::String(request_id.to_string()),
        );
    }
    payload
}

fn with_approval_metadata(
    mut payload: Value,
    request_id: &str,
    outcome: CodexApprovalOutcome,
) -> Value {
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "requestId".to_string(),
            Value::String(request_id.to_string()),
        );
        object.insert(
            "outcome".to_string(),
            serde_json::to_value(outcome).expect("approval outcome serializes"),
        );
    }
    payload
}

fn with_mcp_metadata(mut payload: Value, outcome: CodexMcpOutcome) -> Value {
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "outcome".to_string(),
            serde_json::to_value(outcome).expect("MCP outcome serializes"),
        );
    }
    payload
}

fn with_elicitation_metadata(
    mut payload: Value,
    request_id: &str,
    outcome: CodexMcpElicitationOutcome,
) -> Value {
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "requestId".to_string(),
            Value::String(request_id.to_string()),
        );
        object.insert(
            "outcome".to_string(),
            serde_json::to_value(outcome).expect("elicitation outcome serializes"),
        );
    }
    payload
}

fn is_mcp_request_type(request_type: &str) -> bool {
    matches!(
        request_type,
        "codex.mcp.server.listStatus"
            | "codex.mcp.resource.read"
            | "codex.mcp.tool.call"
            | "codex.mcp.server.refresh"
            | "codex.mcp.oauth.login"
    )
}

fn is_mcp_response_type(response_type: &str) -> bool {
    matches!(
        response_type,
        "codex.mcp.server.listStatus.result"
            | "codex.mcp.resource.read.result"
            | "codex.mcp.tool.call.result"
            | "codex.mcp.server.refresh.result"
            | "codex.mcp.oauth.login.result"
    )
}

fn mcp_outcome_from_response(response: &CodexGatewayResponse) -> CodexMcpOutcome {
    if payload_string(&response.payload, &["error", "message"]).is_some()
        || response
            .payload
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        CodexMcpOutcome::Failed
    } else {
        CodexMcpOutcome::Succeeded
    }
}

fn elicitation_outcome_from_response(
    response: &CodexServerResponse,
) -> Result<CodexMcpElicitationOutcome> {
    let Some(action) = payload_string(&response.payload, &["action", "outcome", "decision"]) else {
        return Err(AppError::InvalidRequest(format!(
            "missing CodeX MCP elicitation action for request {}",
            response.id
        )));
    };

    match action.to_ascii_lowercase().as_str() {
        "accept" | "accepted" => Ok(CodexMcpElicitationOutcome::Accepted),
        "decline" | "declined" | "deny" | "denied" => Ok(CodexMcpElicitationOutcome::Declined),
        "cancel" | "cancelled" | "canceled" => Ok(CodexMcpElicitationOutcome::Cancelled),
        other => Err(AppError::InvalidRequest(format!(
            "unknown CodeX MCP elicitation action {other} for request {}",
            response.id
        ))),
    }
}

fn is_approval_request_type(request_type: &str) -> bool {
    matches!(
        request_type,
        "codex.approval.commandExecution.request"
            | "codex.approval.fileChange.request"
            | "codex.approval.permissions.request"
            | "codex.tool.requestUserInput.request"
            | "codex.tool.call.request"
            | "codex.account.chatgptAuthTokens.refresh"
    )
}

fn is_approval_response_type(response_type: &str) -> bool {
    matches!(
        response_type,
        "codex.approval.commandExecution.respond"
            | "codex.approval.fileChange.respond"
            | "codex.approval.permissions.respond"
            | "codex.tool.requestUserInput.respond"
            | "codex.tool.call.respond"
            | "codex.account.chatgptAuthTokens.refresh.respond"
    )
}

fn approval_outcome_from_response(response: &CodexServerResponse) -> Result<CodexApprovalOutcome> {
    if let Some(decision) = payload_string(&response.payload, &["decision", "outcome", "status"]) {
        return match decision.to_ascii_lowercase().as_str() {
            "accept" | "accepted" | "approve" | "approved" | "allow" | "allowed" => {
                Ok(CodexApprovalOutcome::Accepted)
            }
            "deny" | "denied" | "reject" | "rejected" | "decline" | "declined" => {
                Ok(CodexApprovalOutcome::Denied)
            }
            other => Err(AppError::InvalidRequest(format!(
                "unknown CodeX approval decision {other} for request {}",
                response.id
            ))),
        };
    }

    if response.response_type == "codex.approval.permissions.respond" {
        return Ok(if permissions_response_grants_anything(&response.payload) {
            CodexApprovalOutcome::Accepted
        } else {
            CodexApprovalOutcome::Denied
        });
    }

    if response.response_type == "codex.permissions.request.respond" {
        return Ok(CodexApprovalOutcome::Accepted);
    }

    Err(AppError::InvalidRequest(format!(
        "missing CodeX approval decision for request {}",
        response.id
    )))
}

fn permissions_response_grants_anything(payload: &Value) -> bool {
    let Some(permissions) = payload.get("permissions").and_then(Value::as_object) else {
        return false;
    };

    permissions.values().any(|value| match value {
        Value::Null => false,
        Value::Object(object) => !object.is_empty(),
        Value::Array(array) => !array.is_empty(),
        Value::Bool(value) => *value,
        Value::String(value) => !value.is_empty(),
        Value::Number(_) => true,
    })
}

fn payload_string(payload: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| payload.get(key).and_then(Value::as_str))
        .map(ToString::to_string)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodexServerRequest {
    pub id: GatewayRequestId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_id: Option<Value>,
    #[serde(rename = "type")]
    pub request_type: String,
    pub payload: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodexServerResponse {
    pub id: GatewayRequestId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_id: Option<Value>,
    #[serde(rename = "type")]
    pub response_type: String,
    pub payload: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodexInboundMessage {
    Response(CodexGatewayResponse),
    Event(CodexGatewayEvent),
    ServerRequest(CodexServerRequest),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodexOutboundMessage {
    Request(CodexGatewayRequest),
    ServerResponse(CodexServerResponse),
}

#[async_trait]
pub trait CodexGatewayTransport: Send + Sync {
    async fn send(&self, message: CodexOutboundMessage) -> Result<()>;
}

#[derive(Clone)]
pub struct CodexGatewayAdapter {
    transport: Arc<dyn CodexGatewayTransport>,
    pending_requests: Arc<DashMap<GatewayRequestId, CodexGatewayRequest>>,
    pending_server_requests: Arc<DashMap<GatewayRequestId, CodexServerRequest>>,
    events: mpsc::UnboundedSender<CodexGatewayEvent>,
    server_requests: mpsc::UnboundedSender<CodexServerRequest>,
}

impl CodexGatewayAdapter {
    pub fn new(
        transport: Arc<dyn CodexGatewayTransport>,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<CodexGatewayEvent>,
        mpsc::UnboundedReceiver<CodexServerRequest>,
    ) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (server_requests_tx, server_requests_rx) = mpsc::unbounded_channel();
        (
            Self {
                transport,
                pending_requests: Arc::new(DashMap::new()),
                pending_server_requests: Arc::new(DashMap::new()),
                events: events_tx,
                server_requests: server_requests_tx,
            },
            events_rx,
            server_requests_rx,
        )
    }

    pub async fn dispatch_request(&self, request: CodexGatewayRequest) -> Result<()> {
        self.pending_requests
            .insert(request.id.clone(), request.clone());
        if let Some(event) = CodexGatewayEvent::review_started(&request) {
            self.events.send(event).map_err(|_| {
                AppError::InvalidRequest("CodeX gateway event receiver is closed".to_string())
            })?;
        }
        if let Some(event) = CodexGatewayEvent::mcp_request_dispatched(&request) {
            self.events.send(event).map_err(|_| {
                AppError::InvalidRequest("CodeX gateway event receiver is closed".to_string())
            })?;
        }
        self.transport
            .send(CodexOutboundMessage::Request(request))
            .await
    }

    pub async fn respond_to_server_request(&self, response: CodexServerResponse) -> Result<()> {
        let request = {
            let Some(request) = self.pending_server_requests.get(&response.id) else {
                return Err(AppError::InvalidRequest(format!(
                    "unknown CodeX server request id {}",
                    response.id
                )));
            };
            request.clone()
        };

        let resolved_event = if request.request_type == "codex.tool.requestUserInput.request" {
            Some(CodexGatewayEvent::new(
                "codex.serverRequest.resolved",
                json!({
                    "requestId": response.id,
                    "threadId": payload_string(&request.payload, &["threadId", "thread_id", "codexThreadId"]),
                }),
            ))
        } else {
            CodexGatewayEvent::approval_resolved(&response)?
                .or(CodexGatewayEvent::elicitation_resolved(&response)?)
        };

        let mut outbound_response = response;
        if outbound_response.wire_id.is_none() {
            outbound_response.wire_id = request.wire_id.clone();
        }

        self.transport
            .send(CodexOutboundMessage::ServerResponse(outbound_response))
            .await?;
        self.pending_server_requests.remove(&request.id);

        if let Some(event) = resolved_event {
            self.events.send(event).map_err(|_| {
                AppError::InvalidRequest("CodeX gateway event receiver is closed".to_string())
            })?;
        }

        Ok(())
    }

    pub fn handle_inbound(
        &self,
        message: CodexInboundMessage,
    ) -> Result<Option<CodexGatewayResponse>> {
        match message {
            CodexInboundMessage::Response(response) => {
                self.pending_requests.remove(&response.id);
                if let Some(event) = CodexGatewayEvent::review_start_result(&response) {
                    self.events.send(event).map_err(|_| {
                        AppError::InvalidRequest(
                            "CodeX gateway event receiver is closed".to_string(),
                        )
                    })?;
                }
                if let Some(event) = CodexGatewayEvent::mcp_response_received(&response)? {
                    self.events.send(event).map_err(|_| {
                        AppError::InvalidRequest(
                            "CodeX gateway event receiver is closed".to_string(),
                        )
                    })?;
                }
                Ok(Some(response))
            }
            CodexInboundMessage::Event(event) => {
                self.events.send(event).map_err(|_| {
                    AppError::InvalidRequest("CodeX gateway event receiver is closed".to_string())
                })?;
                Ok(None)
            }
            CodexInboundMessage::ServerRequest(request) => {
                self.pending_server_requests
                    .insert(request.id.clone(), request.clone());
                if let Some(event) = CodexGatewayEvent::approval_pending(&request) {
                    self.events.send(event).map_err(|_| {
                        AppError::InvalidRequest(
                            "CodeX gateway event receiver is closed".to_string(),
                        )
                    })?;
                }
                if let Some(event) = CodexGatewayEvent::elicitation_pending(&request) {
                    self.events.send(event).map_err(|_| {
                        AppError::InvalidRequest(
                            "CodeX gateway event receiver is closed".to_string(),
                        )
                    })?;
                }
                self.server_requests.send(request).map_err(|_| {
                    AppError::InvalidRequest(
                        "CodeX gateway server-request receiver is closed".to_string(),
                    )
                })?;
                Ok(None)
            }
        }
    }

    pub fn has_pending_request(&self, id: &str) -> bool {
        self.pending_requests.contains_key(id)
    }

    pub fn has_pending_server_request(&self, id: &str) -> bool {
        self.pending_server_requests.contains_key(id)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::json;
    use tokio::sync::Mutex;

    use super::*;

    #[test]
    fn restricting_the_tree_skips_entries_removed_during_the_walk() {
        let root = std::env::temp_dir().join(format!("todex-restrict-{}", Uuid::new_v4()));
        std::fs::create_dir_all(root.join("gone_dir/inner")).unwrap();
        std::fs::write(root.join("gone_file"), b"x").unwrap();
        std::fs::write(root.join("kept"), b"x").unwrap();
        let mut restricted = Vec::new();
        restrict_tree_with(&root, &mut |path: &Path, directory: bool| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            match name.as_str() {
                // Deleted between listing and restricting its entries.
                "gone_dir" => {
                    std::fs::remove_dir_all(path)?;
                    return Ok(());
                }
                // Deleted between listing and restricting it.
                "gone_file" => {
                    std::fs::remove_file(path)?;
                    return Err(std::io::ErrorKind::NotFound.into());
                }
                _ => {}
            }
            crate::secure_fs::set_owner_only(path, directory)?;
            restricted.push(name);
            Ok(())
        })
        .unwrap();
        assert!(restricted.contains(&"kept".to_owned()), "{restricted:?}");
        assert!(!restricted.contains(&"inner".to_owned()), "{restricted:?}");
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            restrict_tree_to_owner(&root).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gateway_store_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let data_dir = std::env::temp_dir().join(format!("todex-gateway-perms-{}", Uuid::new_v4()));
        let store = CodexGatewayStore::new(data_dir.clone());
        store
            .append_event(
                "session-perms",
                CodexGatewayEvent::new("codex.test", json!({"text": "secret"})),
            )
            .await
            .unwrap();
        let root = data_dir.join("codex_gateway");
        let session = store.session_dir("session-perms");
        for dir in [root.clone(), root.join("sessions"), session.clone()] {
            assert_eq!(mode(&dir), 0o700, "{}", dir.display());
        }
        for file in [session.join("events.jsonl"), session.join("state.json")] {
            assert_eq!(mode(&file), 0o600, "{}", file.display());
        }

        // An existing tree from an older daemon is tightened on startup.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(
            session.join("events.jsonl"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let _store = CodexGatewayStore::new(data_dir.clone());
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&session), 0o700);
        assert_eq!(mode(&session.join("events.jsonl")), 0o600);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[derive(Default)]
    struct RecordingTransport {
        sent: Mutex<Vec<CodexOutboundMessage>>,
    }

    impl RecordingTransport {
        async fn sent(&self) -> Vec<CodexOutboundMessage> {
            self.sent.lock().await.clone()
        }
    }

    #[async_trait]
    impl CodexGatewayTransport for RecordingTransport {
        async fn send(&self, message: CodexOutboundMessage) -> Result<()> {
            self.sent.lock().await.push(message);
            Ok(())
        }
    }

    struct FailingTransport;

    #[async_trait]
    impl CodexGatewayTransport for FailingTransport {
        async fn send(&self, _message: CodexOutboundMessage) -> Result<()> {
            Err(AppError::InvalidRequest(
                "transport write failed".to_string(),
            ))
        }
    }

    #[test]
    fn local_adapter_lifecycle_serializes_exact_state_names() {
        let states = [
            CodexLocalAdapterLifecycleState::Idle,
            CodexLocalAdapterLifecycleState::Starting,
            CodexLocalAdapterLifecycleState::Ready,
            CodexLocalAdapterLifecycleState::Busy,
            CodexLocalAdapterLifecycleState::WaitingForApproval,
            CodexLocalAdapterLifecycleState::Stopping,
            CodexLocalAdapterLifecycleState::Stopped,
            CodexLocalAdapterLifecycleState::Failed,
        ];

        let names = states
            .into_iter()
            .map(|state| serde_json::to_value(state).unwrap())
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            vec![
                json!("idle"),
                json!("starting"),
                json!("ready"),
                json!("busy"),
                json!("waiting_for_approval"),
                json!("stopping"),
                json!("stopped"),
                json!("failed"),
            ]
        );
    }

    #[test]
    fn local_adapter_lifecycle_tracks_single_session_child_and_command_lane() {
        let mut runtime = CodexLocalAdapterRuntime::new("cdxs_local_1");

        assert_eq!(runtime.state, CodexLocalAdapterLifecycleState::Idle);
        assert!(runtime.command_lane.is_idle());
        runtime.ensure_session("cdxs_local_1").unwrap();
        runtime.start().unwrap();
        assert_eq!(runtime.state, CodexLocalAdapterLifecycleState::Starting);
        runtime
            .attach_child_process(CodexLocalAdapterChildProcess { pid: 4242 })
            .unwrap();
        assert_eq!(runtime.state, CodexLocalAdapterLifecycleState::Ready);
        assert_eq!(
            runtime.child_process.as_ref().map(|child| child.pid),
            Some(4242)
        );

        runtime.begin_mutating_command("cmd-1").unwrap();
        assert_eq!(runtime.state, CodexLocalAdapterLifecycleState::Busy);
        assert_eq!(
            runtime.command_lane.in_flight_command_id.as_deref(),
            Some("cmd-1")
        );
        runtime.wait_for_approval().unwrap();
        assert_eq!(
            runtime.state,
            CodexLocalAdapterLifecycleState::WaitingForApproval
        );
        runtime.resume_after_approval().unwrap();
        runtime.complete_mutating_command().unwrap();
        assert_eq!(runtime.state, CodexLocalAdapterLifecycleState::Ready);
        assert!(runtime.command_lane.is_idle());

        runtime.begin_stopping().unwrap();
        assert_eq!(runtime.state, CodexLocalAdapterLifecycleState::Stopping);
        runtime.finish_stopping().unwrap();
        assert_eq!(runtime.state, CodexLocalAdapterLifecycleState::Stopped);
        assert!(runtime.child_process.is_none());
    }

    #[test]
    fn local_adapter_lifecycle_rejects_invalid_transitions_with_typed_errors() {
        let mut runtime = CodexLocalAdapterRuntime::new("cdxs_local_1");

        let error = runtime
            .begin_mutating_command("cmd-before-ready")
            .unwrap_err();
        assert_eq!(
            error.kind,
            CodexLocalAdapterLifecycleErrorKind::AdapterUnavailable
        );
        assert_eq!(error.state, CodexLocalAdapterLifecycleState::Idle);

        runtime.start().unwrap();
        let error = runtime.start().unwrap_err();
        assert_eq!(
            error.kind,
            CodexLocalAdapterLifecycleErrorKind::InvalidTransition
        );
        assert_eq!(error.state, CodexLocalAdapterLifecycleState::Starting);

        runtime
            .attach_child_process(CodexLocalAdapterChildProcess { pid: 4242 })
            .unwrap();
        runtime.fail();
        assert_eq!(runtime.state, CodexLocalAdapterLifecycleState::Failed);
        assert!(runtime.command_lane.is_idle());
        runtime.start().unwrap();
        runtime
            .attach_child_process(CodexLocalAdapterChildProcess { pid: 4242 })
            .unwrap();
        let error = runtime
            .attach_child_process(CodexLocalAdapterChildProcess { pid: 4243 })
            .unwrap_err();
        assert_eq!(
            error.kind,
            CodexLocalAdapterLifecycleErrorKind::InvalidTransition
        );
        assert_eq!(error.state, CodexLocalAdapterLifecycleState::Ready);

        let error = runtime.ensure_session("cdxs_other").unwrap_err();
        assert_eq!(
            error.kind,
            CodexLocalAdapterLifecycleErrorKind::SessionMismatch
        );
        assert_eq!(error.codex_session_id, "cdxs_local_1");
    }

    #[tokio::test]
    async fn control_error_completes_in_flight_command_without_failing_runtime() {
        let runtime = Arc::new(AsyncMutex::new({
            let mut runtime = CodexLocalAdapterRuntime::new("cdxs_local_1");
            runtime.start().unwrap();
            runtime
                .attach_child_process(CodexLocalAdapterChildProcess { pid: 4242 })
                .unwrap();
            runtime.begin_mutating_command("msg-1").unwrap();
            runtime
        }));
        let idle_state = Arc::new(AsyncMutex::new(LocalCodexAdapterIdleState::new()));

        apply_reader_event_runtime(
            &runtime,
            &idle_state,
            &CodexGatewayEvent::new(
                "codex.control.error",
                json!({
                    "requestId": "msg-1",
                    "error": {
                        "code": -32600,
                        "message": "invalid thread id"
                    }
                }),
            ),
        )
        .await;

        let runtime = runtime.lock().await;
        assert_eq!(runtime.state, CodexLocalAdapterLifecycleState::Ready);
        assert!(runtime.command_lane.is_idle());
    }

    #[test]
    fn local_adapter_lifecycle_rejects_concurrent_mutating_commands() {
        let mut runtime = CodexLocalAdapterRuntime::new("cdxs_local_1");
        runtime.start().unwrap();
        runtime
            .attach_child_process(CodexLocalAdapterChildProcess { pid: 4242 })
            .unwrap();
        runtime.begin_mutating_command("cmd-1").unwrap();

        let error = runtime.begin_mutating_command("cmd-2").unwrap_err();

        assert_eq!(
            error.kind,
            CodexLocalAdapterLifecycleErrorKind::CommandLaneBusy
        );
        assert_eq!(error.state, CodexLocalAdapterLifecycleState::Busy);
        assert_eq!(error.in_flight_command_id.as_deref(), Some("cmd-1"));
        assert_eq!(
            runtime.command_lane.in_flight_command_id.as_deref(),
            Some("cmd-1")
        );
    }

    #[test]
    fn turn_start_request_serializes_collaboration_mode_separately_from_input() {
        let request = CodexGatewayRequest::turn_start(
            "turn-start-1",
            "thread-1",
            json!([{ "type": "text", "text": "Plan this", "textElements": [] }]),
            Some(CodexCollaborationMode {
                mode: CodexModeKind::Plan,
                settings: CodexCollaborationSettings {
                    model: "mock-model".to_string(),
                    reasoning_effort: None,
                    developer_instructions: None,
                },
            }),
        );

        assert_eq!(request.request_type, "codex.turn.start");
        assert_eq!(request.payload["threadId"], "thread-1");
        assert_eq!(request.payload["input"][0]["text"], "Plan this");
        assert_eq!(request.payload["collaborationMode"]["mode"], "plan");
        assert_eq!(
            request.payload["collaborationMode"]["settings"]["model"],
            "mock-model"
        );
    }

    #[test]
    fn turn_start_app_server_params_project_mobile_config_overrides() {
        let mut request = CodexGatewayRequest::turn_start(
            "turn-start-1",
            "thread-1",
            json!([{ "type": "text", "text": "Plan this" }]),
            Some(CodexCollaborationMode {
                mode: CodexModeKind::Plan,
                settings: CodexCollaborationSettings {
                    model: "gpt-5.4".to_string(),
                    reasoning_effort: Some("high".to_string()),
                    developer_instructions: None,
                },
            }),
        );
        apply_turn_start_overrides(
            &mut request.payload,
            Some("auto_review".to_owned()),
            Some(json!("on-request")),
            Some(json!({
                "type": "workspaceWrite",
                "writableRoots": [],
                "networkAccess": false,
                "excludeTmpdirEnvVar": false,
                "excludeSlashTmp": false
            })),
            Some(json!("priority")),
        );

        let (method, params) = codex_request_to_app_server_method_and_params(request);

        assert_eq!(method, "turn/start");
        assert_eq!(params["threadId"], "thread-1");
        assert_eq!(params["collaborationMode"]["settings"]["model"], "gpt-5.4");
        assert_eq!(
            params["collaborationMode"]["settings"]["reasoning_effort"],
            "high"
        );
        assert_eq!(params["approvalPolicy"], "on-request");
        assert_eq!(params["approvalsReviewer"], "auto_review");
        assert_eq!(params["sandboxPolicy"]["type"], "workspaceWrite");
        assert_eq!(params["serviceTier"], "priority");
        assert_eq!(params["collaborationMode"]["mode"], "plan");
        assert_eq!(
            params["collaborationMode"]["settings"]["developer_instructions"],
            Value::Null
        );
    }

    #[test]
    fn steer_uses_native_turn_as_precondition_when_no_override_is_supplied() {
        let request = CodexGatewayRequest::turn_steer(
            "steer",
            "thread",
            "active-turn",
            None,
            json!([{"type":"text","text":"continue"}]),
        );
        let (method, params) = codex_request_to_app_server_method_and_params(request);
        assert_eq!(method, "turn/steer");
        assert_eq!(params["expectedTurnId"], "active-turn");
        assert!(params.get("turnId").is_none());
    }

    #[test]
    fn maps_upstream_plan_notification_to_typed_gateway_plan_delta() {
        let event = CodexGatewayEvent::from_codex_notification(
            "item/plan/delta",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "turn-1-plan",
                "delta": "- first\n"
            }),
        );

        assert_eq!(event.event_type, "codex.plan.delta");
        assert_eq!(event.payload["delta"], "- first\n");
    }

    #[tokio::test]
    async fn gateway_store_persists_plan_mode_items_and_deltas() {
        let root = unique_tmp_dir("todex-codex-plan-mode");
        let store = CodexGatewayStore::new(root.clone());
        let collaboration_mode = CodexCollaborationMode {
            mode: CodexModeKind::Plan,
            settings: CodexCollaborationSettings {
                model: "mock-model".to_string(),
                reasoning_effort: None,
                developer_instructions: None,
            },
        };

        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.turn.started",
                    json!({
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "collaborationMode": collaboration_mode
                    }),
                ),
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent::from_codex_notification(
                    "item/plan/delta",
                    json!({
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "itemId": "turn-1-plan",
                        "delta": "# Final plan\n"
                    }),
                ),
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.item.completed",
                    json!({
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "item": {
                            "type": "plan",
                            "id": "turn-1-plan",
                            "text": "# Final plan\n- first\n- second\n"
                        }
                    }),
                ),
            )
            .await
            .unwrap();

        let recovered = CodexGatewayStore::new(root.clone())
            .recover_session("session-1")
            .await
            .unwrap();
        let plan_state = recovered
            .plan_states
            .get("turn-1-plan")
            .expect("plan item state should be persisted");

        assert!(recovered
            .collaboration_modes
            .get("turn-1")
            .expect("collaboration mode should be preserved")
            .is_plan_mode());
        assert_eq!(plan_state.thread_id.as_deref(), Some("thread-1"));
        assert_eq!(plan_state.turn_id.as_deref(), Some("turn-1"));
        assert_eq!(plan_state.item_id.as_deref(), Some("turn-1-plan"));
        assert_eq!(plan_state.deltas, vec!["# Final plan\n".to_string()]);
        assert_eq!(
            plan_state.items,
            vec![CodexPlanItem {
                text: "# Final plan\n- first\n- second\n".to_string(),
                status: CodexPlanItemStatus::Completed,
            }]
        );

        let replay = store.replay_events("session-1", None, 10).await.unwrap();
        assert_eq!(replay.events[1].event_type, "codex.plan.delta");
        assert_eq!(replay.events[2].event_type, "codex.item.completed");

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn non_plan_turn_and_assistant_delta_do_not_create_plan_items() {
        let root = unique_tmp_dir("todex-codex-no-plan-item");
        let store = CodexGatewayStore::new(root.clone());

        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.turn.started",
                    json!({
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "collaborationMode": {
                            "mode": "default",
                            "settings": { "model": "mock-model" }
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent::from_codex_notification(
                    "item/agentMessage/delta",
                    json!({
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "itemId": "agent-message-1",
                        "delta": "Done"
                    }),
                ),
            )
            .await
            .unwrap();

        let recovered = store.recover_session("session-1").await.unwrap();

        assert!(!recovered
            .collaboration_modes
            .get("turn-1")
            .expect("collaboration mode should be preserved")
            .is_plan_mode());
        assert!(recovered.plan_states.is_empty());
        assert!(recovered.plans.is_empty());

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn gateway_store_recovers_session_state_after_restart() {
        let root = unique_tmp_dir("todex-codex-recovery");
        let store = CodexGatewayStore::new(root.clone());

        store
            .append_event(
                "session-1",
                CodexGatewayEvent {
                    event_type: "codex.thread.started".to_string(),
                    payload: json!({ "threadId": "thread-1", "title": "Implement gateway" }),
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent {
                    event_type: "codex.turn.started".to_string(),
                    payload: json!({ "threadId": "thread-1", "turnId": "turn-1" }),
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent {
                    event_type: "codex.turn.planUpdated".to_string(),
                    payload: json!({
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "planId": "plan-1",
                        "items": [{ "text": "Persist state", "status": "in_progress" }]
                    }),
                },
            )
            .await
            .unwrap();

        let recovered = CodexGatewayStore::new(root.clone())
            .recover_session("session-1")
            .await
            .unwrap();

        assert_eq!(recovered.last_cursor, 3);
        assert!(recovered.threads.contains_key("thread-1"));
        assert!(recovered.turns.contains_key("turn-1"));
        assert!(recovered.plans.contains_key("plan-1"));
        assert_eq!(recovered.events.len(), 3);
        assert!(root
            .join("codex_gateway")
            .join("sessions")
            .join("session-1")
            .join("state.json")
            .exists());

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn gateway_store_persists_thread_turn_lifecycle_in_order() {
        let root = unique_tmp_dir("todex-codex-lifecycle");
        let store = CodexGatewayStore::new(root.clone());

        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.thread.started",
                    json!({ "threadId": "thread-1", "request_id": "thread-start-1" }),
                ),
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.turn.started",
                    json!({
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "request_id": "turn-start-1",
                    }),
                ),
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.turn.interrupted",
                    json!({
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "request_id": "turn-interrupt-1",
                        "status": "interrupted",
                    }),
                ),
            )
            .await
            .unwrap();

        let replay = CodexGatewayStore::new(root.clone())
            .replay_events("session-1", None, 10)
            .await
            .unwrap();

        assert_eq!(replay.next_cursor, Some(3));
        assert_eq!(
            replay
                .events
                .iter()
                .map(|event| (event.cursor, event.event_type.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (1, "codex.thread.started"),
                (2, "codex.turn.started"),
                (3, "codex.turn.interrupted"),
            ]
        );
        assert_eq!(
            replay.events[0].codex_thread_id.as_deref(),
            Some("thread-1")
        );
        assert_eq!(replay.events[1].codex_turn_id.as_deref(), Some("turn-1"));
        assert_eq!(replay.events[2].codex_turn_id.as_deref(), Some("turn-1"));

        let recovered = store.recover_session("session-1").await.unwrap();
        assert_eq!(recovered.last_cursor, 3);
        assert!(recovered.threads.contains_key("thread-1"));
        assert_eq!(
            recovered
                .turns
                .get("turn-1")
                .and_then(|turn| turn.get("status"))
                .and_then(Value::as_str),
            Some("interrupted")
        );

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn gateway_store_persists_turn_steer_update() {
        let root = unique_tmp_dir("todex-codex-steer");
        let store = CodexGatewayStore::new(root.clone());

        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.turn.started",
                    json!({ "threadId": "thread-1", "turnId": "turn-1" }),
                ),
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.turn.steerUpdated",
                    json!({
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "expectedTurnId": "turn-1",
                        "request_id": "turn-steer-1",
                        "input": [{ "type": "text", "text": "adjust course", "textElements": [] }],
                    }),
                ),
            )
            .await
            .unwrap();

        let replay = store.replay_events("session-1", Some(1), 10).await.unwrap();
        assert_eq!(replay.events.len(), 1);
        assert_eq!(replay.events[0].cursor, 2);
        assert_eq!(replay.events[0].event_type, "codex.turn.steerUpdated");
        assert_eq!(replay.events[0].codex_turn_id.as_deref(), Some("turn-1"));
        assert_eq!(
            replay.events[0]
                .payload
                .get("expectedTurnId")
                .and_then(Value::as_str),
            Some("turn-1")
        );

        let recovered = store.recover_session("session-1").await.unwrap();
        assert_eq!(recovered.last_cursor, 2);
        assert_eq!(
            recovered
                .turns
                .get("turn-1")
                .and_then(|turn| turn.get("request_id"))
                .and_then(Value::as_str),
            Some("turn-steer-1")
        );

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn gateway_store_persists_cloud_task_lifecycle_and_attempts() {
        let root = unique_tmp_dir("todex-codex-cloud-task-lifecycle");
        let store = CodexGatewayStore::new(root.clone());

        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.cloudTask.create.result",
                    json!({
                        "requestId": "cloud-create-1",
                        "taskId": "task-1",
                        "title": "Implement remote task lifecycle",
                        "status": "pending",
                        "attemptTotal": 2,
                        "summary": {
                            "filesChanged": 1,
                            "linesAdded": 4,
                            "linesRemoved": 1
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.cloudTask.getSummary.result",
                    json!({
                        "requestId": "cloud-summary-1",
                        "taskId": "task-1",
                        "title": "Implement remote task lifecycle",
                        "status": "ready",
                        "attemptTotal": 2,
                        "summary": {
                            "filesChanged": 2,
                            "linesAdded": 8,
                            "linesRemoved": 2
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.cloudTask.getDiff.result",
                    json!({
                        "requestId": "cloud-diff-1",
                        "taskId": "task-1",
                        "diff": "diff --git a/src/lib.rs b/src/lib.rs\n"
                    }),
                ),
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.cloudTask.listSiblingAttempts.result",
                    json!({
                        "requestId": "cloud-attempts-1",
                        "taskId": "task-1",
                        "turnId": "turn-base",
                        "attempts": [
                            {
                                "turnId": "turn-base",
                                "attemptPlacement": 0,
                                "createdAt": "2026-05-07T00:00:00Z",
                                "status": "completed",
                                "diff": "diff --git a/base b/base\n",
                                "messages": ["base attempt"]
                            },
                            {
                                "turnId": "turn-alt",
                                "attemptPlacement": 1,
                                "createdAt": "2026-05-07T00:01:00Z",
                                "status": "completed",
                                "diff": "diff --git a/alt b/alt\n",
                                "messages": ["alternate attempt"]
                            }
                        ]
                    }),
                ),
            )
            .await
            .unwrap();

        let recovered = store.recover_session("session-1").await.unwrap();
        assert_eq!(recovered.last_cursor, 4);
        assert_eq!(
            recovered
                .cloud_tasks
                .get("task-1")
                .and_then(|task| payload_str(task, "requestId")),
            Some("cloud-attempts-1")
        );
        let attempts = recovered
            .cloud_task_attempts
            .get("task-1")
            .expect("sibling attempts should be persisted");
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].turn_id, "turn-base");
        assert_eq!(attempts[0].attempt_placement, Some(0));
        assert_eq!(attempts[0].status, CodexCloudTaskAttemptStatus::Completed);
        assert_eq!(attempts[1].turn_id, "turn-alt");
        assert_eq!(attempts[1].messages, vec!["alternate attempt".to_string()]);

        let replay = store.replay_events("session-1", Some(1), 10).await.unwrap();
        assert_eq!(
            replay
                .events
                .iter()
                .map(|event| event.event_type.as_str())
                .collect::<Vec<_>>(),
            vec![
                "codex.cloudTask.getSummary.result",
                "codex.cloudTask.getDiff.result",
                "codex.cloudTask.listSiblingAttempts.result",
            ]
        );

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn gateway_store_persists_cloud_task_apply_outcomes() {
        let root = unique_tmp_dir("todex-codex-cloud-task-apply");
        let store = CodexGatewayStore::new(root.clone());

        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.cloudTask.applyPreflight.result",
                    json!({
                        "requestId": "preflight-1",
                        "taskId": "task-1",
                        "turnId": "turn-alt",
                        "attemptPlacement": 1,
                        "preflight": true,
                        "outcome": {
                            "applied": false,
                            "status": "success",
                            "message": "Preflight passed for task task-1",
                            "skippedPaths": [],
                            "conflictPaths": []
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        store
            .append_event(
                "session-1",
                CodexGatewayEvent::new(
                    "codex.cloudTask.apply.result",
                    json!({
                        "requestId": "apply-1",
                        "taskId": "task-1",
                        "turnId": "turn-alt",
                        "attemptPlacement": 1,
                        "preflight": false,
                        "outcome": {
                            "applied": false,
                            "status": "partial",
                            "message": "Apply partially succeeded for task task-1",
                            "skippedPaths": ["src/generated.rs"],
                            "conflictPaths": ["src/lib.rs"]
                        }
                    }),
                ),
            )
            .await
            .unwrap();

        let recovered = store.recover_session("session-1").await.unwrap();
        let preflight = recovered
            .cloud_task_apply_outcomes
            .get("preflight-1")
            .expect("preflight outcome should be persisted");
        assert_eq!(preflight.status, CodexCloudTaskApplyStatus::Success);
        assert!(!preflight.applied);
        assert!(preflight.preflight);
        assert_eq!(preflight.task_id.as_deref(), Some("task-1"));
        assert_eq!(preflight.turn_id.as_deref(), Some("turn-alt"));
        assert_eq!(preflight.attempt_placement, Some(1));

        let apply = recovered
            .cloud_task_apply_outcomes
            .get("apply-1")
            .expect("apply outcome should be persisted");
        assert_eq!(apply.status, CodexCloudTaskApplyStatus::Partial);
        assert!(!apply.applied);
        assert!(!apply.preflight);
        assert_eq!(apply.skipped_paths, vec!["src/generated.rs".to_string()]);
        assert_eq!(apply.conflict_paths, vec!["src/lib.rs".to_string()]);

        let replay = store.replay_events("session-1", None, 10).await.unwrap();
        assert_eq!(replay.events.len(), 2);
        assert_eq!(
            replay.events[0].event_type,
            "codex.cloudTask.applyPreflight.result"
        );
        assert_eq!(replay.events[1].event_type, "codex.cloudTask.apply.result");

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn gateway_store_replays_after_cursor_with_contiguous_cursors() {
        let root = unique_tmp_dir("todex-codex-cursor");
        let store = CodexGatewayStore::new(root.clone());

        let first = store
            .append_event(
                "session-1",
                CodexGatewayEvent {
                    event_type: "codex.thread.started".to_string(),
                    payload: json!({ "threadId": "thread-1" }),
                },
            )
            .await
            .unwrap();
        let second = store
            .append_event(
                "session-1",
                CodexGatewayEvent {
                    event_type: "codex.turn.started".to_string(),
                    payload: json!({ "threadId": "thread-1", "turnId": "turn-1" }),
                },
            )
            .await
            .unwrap();
        let third = store
            .append_event(
                "session-1",
                CodexGatewayEvent {
                    event_type: "codex.approval.commandExecution.request".to_string(),
                    payload: json!({ "threadId": "thread-1", "requestId": "approval-1" }),
                },
            )
            .await
            .unwrap();

        assert_eq!(first.cursor, 1);
        assert_eq!(second.cursor, 2);
        assert_eq!(third.cursor, 3);

        let replay = CodexGatewayStore::new(root.clone())
            .replay_events("session-1", Some(first.cursor), 10)
            .await
            .unwrap();

        assert_eq!(replay.from_cursor, Some(1));
        assert_eq!(replay.next_cursor, Some(3));
        assert_eq!(
            replay
                .events
                .iter()
                .map(|event| event.cursor)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(replay.events[0].event_type, "codex.turn.started");
        assert_eq!(
            replay.events[1].event_type,
            "codex.approval.commandExecution.request"
        );

        let limited = store.replay_events("session-1", None, 2).await.unwrap();
        assert_eq!(limited.next_cursor, Some(2));
        assert_eq!(limited.events.len(), 2);

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    fn payload_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
        payload.get(key).and_then(Value::as_str)
    }

    fn unique_tmp_dir(prefix: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("{}-{}", prefix, Uuid::new_v4().simple()))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_codex_adapter_skips_bad_lines_and_stops_its_whole_process_group() {
        let root = unique_tmp_dir("todex-codex-local-adapter-group");
        let cwd = root.join("project");
        tokio::fs::create_dir_all(&cwd).await.unwrap();
        let binary = write_fake_codex_binary(&root, "banner-child").await;
        let store = CodexGatewayStore::new(root.join("data"));
        let supervisor = CodexLocalAdapterSupervisor::new(store.clone(), EventBus::new(16));

        let adapter = supervisor
            .start(CodexLocalAdapterStartOptions::new(
                "cdxs_adapter_group",
                "local-start-1",
                cwd,
                binary.to_string_lossy(),
            ))
            .await
            .unwrap();
        assert_eq!(
            adapter.runtime().await.state,
            CodexLocalAdapterLifecycleState::Ready
        );
        let helper: i32 = tokio::fs::read_to_string(binary.with_extension("child"))
            .await
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: signal 0 only checks that the process exists.
        assert_eq!(unsafe { libc::kill(helper, 0) }, 0);

        supervisor
            .stop("cdxs_adapter_group", "local-stop-1", false)
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while unsafe { libc::kill(helper, 0) } == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "helper process survived the stop"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[cfg(unix)]
    async fn wait_until_gone(pid: i32, what: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        // SAFETY: signal 0 only checks that the process exists.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(tokio::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_codex_adapter_stop_kills_helpers_of_an_exited_app_server() {
        let root = unique_tmp_dir("todex-codex-local-adapter-exited");
        let cwd = root.join("project");
        tokio::fs::create_dir_all(&cwd).await.unwrap();
        let binary = write_fake_codex_binary(&root, "exit-child").await;
        let store = CodexGatewayStore::new(root.join("data"));
        let supervisor = CodexLocalAdapterSupervisor::new(store.clone(), EventBus::new(16));
        let adapter = supervisor
            .start(CodexLocalAdapterStartOptions::new(
                "cdxs_adapter_exited",
                "local-start-1",
                cwd,
                binary.to_string_lossy(),
            ))
            .await
            .unwrap();
        let helper: i32 = tokio::fs::read_to_string(binary.with_extension("child"))
            .await
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let leader = adapter.runtime().await.child_process.unwrap().pid as i32;
        // The `initialized` notification lets the app-server exit.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            // Unreaped until the stop, so it shows as a zombie.
            let zombie = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &leader.to_string()])
                .output()
                .map(|output| {
                    String::from_utf8_lossy(&output.stdout)
                        .trim()
                        .starts_with('Z')
                })
                .unwrap_or(false);
            if zombie {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "app-server never exited"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // SAFETY: signal 0 only checks that the process exists.
        assert_eq!(unsafe { libc::kill(helper, 0) }, 0);
        let _ = supervisor
            .stop("cdxs_adapter_exited", "local-stop-1", false)
            .await;
        wait_until_gone(helper, "helper of an exited app-server survived the stop").await;
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_codex_adapter_supervisor_start_ready_persists_recovered_state() {
        let root = unique_tmp_dir("todex-codex-local-adapter-ready");
        let cwd = root.join("project");
        tokio::fs::create_dir_all(&cwd).await.unwrap();
        let binary = write_fake_codex_binary(&root, "ready").await;
        let store = CodexGatewayStore::new(root.join("data"));
        let supervisor = CodexLocalAdapterSupervisor::new(store.clone(), EventBus::new(16));

        let adapter = supervisor
            .start(CodexLocalAdapterStartOptions::new(
                "cdxs_adapter_ready",
                "local-start-1",
                cwd,
                binary.to_string_lossy(),
            ))
            .await
            .unwrap();

        let runtime = adapter.runtime().await;
        assert_eq!(runtime.state, CodexLocalAdapterLifecycleState::Ready);
        assert!(runtime
            .child_process
            .as_ref()
            .is_some_and(|child| child.pid > 0));
        assert_eq!(supervisor.len(), 1);
        assert!(supervisor.get("cdxs_adapter_ready").is_some());

        let replay = store
            .replay_events("cdxs_adapter_ready", None, 10)
            .await
            .unwrap();
        assert_eq!(
            replay
                .events
                .iter()
                .map(|event| event.event_type.as_str())
                .collect::<Vec<_>>(),
            vec!["codex.control.starting", "codex.control.ready"]
        );
        assert_eq!(replay.events[1].payload["lifecycleState"], json!("ready"));

        let recovered = store.recover_session("cdxs_adapter_ready").await.unwrap();
        assert_eq!(recovered.last_cursor, 2);
        assert_eq!(
            recovered.local_adapters["cdxs_adapter_ready"]["lifecycleState"],
            json!("ready")
        );

        supervisor
            .stop("cdxs_adapter_ready", "local-stop-1", true)
            .await
            .unwrap();
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_codex_adapter_supervisor_stop_cleans_up_child_and_registry() {
        let root = unique_tmp_dir("todex-codex-local-adapter-stop");
        let cwd = root.join("project");
        tokio::fs::create_dir_all(&cwd).await.unwrap();
        let binary = write_fake_codex_binary(&root, "ready").await;
        let store = CodexGatewayStore::new(root.join("data"));
        let supervisor = CodexLocalAdapterSupervisor::new(store.clone(), EventBus::new(16));
        supervisor
            .start(CodexLocalAdapterStartOptions::new(
                "cdxs_adapter_stop",
                "local-start-1",
                cwd,
                binary.to_string_lossy(),
            ))
            .await
            .unwrap();

        let stopped = supervisor
            .stop("cdxs_adapter_stop", "local-stop-1", false)
            .await
            .unwrap();

        assert_eq!(stopped.state, CodexLocalAdapterLifecycleState::Stopped);
        assert!(stopped.child_process.is_none());
        assert_eq!(supervisor.len(), 0);
        assert!(supervisor.get("cdxs_adapter_stop").is_none());
        let replay = store
            .replay_events("cdxs_adapter_stop", None, 10)
            .await
            .unwrap();
        assert_eq!(
            replay
                .events
                .iter()
                .map(|event| event.event_type.as_str())
                .collect::<Vec<_>>(),
            vec![
                "codex.control.starting",
                "codex.control.ready",
                "codex.control.stopping",
                "codex.control.stopped",
            ]
        );
        assert_eq!(
            replay.events[3].payload["operation"],
            json!("codex.local.stop")
        );

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_codex_adapter_supervisor_reaps_completed_idle_sessions() {
        let root = unique_tmp_dir("todex-codex-local-adapter-idle");
        let cwd = root.join("project");
        tokio::fs::create_dir_all(&cwd).await.unwrap();
        let binary = write_fake_codex_binary(&root, "turn-once").await;
        let store = CodexGatewayStore::new(root.join("data"));
        let supervisor = CodexLocalAdapterSupervisor::new_with_idle_shutdown_after(
            store.clone(),
            EventBus::new(16),
            Duration::from_millis(50),
        );
        supervisor
            .start(CodexLocalAdapterStartOptions::new(
                "cdxs_adapter_idle",
                "local-start-1",
                &cwd,
                binary.to_string_lossy(),
            ))
            .await
            .unwrap();

        supervisor
            .run_turn(
                "cdxs_adapter_idle",
                "local-turn-1",
                "thread-idle-1",
                json!([{ "type": "text", "text": "complete and idle" }]),
                CodexLocalTurnOverrides::default(),
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if supervisor.len() == 0 {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("completed idle adapter should be reaped");

        let replay = store
            .replay_events("cdxs_adapter_idle", None, 20)
            .await
            .unwrap();
        assert!(replay
            .events
            .iter()
            .any(|event| event.event_type == "codex.turn.completed"));
        assert_eq!(
            replay
                .events
                .iter()
                .rev()
                .find(|event| event.event_type == "codex.control.stopped")
                .and_then(|event| event.payload.get("requestId"))
                .and_then(Value::as_str),
            Some("idle-shutdown")
        );

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_codex_adapter_supervisor_maps_start_failures_to_typed_errors() {
        let root = unique_tmp_dir("todex-codex-local-adapter-failures");
        let cwd = root.join("project");
        tokio::fs::create_dir_all(&cwd).await.unwrap();
        let store = CodexGatewayStore::new(root.join("data"));
        let supervisor = CodexLocalAdapterSupervisor::new(store.clone(), EventBus::new(16));

        let missing = supervisor
            .start(CodexLocalAdapterStartOptions::new(
                "cdxs_missing",
                "local-start-missing",
                &cwd,
                root.join("missing-codex").to_string_lossy(),
            ))
            .await
            .unwrap_err();
        assert_eq!(missing.payload.code, CodexLocalErrorCode::MissingBinary);

        let invalid_cwd = supervisor
            .start(CodexLocalAdapterStartOptions::new(
                "cdxs_invalid_cwd",
                "local-start-invalid-cwd",
                root.join("missing-project"),
                root.join("missing-codex").to_string_lossy(),
            ))
            .await
            .unwrap_err();
        assert_eq!(invalid_cwd.payload.code, CodexLocalErrorCode::InvalidCwd);

        let permission_binary = write_fake_codex_binary(&root, "ready").await;
        set_executable(&permission_binary, false).await;
        let permission = supervisor
            .start(CodexLocalAdapterStartOptions::new(
                "cdxs_permission",
                "local-start-permission",
                &cwd,
                permission_binary.to_string_lossy(),
            ))
            .await
            .unwrap_err();
        assert_eq!(
            permission.payload.code,
            CodexLocalErrorCode::PermissionDenied
        );

        let timeout_binary = write_fake_codex_binary(&root, "timeout").await;
        let startup_timeout = supervisor
            .start(CodexLocalAdapterStartOptions {
                startup_timeout_ms: 50,
                ..CodexLocalAdapterStartOptions::new(
                    "cdxs_timeout_process",
                    "local-start-timeout",
                    &cwd,
                    timeout_binary.to_string_lossy(),
                )
            })
            .await
            .unwrap_err();
        assert_eq!(
            startup_timeout.payload.code,
            CodexLocalErrorCode::StartupTimeout
        );

        let crash_binary = write_fake_codex_binary(&root, "crash").await;
        let crash = supervisor
            .start(CodexLocalAdapterStartOptions::new(
                "cdxs_crash_process",
                "local-start-crash",
                &cwd,
                crash_binary.to_string_lossy(),
            ))
            .await
            .unwrap_err();
        assert_eq!(crash.payload.code, CodexLocalErrorCode::AdapterCrash);

        assert_error_recovered(&store, "cdxs_missing", CodexLocalErrorCode::MissingBinary).await;
        assert_error_recovered(
            &store,
            "cdxs_permission",
            CodexLocalErrorCode::PermissionDenied,
        )
        .await;
        assert_error_recovered(
            &store,
            "cdxs_timeout_process",
            CodexLocalErrorCode::StartupTimeout,
        )
        .await;
        assert_error_recovered(
            &store,
            "cdxs_crash_process",
            CodexLocalErrorCode::AdapterCrash,
        )
        .await;

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[test]
    fn normalize_local_codex_cwd_corrects_unique_case_mismatch() {
        let root = unique_tmp_dir("todex-codex-cwd-case");
        let actual = root.join("TodeX");
        std::fs::create_dir_all(&actual).unwrap();

        let normalized = normalize_local_codex_cwd(root.join("Todex"));

        assert_eq!(normalized, actual);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_codex_adapter_supervisor_acknowledges_duplicate_start() {
        let root = unique_tmp_dir("todex-codex-local-adapter-duplicate");
        let cwd = root.join("project");
        tokio::fs::create_dir_all(&cwd).await.unwrap();
        let binary = write_fake_codex_binary(&root, "ready").await;
        let store = CodexGatewayStore::new(root.join("data"));
        let supervisor = CodexLocalAdapterSupervisor::new(store.clone(), EventBus::new(16));
        let options = CodexLocalAdapterStartOptions::new(
            "cdxs_duplicate",
            "local-start-1",
            &cwd,
            binary.to_string_lossy(),
        );

        let original = supervisor.start(options).await.unwrap();
        let duplicate = supervisor
            .start(CodexLocalAdapterStartOptions::new(
                "cdxs_duplicate",
                "local-start-2",
                &cwd,
                binary.to_string_lossy(),
            ))
            .await
            .unwrap();

        assert!(Arc::ptr_eq(&original, &duplicate));
        assert_eq!(supervisor.len(), 1);
        let replay = store
            .replay_events("cdxs_duplicate", None, 10)
            .await
            .unwrap();
        assert_eq!(
            replay.events.last().unwrap().event_type,
            "codex.control.ready"
        );
        assert_eq!(
            replay.events.last().unwrap().payload["requestId"],
            json!("local-start-2")
        );
        supervisor
            .stop("cdxs_duplicate", "local-stop-1", true)
            .await
            .unwrap();
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[cfg(unix)]
    async fn write_fake_codex_binary(root: &std::path::Path, mode: &str) -> std::path::PathBuf {
        let path = root.join(format!("fake-codex-{mode}"));
        let script = match mode {
            "ready" => {
                "#!/bin/sh\nprintf '{\"type\":\"codex.control.ready\"}\\n'\nwhile read line; do :; done\n"
            }
            "turn-once" => {
                "#!/bin/sh\nprintf '{\"type\":\"codex.control.ready\"}\\n'\nwhile read line; do\ncase \"$line\" in\n*'\"method\":\"turn/start\"'*)\nprintf '{\"type\":\"codex.turn.completed\",\"payload\":{\"requestId\":\"local-turn-1\",\"threadId\":\"thread-idle-1\",\"turnId\":\"turn-idle-1\",\"lifecycleState\":\"ready\"}}\\n'\n;;\nesac\ndone\n"
            }
            "timeout" => "#!/bin/sh\nsleep 2\n",
            "crash" => "#!/bin/sh\nexit 42\n",
            // A non-JSON banner before ready, and a helper process of its own.
            "banner-child" => {
                "#!/bin/sh\necho 'Codex app-server starting'\nsleep 30 &\necho $! > \"$0.child\"\nprintf '{\"type\":\"codex.control.ready\"}\\n'\nwhile read line; do :; done\n"
            }
            // Exits right after ready, leaving its helper running.
            "exit-child" => {
                "#!/bin/sh\nsleep 30 &\necho $! > \"$0.child\"\nprintf '{\"type\":\"codex.control.ready\"}\\n'\nwhile read line; do\ncase \"$line\" in\n*'\"method\":\"initialized\"'*) exit 0;;\nesac\ndone\n"
            }
            other => panic!("unknown fake codex mode: {other}"),
        };
        tokio::fs::write(&path, script).await.unwrap();
        set_executable(&path, true).await;
        path
    }

    #[cfg(unix)]
    async fn set_executable(path: &std::path::Path, executable: bool) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = if executable { 0o755 } else { 0o644 };
            tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .await
                .unwrap();
        }
        #[cfg(not(unix))]
        {
            let _ = (path, executable);
        }
    }

    async fn assert_error_recovered(
        store: &CodexGatewayStore,
        session_id: &str,
        code: CodexLocalErrorCode,
    ) {
        let replay = store.replay_events(session_id, None, 10).await.unwrap();
        assert_eq!(replay.events[0].event_type, "codex.control.starting");
        let error = replay
            .events
            .iter()
            .find(|event| event.event_type == "codex.control.error")
            .expect("error event should be persisted");
        assert_eq!(
            error.payload["error"]["code"],
            serde_json::to_value(code).unwrap()
        );
    }

    #[tokio::test]
    async fn review_start_flow_emits_and_persists_inline_review_events() {
        let root = unique_tmp_dir("todex-codex-review-flow");
        let store = CodexGatewayStore::new(root.clone());
        let transport = Arc::new(RecordingTransport::default());
        let (adapter, mut events, _server_requests) = CodexGatewayAdapter::new(transport.clone());
        let request = CodexGatewayRequest::review_start(
            "review-request-1",
            "thread-1",
            CodexReviewTarget::Commit {
                sha: "1234567deadbeef".to_string(),
                title: Some("Tidy UI colors".to_string()),
            },
            CodexReviewDelivery::Inline,
        );

        adapter.dispatch_request(request.clone()).await.unwrap();
        let started = events.recv().await.unwrap();
        assert_eq!(started.event_type, "codex.review.started");
        assert_eq!(
            payload_str(&started.payload, "requestId"),
            Some("review-request-1")
        );
        assert_eq!(payload_str(&started.payload, "threadId"), Some("thread-1"));
        assert_eq!(payload_str(&started.payload, "delivery"), Some("inline"));
        assert_eq!(
            started
                .payload
                .get("target")
                .and_then(|target| payload_str(target, "type")),
            Some("commit")
        );
        store.append_event("session-1", started).await.unwrap();
        assert_eq!(
            transport.sent().await,
            vec![CodexOutboundMessage::Request(request)]
        );

        let response = CodexGatewayResponse {
            id: "review-request-1".to_string(),
            response_type: "codex.review.start.result".to_string(),
            payload: json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-review-1", "status": "inProgress" },
                "reviewThreadId": "thread-1"
            }),
        };
        let routed = adapter
            .handle_inbound(CodexInboundMessage::Response(response.clone()))
            .unwrap();
        assert_eq!(routed, Some(response));
        let result = events.recv().await.unwrap();
        assert_eq!(result.event_type, "codex.review.start.result");
        assert_eq!(
            payload_str(&result.payload, "requestId"),
            Some("review-request-1")
        );
        assert_eq!(
            payload_str(&result.payload, "reviewThreadId"),
            Some("thread-1")
        );
        store.append_event("session-1", result).await.unwrap();

        let recovered = CodexGatewayStore::new(root.clone())
            .recover_session("session-1")
            .await
            .unwrap();
        assert_eq!(recovered.last_cursor, 2);
        assert!(recovered.reviews.contains_key("review-request-1"));
        assert_eq!(
            payload_str(&recovered.reviews["review-request-1"], "reviewThreadId"),
            Some("thread-1")
        );
        let replay = store.replay_events("session-1", None, 10).await.unwrap();
        assert_eq!(
            replay
                .events
                .iter()
                .map(|event| event.event_type.as_str())
                .collect::<Vec<_>>(),
            vec!["codex.review.started", "codex.review.start.result"]
        );

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn command_approval_pending_accept_and_deny_events_are_persisted() {
        let root = unique_tmp_dir("todex-codex-approval-flow");
        let store = CodexGatewayStore::new(root.clone());
        let transport = Arc::new(RecordingTransport::default());
        let (adapter, mut events, mut server_requests) =
            CodexGatewayAdapter::new(transport.clone());

        let approve_request = CodexServerRequest {
            id: "approval-accept-1".to_string(),
            wire_id: None,
            request_type: "codex.approval.commandExecution.request".to_string(),
            payload: json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "call-1",
                "command": "cargo test"
            }),
        };
        adapter
            .handle_inbound(CodexInboundMessage::ServerRequest(approve_request.clone()))
            .unwrap();
        assert_eq!(server_requests.recv().await.unwrap(), approve_request);
        let pending_accept = events.recv().await.unwrap();
        assert_eq!(
            pending_accept.event_type,
            "codex.approval.commandExecution.request"
        );
        assert_eq!(
            payload_str(&pending_accept.payload, "requestId"),
            Some("approval-accept-1")
        );
        assert_eq!(
            payload_str(&pending_accept.payload, "outcome"),
            Some("pending")
        );
        store
            .append_event("session-1", pending_accept)
            .await
            .unwrap();

        let accept_response = CodexServerResponse {
            id: "approval-accept-1".to_string(),
            wire_id: None,
            response_type: "codex.approval.commandExecution.respond".to_string(),
            payload: json!({ "decision": "accept" }),
        };
        adapter
            .respond_to_server_request(accept_response.clone())
            .await
            .unwrap();
        let accepted = events.recv().await.unwrap();
        assert_eq!(accepted.event_type, "codex.serverRequest.resolved");
        assert_eq!(
            payload_str(&accepted.payload, "requestId"),
            Some("approval-accept-1")
        );
        assert_eq!(payload_str(&accepted.payload, "outcome"), Some("accepted"));
        store.append_event("session-1", accepted).await.unwrap();

        let deny_request = CodexServerRequest {
            id: "approval-deny-1".to_string(),
            wire_id: None,
            request_type: "codex.approval.commandExecution.request".to_string(),
            payload: json!({
                "threadId": "thread-1",
                "turnId": "turn-2",
                "itemId": "call-2",
                "command": "rm -rf target"
            }),
        };
        adapter
            .handle_inbound(CodexInboundMessage::ServerRequest(deny_request.clone()))
            .unwrap();
        assert_eq!(server_requests.recv().await.unwrap(), deny_request);
        let pending_deny = events.recv().await.unwrap();
        assert_eq!(
            payload_str(&pending_deny.payload, "outcome"),
            Some("pending")
        );
        store.append_event("session-1", pending_deny).await.unwrap();

        let deny_response = CodexServerResponse {
            id: "approval-deny-1".to_string(),
            wire_id: None,
            response_type: "codex.approval.commandExecution.respond".to_string(),
            payload: json!({ "decision": "decline" }),
        };
        adapter
            .respond_to_server_request(deny_response.clone())
            .await
            .unwrap();
        let denied = events.recv().await.unwrap();
        assert_eq!(
            payload_str(&denied.payload, "requestId"),
            Some("approval-deny-1")
        );
        assert_eq!(payload_str(&denied.payload, "outcome"), Some("denied"));
        store.append_event("session-1", denied).await.unwrap();

        let recovered = CodexGatewayStore::new(root.clone())
            .recover_session("session-1")
            .await
            .unwrap();
        assert_eq!(recovered.last_cursor, 4);
        assert_eq!(
            payload_str(&recovered.approvals["approval-accept-1"], "outcome"),
            Some("accepted")
        );
        assert_eq!(
            payload_str(&recovered.approvals["approval-deny-1"], "outcome"),
            Some("denied")
        );
        let replay = store.replay_events("session-1", None, 10).await.unwrap();
        assert_eq!(replay.events.len(), 4);
        assert_eq!(
            replay.events[0].event_type,
            "codex.approval.commandExecution.request"
        );
        assert_eq!(replay.events[1].event_type, "codex.serverRequest.resolved");
        assert_eq!(
            transport.sent().await,
            vec![
                CodexOutboundMessage::ServerResponse(accept_response),
                CodexOutboundMessage::ServerResponse(deny_response),
            ]
        );

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn mcp_tool_call_routing_emits_policy_checked_start_and_result() {
        let root = unique_tmp_dir("todex-codex-mcp-tool-call");
        let store = CodexGatewayStore::new(root.clone());
        let transport = Arc::new(RecordingTransport::default());
        let (adapter, mut events, _server_requests) = CodexGatewayAdapter::new(transport.clone());
        let request = CodexGatewayRequest::mcp_tool_call(
            "mcp-tool-1",
            "thread-1",
            "filesystem",
            "read_file",
            Some(json!({ "path": "README.md" })),
        );

        adapter.dispatch_request(request.clone()).await.unwrap();
        let started = events.recv().await.unwrap();
        assert_eq!(started.event_type, "codex.mcp.tool.call.started");
        assert_eq!(
            payload_str(&started.payload, "requestId"),
            Some("mcp-tool-1")
        );
        assert_eq!(payload_str(&started.payload, "threadId"), Some("thread-1"));
        assert_eq!(payload_str(&started.payload, "server"), Some("filesystem"));
        assert_eq!(payload_str(&started.payload, "tool"), Some("read_file"));
        assert_eq!(payload_str(&started.payload, "outcome"), Some("pending"));
        store.append_event("session-1", started).await.unwrap();
        assert_eq!(
            transport.sent().await,
            vec![CodexOutboundMessage::Request(request)]
        );

        let response = CodexGatewayResponse {
            id: "mcp-tool-1".to_string(),
            response_type: "codex.mcp.tool.call.result".to_string(),
            payload: json!({
                "content": [{ "type": "text", "text": "contents" }],
                "structuredContent": { "ok": true },
                "isError": false
            }),
        };
        let routed = adapter
            .handle_inbound(CodexInboundMessage::Response(response.clone()))
            .unwrap();
        assert_eq!(routed, Some(response));
        let result = events.recv().await.unwrap();
        assert_eq!(result.event_type, "codex.mcp.tool.call.result");
        assert_eq!(
            payload_str(&result.payload, "requestId"),
            Some("mcp-tool-1")
        );
        assert_eq!(payload_str(&result.payload, "outcome"), Some("succeeded"));
        store.append_event("session-1", result).await.unwrap();

        let recovered = store.recover_session("session-1").await.unwrap();
        assert_eq!(recovered.last_cursor, 2);
        assert_eq!(
            payload_str(&recovered.mcp_tool_calls["mcp-tool-1"], "outcome"),
            Some("succeeded")
        );

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn mcp_elicitation_pending_and_response_outcomes_are_persisted() {
        let root = unique_tmp_dir("todex-codex-mcp-elicitation");
        let store = CodexGatewayStore::new(root.clone());
        let transport = Arc::new(RecordingTransport::default());
        let (adapter, mut events, mut server_requests) =
            CodexGatewayAdapter::new(transport.clone());
        let request = CodexServerRequest {
            id: "elicitation-1".to_string(),
            wire_id: None,
            request_type: "codex.mcp.elicitation.request".to_string(),
            payload: json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "serverName": "filesystem",
                "mode": "form",
                "message": "Allow filesystem access?",
                "requestedSchema": { "type": "object", "properties": {} }
            }),
        };

        adapter
            .handle_inbound(CodexInboundMessage::ServerRequest(request.clone()))
            .unwrap();
        assert_eq!(server_requests.recv().await.unwrap(), request);
        let pending = events.recv().await.unwrap();
        assert_eq!(pending.event_type, "codex.mcp.elicitation.request");
        assert_eq!(
            payload_str(&pending.payload, "requestId"),
            Some("elicitation-1")
        );
        assert_eq!(payload_str(&pending.payload, "outcome"), Some("pending"));
        store.append_event("session-1", pending).await.unwrap();

        let response = CodexServerResponse {
            id: "elicitation-1".to_string(),
            wire_id: None,
            response_type: "codex.mcp.elicitation.respond".to_string(),
            payload: json!({ "action": "accept", "content": { "allow": true }, "_meta": null }),
        };
        adapter
            .respond_to_server_request(response.clone())
            .await
            .unwrap();
        let resolved = events.recv().await.unwrap();
        assert_eq!(resolved.event_type, "codex.mcp.elicitation.resolved");
        assert_eq!(
            payload_str(&resolved.payload, "requestId"),
            Some("elicitation-1")
        );
        assert_eq!(payload_str(&resolved.payload, "outcome"), Some("accepted"));
        store.append_event("session-1", resolved).await.unwrap();

        let recovered = store.recover_session("session-1").await.unwrap();
        assert_eq!(recovered.last_cursor, 2);
        assert_eq!(
            payload_str(&recovered.mcp_elicitations["elicitation-1"], "outcome"),
            Some("accepted")
        );
        assert_eq!(
            transport.sent().await,
            vec![CodexOutboundMessage::ServerResponse(response)]
        );

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn routes_request_response_callbacks_without_terminal_bridge() {
        let transport = Arc::new(RecordingTransport::default());
        let (adapter, _events, _server_requests) = CodexGatewayAdapter::new(transport.clone());
        let request = CodexGatewayRequest::new(
            "client-1",
            CodexBackendKind::AppServer,
            "codex.thread.start",
            json!({ "prompt": "hello" }),
        );

        adapter.dispatch_request(request.clone()).await.unwrap();
        assert!(adapter.has_pending_request("client-1"));
        assert_eq!(
            transport.sent().await,
            vec![CodexOutboundMessage::Request(request)]
        );

        let response = CodexGatewayResponse {
            id: "client-1".to_string(),
            response_type: "codex.thread.start.result".to_string(),
            payload: json!({ "threadId": "thread-1" }),
        };
        let routed = adapter
            .handle_inbound(CodexInboundMessage::Response(response.clone()))
            .unwrap();

        assert_eq!(routed, Some(response));
        assert!(!adapter.has_pending_request("client-1"));
    }

    #[tokio::test]
    async fn routes_server_request_and_preserves_response_correlation() {
        let transport = Arc::new(RecordingTransport::default());
        let (adapter, _events, mut server_requests) = CodexGatewayAdapter::new(transport.clone());
        let server_request = CodexServerRequest {
            id: "server-request-1".to_string(),
            wire_id: None,
            request_type: "codex.approval.commandExecution.request".to_string(),
            payload: json!({ "command": "cargo test" }),
        };

        let routed = adapter
            .handle_inbound(CodexInboundMessage::ServerRequest(server_request.clone()))
            .unwrap();

        assert_eq!(routed, None);
        assert!(adapter.has_pending_server_request("server-request-1"));
        assert_eq!(server_requests.recv().await.unwrap(), server_request);

        let response = CodexServerResponse {
            id: "server-request-1".to_string(),
            wire_id: None,
            response_type: "codex.approval.commandExecution.respond".to_string(),
            payload: json!({ "decision": "approved" }),
        };
        adapter
            .respond_to_server_request(response.clone())
            .await
            .unwrap();

        assert!(!adapter.has_pending_server_request("server-request-1"));
        assert_eq!(
            transport.sent().await,
            vec![CodexOutboundMessage::ServerResponse(response)]
        );
    }

    #[tokio::test]
    async fn app_server_numeric_server_request_id_is_preserved_on_response_wire() {
        let transport = Arc::new(RecordingTransport::default());
        let (adapter, _events, mut server_requests) = CodexGatewayAdapter::new(transport.clone());
        let inbound = json!({
            "id": 0,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "call-1",
                "command": "git push"
            }
        });
        let parsed = parse_local_reader_message(inbound)
            .expect("numeric server request should parse")
            .expect("numeric server request should route");
        let CodexLocalAdapterReaderMessage::ServerRequest(server_request) = parsed else {
            panic!("expected server request");
        };

        assert_eq!(server_request.id, "0");
        assert_eq!(server_request.wire_id, Some(json!(0)));

        adapter
            .handle_inbound(CodexInboundMessage::ServerRequest(server_request.clone()))
            .unwrap();
        assert_eq!(server_requests.recv().await.unwrap(), server_request);

        adapter
            .respond_to_server_request(CodexServerResponse {
                id: "0".to_string(),
                wire_id: None,
                response_type: "codex.approval.commandExecution.respond".to_string(),
                payload: json!({ "decision": "accept" }),
            })
            .await
            .unwrap();

        let sent = transport.sent().await;
        assert_eq!(sent.len(), 1);
        assert_eq!(
            outbound_message_to_jsonrpc(sent.into_iter().next().unwrap()),
            json!({ "id": 0, "result": { "decision": "accept" } })
        );
    }

    #[tokio::test]
    async fn permission_response_payload_resolves_without_legacy_decision_field() {
        let transport = Arc::new(RecordingTransport::default());
        let (adapter, mut events, mut server_requests) =
            CodexGatewayAdapter::new(transport.clone());
        let server_request = CodexServerRequest {
            id: "permission-request-1".to_string(),
            wire_id: None,
            request_type: "codex.approval.permissions.request".to_string(),
            payload: json!({
                "permissions": {
                    "network": { "enabled": true },
                },
            }),
        };

        adapter
            .handle_inbound(CodexInboundMessage::ServerRequest(server_request.clone()))
            .unwrap();
        assert_eq!(server_requests.recv().await.unwrap(), server_request);
        let pending = events.recv().await.unwrap();
        assert_eq!(pending.event_type, "codex.approval.permissions.request");

        let response = CodexServerResponse {
            id: "permission-request-1".to_string(),
            wire_id: None,
            response_type: "codex.approval.permissions.respond".to_string(),
            payload: json!({
                "permissions": {
                    "network": { "enabled": true },
                },
                "scope": "turn",
                "strictAutoReview": false,
            }),
        };
        adapter
            .respond_to_server_request(response.clone())
            .await
            .unwrap();

        let resolved = events.recv().await.unwrap();
        assert_eq!(resolved.event_type, "codex.serverRequest.resolved");
        assert_eq!(
            payload_str(&resolved.payload, "requestId"),
            Some("permission-request-1")
        );
        assert_eq!(payload_str(&resolved.payload, "outcome"), Some("accepted"));
        assert_eq!(
            transport.sent().await,
            vec![CodexOutboundMessage::ServerResponse(response)]
        );
    }

    #[tokio::test]
    async fn failed_server_request_response_keeps_request_pending() {
        let transport = Arc::new(FailingTransport);
        let (adapter, _events, mut server_requests) = CodexGatewayAdapter::new(transport);
        let server_request = CodexServerRequest {
            id: "server-request-1".to_string(),
            wire_id: None,
            request_type: "codex.approval.commandExecution.request".to_string(),
            payload: json!({ "command": "cargo test" }),
        };

        adapter
            .handle_inbound(CodexInboundMessage::ServerRequest(server_request))
            .unwrap();
        let _ = server_requests.recv().await.unwrap();

        let response = CodexServerResponse {
            id: "server-request-1".to_string(),
            wire_id: None,
            response_type: "codex.approval.commandExecution.respond".to_string(),
            payload: json!({ "decision": "approved" }),
        };
        let error = adapter
            .respond_to_server_request(response)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("transport write failed"));
        assert!(adapter.has_pending_server_request("server-request-1"));
    }

    #[tokio::test]
    async fn emits_transport_events_separately_from_callbacks() {
        let transport = Arc::new(RecordingTransport::default());
        let (adapter, mut events, _server_requests) = CodexGatewayAdapter::new(transport);
        let event = CodexGatewayEvent {
            event_type: "codex.turn.started".to_string(),
            payload: json!({ "turnId": "turn-1" }),
        };

        let routed = adapter
            .handle_inbound(CodexInboundMessage::Event(event.clone()))
            .unwrap();

        assert_eq!(routed, None);
        assert_eq!(events.recv().await.unwrap(), event);
    }

    #[tokio::test]
    async fn rejects_response_to_unknown_server_request() {
        let transport = Arc::new(RecordingTransport::default());
        let (adapter, _events, _server_requests) = CodexGatewayAdapter::new(transport.clone());
        let response = CodexServerResponse {
            id: "missing".to_string(),
            wire_id: None,
            response_type: "codex.approval.commandExecution.respond".to_string(),
            payload: json!({ "decision": "approved" }),
        };

        let error = adapter
            .respond_to_server_request(response)
            .await
            .unwrap_err();

        assert!(matches!(error, AppError::InvalidRequest(_)));
        assert!(transport.sent().await.is_empty());
    }

    #[tokio::test]
    async fn local_codex_fixture_happy_path_is_typed_and_deterministic() {
        let root = unique_tmp_dir("todex-codex-local-fixture-happy");
        let store = CodexGatewayStore::new(root.clone());
        let mut fixture =
            CodexLocalFixture::new(CodexLocalFixtureScenario::HappyPath, "cdxs_fixture_happy");

        fixture.start("local-start-1").unwrap();
        fixture.run_turn("local-turn-1").unwrap();
        assert_eq!(
            fixture.state(),
            CodexLocalAdapterLifecycleState::WaitingForApproval
        );
        fixture.steer("local-steer-1").unwrap();
        fixture.respond_to_approval("local-approval-1").unwrap();
        fixture.start_review("local-review-1").unwrap();
        fixture.interrupt("local-interrupt-1").unwrap();
        fixture.stop("local-stop-1").unwrap();
        assert_eq!(fixture.state(), CodexLocalAdapterLifecycleState::Stopped);

        let transcript = fixture.into_transcript();
        let second = {
            let mut fixture =
                CodexLocalFixture::new(CodexLocalFixtureScenario::HappyPath, "cdxs_fixture_happy");
            fixture.start("local-start-1").unwrap();
            fixture.run_turn("local-turn-1").unwrap();
            fixture.steer("local-steer-1").unwrap();
            fixture.respond_to_approval("local-approval-1").unwrap();
            fixture.start_review("local-review-1").unwrap();
            fixture.interrupt("local-interrupt-1").unwrap();
            fixture.stop("local-stop-1").unwrap();
            fixture.into_transcript()
        };
        assert_eq!(transcript, second);

        let event_types = transcript
            .frames
            .iter()
            .filter_map(CodexLocalFixtureFrame::event_type)
            .collect::<Vec<_>>();
        assert_eq!(
            event_types,
            vec![
                "codex.local.lifecycle",
                "codex.local.lifecycle",
                "codex.turn.started",
                "codex.item.agentMessage.delta",
                "codex.item.agentMessage.delta",
                "codex.turn.planUpdated",
                "codex.turn.steerUpdated",
                "codex.serverRequest.resolved",
                "codex.turn.completed",
                "codex.review.started",
                "codex.review.start.result",
                "codex.turn.interrupted",
                "codex.local.lifecycle",
                "codex.local.lifecycle",
            ]
        );
        assert!(transcript.frames.iter().any(|frame| matches!(
            frame,
            CodexLocalFixtureFrame::ServerRequest(request)
                if request.request_type == "codex.approval.commandExecution.request"
        )));
        assert!(transcript.frames.iter().any(|frame| matches!(
            frame,
            CodexLocalFixtureFrame::Outbound(CodexOutboundMessage::Request(request))
                if request.request_type == "codex.turn.steer"
        )));
        assert!(transcript.frames.iter().any(|frame| matches!(
            frame,
            CodexLocalFixtureFrame::Outbound(CodexOutboundMessage::Request(request))
                if request.request_type == "codex.review.start"
        )));

        for frame in transcript.frames {
            if let CodexLocalFixtureFrame::Event(event) = frame {
                store
                    .append_event("cdxs_fixture_happy", event)
                    .await
                    .unwrap();
            }
        }

        let replay = store
            .replay_events("cdxs_fixture_happy", None, 20)
            .await
            .unwrap();
        assert_eq!(replay.events.len(), 14);
        assert_eq!(replay.events[2].event_type, "codex.turn.started");
        assert_eq!(
            replay.events[3].codex_turn_id.as_deref(),
            Some("turn-fixture-1")
        );
        assert_eq!(replay.events[5].event_type, "codex.turn.planUpdated");
        assert_eq!(replay.events[10].event_type, "codex.review.start.result");

        let recovered = store.recover_session("cdxs_fixture_happy").await.unwrap();
        assert!(recovered.turns.contains_key("turn-fixture-1"));
        assert!(recovered.reviews.contains_key("local-review-1"));
        assert!(recovered.approvals.contains_key("approval-fixture-1"));
        assert!(recovered.plan_states.contains_key("plan-fixture-1"));

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[test]
    fn local_codex_fixture_failure_modes_emit_stable_typed_errors() {
        let mut malformed =
            CodexLocalFixture::new(CodexLocalFixtureScenario::MalformedEvent, "cdxs_malformed");
        malformed.start("local-start-1").unwrap();
        let malformed_error = malformed.run_turn("local-turn-1").unwrap_err();
        assert_eq!(
            malformed_error.code,
            crate::server::protocol::CodexLocalErrorCode::MalformedEvent
        );
        assert_eq!(
            malformed_error.upstream_request_id.as_deref(),
            Some("fixture-upstream-1")
        );
        assert_eq!(malformed.state(), CodexLocalAdapterLifecycleState::Failed);
        assert_error_frame(
            malformed.frames(),
            crate::server::protocol::CodexLocalErrorCode::MalformedEvent,
            "codex.local.turn",
        );

        let mut timeout = CodexLocalFixture::new(
            CodexLocalFixtureScenario::DelayedReadyTimeout,
            "cdxs_timeout",
        );
        let timeout_error = timeout.start("local-start-1").unwrap_err();
        assert_eq!(
            timeout_error.code,
            crate::server::protocol::CodexLocalErrorCode::StartupTimeout
        );
        assert_eq!(timeout.state(), CodexLocalAdapterLifecycleState::Failed);
        assert_error_frame(
            timeout.frames(),
            crate::server::protocol::CodexLocalErrorCode::StartupTimeout,
            "codex.local.start",
        );

        let mut crash = CodexLocalFixture::new(CodexLocalFixtureScenario::Crash, "cdxs_crash");
        let crash_error = crash.start("local-start-1").unwrap_err();
        assert_eq!(
            crash_error.code,
            crate::server::protocol::CodexLocalErrorCode::AdapterCrash
        );
        assert_eq!(crash.state(), CodexLocalAdapterLifecycleState::Failed);
        assert_error_frame(
            crash.frames(),
            crate::server::protocol::CodexLocalErrorCode::AdapterCrash,
            "codex.local.start",
        );
    }

    fn assert_error_frame(
        frames: &[CodexLocalFixtureFrame],
        code: crate::server::protocol::CodexLocalErrorCode,
        operation: &str,
    ) {
        let error = frames
            .iter()
            .find_map(|frame| match frame {
                CodexLocalFixtureFrame::Error(error) if error.code == code => Some(error),
                _ => None,
            })
            .expect("typed fixture error frame should be present");
        assert_eq!(error.operation.as_deref(), Some(operation));
        assert!(error.message.contains("fixture"));
    }
}
