use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dashmap::DashMap;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{oneshot, watch};
use tokio::time::{Duration, Instant};
use uuid::Uuid;

use crate::conversation::{
    ConversationEvent, ConversationEventHub, ConversationManifest, ConversationStore,
    DeltaFragment, ProviderKind, ProviderState,
};
use crate::error::AppError;

use super::process::ProviderRead;

/// Unparseable provider lines journalled per turn; later ones are only logged.
const MAX_REPORTED_UNPARSED_LINES: usize = 20;
/// Snapshot events a provider may repeat verbatim (rate-limit and token
/// counters resent on every poll). An identical repeat carries no news for
/// clients, which upsert both by identity, so it is not journalled again.
const REPEATABLE_SNAPSHOT_EVENTS: &[&str] = &["quota.updated", "usage.updated"];

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCapabilities {
    pub permission_config: PermissionConfigCapabilities,
    pub native_fork: bool,
    pub native_compact: bool,
    pub native_resume: bool,
    pub cancel: bool,
    pub permissions: bool,
    pub tool_events: bool,
    pub native_skills: bool,
    pub native_mcp: bool,
    pub managed_mcp: bool,
    pub model_selection: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub claude_region_preflight: bool,
    pub image_input: bool,
    pub image_input_mode: ImageInputMode,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionConfigCapabilities {
    pub modes: &'static [&'static str],
    pub default_mode: &'static str,
    pub supports_plan: bool,
    /// Implement prompts accept `replan`: Claude entering Plan mode on its
    /// own switches to the plan model (smart work mode). Omitted when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub supports_replan: bool,
    pub sandbox_modes: &'static [&'static str],
    pub approval_policies: &'static [&'static str],
    pub permission_profiles: &'static [&'static str],
    pub enforcement: &'static str,
    pub description: &'static str,
}

impl PermissionConfigCapabilities {
    /// A provider whose active protocol exposes no sandbox or approval
    /// overrides; `mode` is the only (and default) permission mode.
    pub const fn unsupported(mode: &'static [&'static str]) -> Self {
        Self {
            modes: mode,
            default_mode: mode[0],
            supports_plan: false,
            supports_replan: false,
            sandbox_modes: &[],
            approval_policies: &[],
            permission_profiles: &[],
            enforcement: "unsupported",
            description: "This provider does not expose sandbox or approval overrides through its active protocol.",
        }
    }
}

/// How a provider keeps a private (RAM-only) conversation off the disk
/// (`capabilities.privateConversations`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PrivateConversations {
    /// The CLI is started so it writes no session, history or state of its
    /// own; what it cannot avoid goes to the conversation's private folder.
    Native,
    /// The CLI writes into the conversation's private folder, which the
    /// daemon deletes.
    Scrubbed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ImageInputMode {
    Always,
    Model,
    Profile,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModelDescriptor {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub is_default: bool,
    pub supported_reasoning_efforts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_input: Option<bool>,
    /// Model family (e.g. "opus", "sonnet") used by clients to group versions
    /// under one menu entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    /// True when the user explicitly configured this model (clients keep
    /// pinned entries at the top and collapse the rest behind "Show more").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
}

/// Live model catalog returned by [`ProviderDriver::discover_model_catalog`].
#[derive(Clone, Debug)]
pub struct ProviderModelCatalog {
    pub models: Vec<ProviderModelDescriptor>,
    /// True when extra models (e.g. a third-party gateway's `/v1/models`) were
    /// deferred and can be fetched on demand with `include_more = true`.
    pub has_more_models: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderImageInputCapability {
    pub provider: ProviderKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub image_input: bool,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCommandDescriptor {
    pub name: String,
    pub description: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_info: Option<Value>,
    pub invocation: String,
    pub argument_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_version: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProviderSessionCommands {
    pub commands: Vec<ProviderCommandDescriptor>,
    pub runtime_id: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDescriptor {
    pub id: ProviderKind,
    pub display_name: &'static str,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    pub profiles: Vec<String>,
    pub capabilities: ProviderCapabilities,
    pub models: Vec<ProviderModelDescriptor>,
}

/// One `/v2/providers` entry: a descriptor plus the live control
/// capabilities clients gate their actions on.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSnapshot {
    pub id: ProviderKind,
    pub display_name: &'static str,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    pub profiles: Vec<String>,
    pub capabilities: ProviderCapabilitySnapshot,
    pub models: Vec<ProviderModelDescriptor>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCapabilitySnapshot {
    #[serde(flatten)]
    pub declared: ProviderCapabilities,
    pub control_actions: Vec<&'static str>,
    /// `conversation.compact` accepts `instructions` for the summary.
    pub compact_instructions: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_probe: Option<Value>,
    pub steering: bool,
    pub live_configuration: bool,
    pub follow_up_queue: bool,
    /// Every provider can hold follow-ups in the daemon's queue.
    pub backend_queue: bool,
    /// The queue also takes `conversation.queue.pause` and `.take`, and
    /// `add` accepts `paused`.
    pub backend_queue_control: bool,
    /// The queue can be held until a set time (`conversation.schedule`).
    pub scheduled_conversations: bool,
    /// Background tasks a session runs between turns can be stopped
    /// (`conversation.backgroundTasks.stop`).
    pub background_task_stop: bool,
    /// Private (RAM-only) conversations (`ephemeral: true` on create);
    /// omitted when unsupported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_conversations: Option<PrivateConversations>,
    #[serde(flatten)]
    pub resident_runtime: Option<ResidentRuntimeCapabilities>,
}

/// Published by providers whose resident runtime clients can close, list
/// commands of and exchange extension messages with.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidentRuntimeCapabilities {
    pub runtime_stop: bool,
    pub session_commands: bool,
    pub extension_messages: bool,
    pub extension_ui: &'static [&'static str],
}

const EXTENSION_UI: &[&str] = &[
    "select",
    "confirm",
    "input",
    "editor",
    "notify",
    "setStatus",
    "setWidget",
    "setTitle",
    "set_editor_text",
];

impl ProviderSnapshot {
    /// Reads the driver's current control capabilities; refresh probes first.
    pub fn of(driver: &dyn ProviderDriver) -> Self {
        let descriptor = driver.descriptor();
        let live_controls = driver.supports_live_controls();
        let native_queue = driver.supports_native_queue();
        let mut actions = Vec::new();
        if live_controls {
            actions.push("steer");
        }
        if native_queue {
            actions.push("queue");
        }
        if descriptor.capabilities.cancel {
            actions.extend(["cancel", "interrupt", "followUp", "retry"]);
            // Resume requires native continuation semantics, not prompt replay.
            if driver.supports_native_fork() {
                actions.push("fork");
                if driver.supports_fork_at() {
                    actions.push("forkAt");
                }
            }
            if driver.supports_native_compact() {
                actions.push("compact");
            }
            if driver.supports_goal() {
                actions.push("goal");
            }
        }
        let compact_instructions =
            actions.contains(&"compact") && driver.supports_compact_instructions();
        Self {
            id: descriptor.id,
            display_name: descriptor.display_name,
            available: descriptor.available,
            unavailable_reason: descriptor.unavailable_reason,
            profiles: descriptor.profiles,
            capabilities: ProviderCapabilitySnapshot {
                declared: descriptor.capabilities,
                compact_instructions,
                control_actions: actions,
                control_probe: driver.control_probe(),
                steering: live_controls,
                live_configuration: live_controls,
                follow_up_queue: native_queue,
                backend_queue: true,
                backend_queue_control: true,
                scheduled_conversations: true,
                background_task_stop: driver.supports_background_task_stop(),
                private_conversations: driver.private_conversations(),
                resident_runtime: driver.supports_runtime_stop().then_some(
                    ResidentRuntimeCapabilities {
                        runtime_stop: true,
                        session_commands: true,
                        extension_messages: driver.supports_extension_ui(),
                        extension_ui: if driver.supports_extension_ui() {
                            EXTENSION_UI
                        } else {
                            &[]
                        },
                    },
                ),
            },
            models: descriptor.models,
        }
    }
}

/// Idle keepalive of a private conversation's resident process: in effect
/// forever. The process holds the only copy of the agent's context, so it
/// lives until the conversation is deleted, its process ends on its own or
/// the daemon stops.
pub(crate) const PINNED_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 365 * 24 * 3600);

/// `providerMethod` of the notice journalled when a private conversation's
/// agent process had to be started again: its earlier context is gone.
pub(crate) const CONTEXT_LOST_NOTICE: &str = "context_lost";

/// Whether a process started now for `context` replaces one that held a
/// private conversation's context: the conversation is private and an
/// earlier turn already ran in a native session.
pub(crate) fn private_context_lost(context: &DriverContext) -> bool {
    context.manifest.ephemeral && context.provider_state.native_session_id.is_some()
}

/// The `provider.event` notice for [`private_context_lost`].
pub(crate) fn context_lost_event(provider: ProviderKind) -> Value {
    json!({
        "provider": provider,
        "providerMethod": CONTEXT_LOST_NOTICE,
        "metadata": {
            "cause": "process_restarted",
            "reason": "The agent process restarted; earlier context of this private conversation could not be restored.",
        },
    })
}

/// Journals [`context_lost_event`] into the turn `sink` belongs to.
pub(crate) async fn journal_context_lost(sink: &DriverEventSink, provider: ProviderKind) {
    if let Err(error) = sink
        .emit("provider.event", context_lost_event(provider))
        .await
    {
        tracing::warn!(%error, "could not journal the lost context of a private conversation");
    }
}

#[derive(Clone, Debug)]
pub struct DriverContext {
    pub manifest: ConversationManifest,
    pub provider_state: ProviderState,
    /// TodeX's own MCP server to load into the session, when enabled.
    pub agent_mcp: Option<crate::agent_mcp::AgentMcpLaunch>,
    /// The agent preset's system prompt of an agent-call child started from
    /// a preset; `None` otherwise.
    pub instructions: Option<crate::agent_presets::SessionInstructions>,
    /// Ways a driver acts on the running turn's daemon-side state.
    pub handles: TurnHandles,
}

/// What a driver may change about its running turn outside the provider
/// process. Empty for prewarms, forks and tests that do not need them.
#[derive(Clone, Default)]
pub struct TurnHandles {
    /// The turn mode TodeX's own MCP tools follow; `None` without agent MCP.
    pub mode: Option<TurnModeHandle>,
    /// Opens a provider-initiated turn when the provider starts work of its
    /// own after this turn ended (a background task finished, a scheduled
    /// wakeup fired). `None` where no such turn can be opened.
    pub provider_work: Option<ProviderWorkHandle>,
    /// Set on a provider-initiated turn: the token of the work it takes
    /// over. The driver sends no prompt and reads what the provider is
    /// already doing.
    pub adopt: Option<String>,
}

impl std::fmt::Debug for TurnHandles {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TurnHandles")
            .field(
                "mode",
                &self.mode.as_ref().map(|mode| &mode.conversation_id),
            )
            .field("provider_work", &self.provider_work.is_some())
            .field("adopt", &self.adopt)
            .finish()
    }
}

/// Where `conversation.fork` with `throughTurnId` cuts the native session:
/// the native id of that turn and of the next turn that has one (`None`
/// when it is the latest). Codex forks through the first, Pi just before the
/// second (its fork restarts from a user message).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkPoint {
    pub through: String,
    pub next: Option<String>,
}

/// `conversation.goal`: the long-running objective a provider pursues
/// across turns on its own (Codex `thread/goal/*`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum GoalRequest {
    Get,
    Set { objective: String },
    Pause,
    Resume,
    Clear,
}

/// Work a provider started on its own between turns, to be journalled as a
/// provider-initiated turn.
#[derive(Debug)]
pub struct ProviderWork {
    /// Token the driver matches against [`TurnHandles::adopt`].
    pub adoption: String,
    /// The launch settings of the turn before, which the provider process
    /// still runs with; only the control fields are used.
    pub settings: DriverPrompt,
    /// `triggerDetail` of the turn's `turn.started`.
    pub trigger: Value,
}

/// Background work a provider process took with it when it stopped before
/// the work was done or handed back, to be journalled so clients stop
/// waiting for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LostWork {
    pub task_ids: Vec<String>,
    /// `settings_changed`, `evicted`, `stopped`, `expired`, `not_adopted`,
    /// `process_ended` or `turn_ended`.
    pub reason: &'static str,
}

type StartProviderWork =
    dyn Fn(ProviderWork) -> BoxFuture<'static, Result<(), AppError>> + Send + Sync;
type ReportLostWork = dyn Fn(LostWork) -> BoxFuture<'static, ()> + Send + Sync;

/// Asks the supervisor to open a turn for [`ProviderWork`], and tells it
/// about [`LostWork`].
#[derive(Clone)]
pub struct ProviderWorkHandle {
    start: Arc<StartProviderWork>,
    lost: Option<Arc<ReportLostWork>>,
}

impl ProviderWorkHandle {
    pub(crate) fn new(
        start: impl Fn(ProviderWork) -> BoxFuture<'static, Result<(), AppError>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            start: Arc::new(start),
            lost: None,
        }
    }

    pub(crate) fn with_lost(
        mut self,
        lost: impl Fn(LostWork) -> BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        self.lost = Some(Arc::new(lost));
        self
    }

    /// Resolves once the turn was opened or refused; the turn itself runs
    /// on its own.
    pub(crate) fn start(&self, work: ProviderWork) -> BoxFuture<'static, Result<(), AppError>> {
        (self.start)(work)
    }

    /// Resolves once the loss was journalled (or could not be).
    pub(crate) fn lost(&self, work: LostWork) -> BoxFuture<'static, ()> {
        match &self.lost {
            Some(lost) => lost(work),
            None => Box::pin(async {}),
        }
    }
}

/// The recorded mode of one conversation's running turn.
#[derive(Clone)]
pub struct TurnModeHandle {
    pub(crate) agent_mcp: crate::agent_mcp::AgentMcp,
    pub(crate) conversation_id: String,
}

impl TurnModeHandle {
    /// The provider cannot honour the requested `auto` (e.g. agy without its
    /// Auto preview): TodeX's own tools ask for approval for the rest of the
    /// turn, as in `ask`.
    pub fn downgrade_to_ask(&self, work_mode: &str) {
        self.agent_mcp
            .record_turn_mode(&self.conversation_id, "ask", work_mode);
    }

    /// The turn switched modes mid-way (an approved plan handed off to
    /// execution): TodeX's own tools follow the new mode from now on.
    pub fn switch_to(&self, permission_mode: &str, work_mode: &str) {
        self.agent_mcp
            .record_turn_mode(&self.conversation_id, permission_mode, work_mode);
    }
}

/// The options of a plan review (`permission.requested`, `kind: "plan"`).
pub fn plan_review_options() -> Value {
    json!([
        { "id": "approve", "kind": "allow_once", "name": "Approve" },
        { "id": "request_changes", "kind": "reject_once", "name": "Request changes" }
    ])
}

/// What an agent is told when its plan was not approved, with the person's
/// requested changes (`data.feedback`).
pub fn plan_rejection_message(decision: &PermissionDecision) -> String {
    let feedback = decision
        .data
        .as_ref()
        .and_then(|data| data.get("feedback"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|feedback| !feedback.is_empty());
    match feedback {
        Some(feedback) => format!(
            "The user did not approve the plan and asked for these changes. Stay in plan mode and revise the plan:\n\n{feedback}"
        ),
        None => "The user did not approve the plan. Stay in plan mode and ask what they want changed.".to_owned(),
    }
}

/// What a Plan-mode prompt switches to once the user approves the plan
/// (`ExitPlanMode`): the execute model, effort and TodeX permission
/// mode, applied to the running process within the same turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AfterPlan {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub permission_mode: String,
}

/// Checks a prompt's `afterPlan` against its provider and effective work
/// mode: only a Claude Code or Pi prompt in Plan mode hands off.
pub fn validate_after_plan(
    provider: ProviderKind,
    after_plan: &AfterPlan,
    effective: &EffectivePermissionConfig,
) -> Result<(), AppError> {
    if !matches!(provider, ProviderKind::ClaudeCode | ProviderKind::Pi) {
        return Err(AppError::InvalidRequest(format!(
            "afterPlan is only supported for claude-code and pi, not {}",
            provider.as_str()
        )));
    }
    if effective.work_mode != "plan" {
        return Err(AppError::InvalidRequest(
            "afterPlan requires workMode plan".to_owned(),
        ));
    }
    if after_plan.model.trim().is_empty() {
        return Err(AppError::InvalidRequest(
            "afterPlan.model must not be empty".to_owned(),
        ));
    }
    if after_plan
        .reasoning_effort
        .as_deref()
        .is_some_and(|effort| effort.trim().is_empty())
    {
        return Err(AppError::InvalidRequest(
            "afterPlan.reasoningEffort must not be empty".to_owned(),
        ));
    }
    let modes = super::profile::profile(provider).permission_config.modes;
    if !modes.contains(&after_plan.permission_mode.as_str()) {
        return Err(AppError::InvalidRequest(format!(
            "afterPlan.permissionMode must be one of {}",
            modes.join(", ")
        )));
    }
    Ok(())
}

/// What an implement prompt switches to when Claude enters Plan mode on its
/// own (`EnterPlanMode`) during the turn: the plan model and effort. The
/// turn's own model, effort and permission mode become the handoff once that
/// plan is approved (see [`AfterPlan`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Replan {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

/// Checks a prompt's `replan` against its provider and effective work mode:
/// only a Claude Code prompt in implement mode can re-enter planning.
pub fn validate_replan(
    provider: ProviderKind,
    replan: &Replan,
    effective: &EffectivePermissionConfig,
) -> Result<(), AppError> {
    if provider != ProviderKind::ClaudeCode {
        return Err(AppError::InvalidRequest(format!(
            "replan is only supported for claude-code, not {}",
            provider.as_str()
        )));
    }
    if effective.work_mode != "implement" {
        return Err(AppError::InvalidRequest(
            "replan requires workMode implement".to_owned(),
        ));
    }
    if replan.model.trim().is_empty() {
        return Err(AppError::InvalidRequest(
            "replan.model must not be empty".to_owned(),
        ));
    }
    if replan
        .reasoning_effort
        .as_deref()
        .is_some_and(|effort| effort.trim().is_empty())
    {
        return Err(AppError::InvalidRequest(
            "replan.reasoningEffort must not be empty".to_owned(),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct DriverPrompt {
    pub permission_mode: Option<String>,
    pub work_mode: Option<String>,
    pub turn_id: String,
    pub text: String,
    pub content: Vec<DriverPromptContent>,
    pub skills: Vec<DriverSkill>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub permission_profile: Option<String>,
    pub sandbox_mode: Option<String>,
    pub approval_policy: Option<String>,
    /// Plan-mode prompts only: the settings to switch to once the plan is
    /// approved (see [`AfterPlan`]).
    pub after_plan: Option<AfterPlan>,
    /// Implement-mode Claude prompts only: the plan settings to switch to if
    /// Claude enters Plan mode on its own (see [`Replan`]).
    pub replan: Option<Replan>,
}

/// Validated controls actually supported by the selected provider.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectivePermissionConfig {
    pub permission_mode: String,
    pub work_mode: String,
    pub approvals_reviewer: Option<String>,
    pub sandbox_mode: Option<String>,
    pub approval_policy: Option<String>,
    pub provider_mode: Option<String>,
    pub source: String,
}

pub fn resolve_permission_config(
    provider: ProviderKind,
    profile: Option<&str>,
    sandbox: Option<&str>,
    approval: Option<&str>,
) -> Result<EffectivePermissionConfig, AppError> {
    let profile_sandbox = match profile {
        None => None,
        Some("read-only" | ":read-only") => Some("read-only"),
        Some("workspace-write" | ":workspace-write" | ":workspace" | "default") => {
            Some("workspace-write")
        }
        Some("full-access" | ":danger-full-access" | "danger-full-access") => {
            Some("danger-full-access")
        }
        Some(value) => {
            return Err(AppError::Unsupported(format!(
                "unsupported permission profile {value}"
            )))
        }
    };
    if sandbox.is_some_and(|value| {
        !matches!(
            value,
            "read-only" | "workspace-write" | "danger-full-access"
        )
    }) {
        return Err(AppError::InvalidRequest(
            "unsupported sandbox mode".to_owned(),
        ));
    }
    if approval.is_some_and(|value| !matches!(value, "untrusted" | "on-request" | "never")) {
        return Err(AppError::InvalidRequest(
            "unsupported approval policy".to_owned(),
        ));
    }
    if profile_sandbox.zip(sandbox).is_some_and(|(a, b)| a != b) {
        return Err(AppError::InvalidRequest(
            "permission profile conflicts with sandbox mode".to_owned(),
        ));
    }
    if !matches!(provider, ProviderKind::Codex | ProviderKind::ClaudeCode) {
        if profile.is_some() || sandbox.is_some() || approval.is_some() {
            return Err(AppError::Unsupported(format!(
                "{} does not expose sandbox or approval overrides",
                provider.as_str()
            )));
        }
        return Ok(EffectivePermissionConfig {
            permission_mode: super::profile::profile(provider)
                .permission_config
                .default_mode
                .to_owned(),
            work_mode: "implement".to_owned(),
            approvals_reviewer: None,
            sandbox_mode: None,
            approval_policy: None,
            provider_mode: None,
            source: "provider-default".to_owned(),
        });
    }
    let sandbox = profile_sandbox.or(sandbox).unwrap_or("workspace-write");
    let approval = approval.unwrap_or(if profile_sandbox == Some("danger-full-access") {
        "never"
    } else {
        "on-request"
    });
    let provider_mode = if provider == ProviderKind::ClaudeCode {
        Some(
            match (sandbox, approval) {
                ("read-only", "on-request" | "never") => "plan",
                ("workspace-write", "on-request") => "default",
                ("danger-full-access", "never") => "bypassPermissions",
                _ => {
                    return Err(AppError::Unsupported(
                        "Claude stream-json does not support this permission combination"
                            .to_owned(),
                    ))
                }
            }
            .to_owned(),
        )
    } else {
        None
    };
    Ok(EffectivePermissionConfig {
        permission_mode: if sandbox == "danger-full-access" && approval == "never" {
            "full-access"
        } else {
            "ask"
        }
        .to_owned(),
        work_mode: if provider_mode.as_deref() == Some("plan") {
            "plan"
        } else {
            "implement"
        }
        .to_owned(),
        approvals_reviewer: None,
        sandbox_mode: Some(sandbox.to_owned()),
        approval_policy: Some(approval.to_owned()),
        provider_mode,
        source: "validated-provider-controls".to_owned(),
    })
}

/// Product-level modes are independent of the provider's native permission policy.
/// Legacy controls retain their original restrictions; mixed requests must agree.
pub fn resolve_execution_config(
    provider: ProviderKind,
    permission_mode: Option<&str>,
    work_mode: Option<&str>,
    profile: Option<&str>,
    sandbox: Option<&str>,
    approval: Option<&str>,
) -> Result<EffectivePermissionConfig, AppError> {
    let capabilities = super::profile::profile(provider).permission_config;
    let work = work_mode.unwrap_or("implement");
    if !matches!(work, "plan" | "implement") {
        return Err(AppError::InvalidRequest("unsupported work mode".to_owned()));
    }
    if work == "plan" && !capabilities.supports_plan {
        return Err(AppError::Unsupported(format!(
            "{} does not support Plan mode",
            provider.as_str()
        )));
    }
    let has_legacy = profile.is_some() || sandbox.is_some() || approval.is_some();
    if permission_mode.is_none() && has_legacy {
        let mut legacy = resolve_permission_config(provider, profile, sandbox, approval)?;
        if work_mode == Some("implement") && legacy.work_mode == "plan" {
            return Err(AppError::InvalidRequest(
                "legacy read-only permissions conflict with implement mode".to_owned(),
            ));
        }
        if work == "plan" {
            legacy.work_mode = "plan".to_owned();
            if provider == ProviderKind::ClaudeCode {
                legacy.provider_mode = Some("plan".to_owned());
            }
        }
        return Ok(legacy);
    }
    let mode = permission_mode.unwrap_or(capabilities.default_mode);
    // Devin exposes no auto-approval tier; a stale `auto` selection degrades
    // to manual approval rather than failing the prompt.
    let mode = if provider == ProviderKind::Devin && mode == "auto" {
        "ask"
    } else {
        mode
    };
    if !capabilities.modes.contains(&mode) {
        return Err(AppError::Unsupported(format!(
            "{} does not support permission mode {mode}",
            provider.as_str()
        )));
    }
    let mut config = match provider {
        ProviderKind::Codex => EffectivePermissionConfig {
            permission_mode: mode.to_owned(),
            work_mode: work.to_owned(),
            sandbox_mode: Some(
                if mode == "full-access" {
                    "danger-full-access"
                } else {
                    "workspace-write"
                }
                .to_owned(),
            ),
            approval_policy: Some(
                if mode == "full-access" {
                    "never"
                } else {
                    "on-request"
                }
                .to_owned(),
            ),
            approvals_reviewer: Some(
                if mode == "auto" {
                    "auto_review"
                } else {
                    "user"
                }
                .to_owned(),
            ),
            provider_mode: None,
            source: "validated-provider-controls".to_owned(),
        },
        ProviderKind::ClaudeCode => EffectivePermissionConfig {
            permission_mode: mode.to_owned(),
            work_mode: work.to_owned(),
            sandbox_mode: None,
            approval_policy: None,
            approvals_reviewer: None,
            provider_mode: Some(
                if work == "plan" {
                    "plan"
                } else {
                    match mode {
                        "accept-edits" => "acceptEdits",
                        "auto" => "auto",
                        "full-access" => "bypassPermissions",
                        _ => "default",
                    }
                }
                .to_owned(),
            ),
            source: "validated-provider-controls".to_owned(),
        },
        _ => EffectivePermissionConfig {
            permission_mode: mode.to_owned(),
            work_mode: work.to_owned(),
            sandbox_mode: None,
            approval_policy: None,
            approvals_reviewer: None,
            provider_mode: None,
            source: "provider-default".to_owned(),
        },
    };
    if has_legacy {
        let legacy = resolve_permission_config(provider, profile, sandbox, approval)?;
        // Never silently turn a saved read-only or no-approval policy into a broader preset.
        if legacy.sandbox_mode != config.sandbox_mode
            || legacy.approval_policy != config.approval_policy
        {
            return Err(AppError::InvalidRequest("permissionMode conflicts with legacy permission controls; send one configuration format".to_owned()));
        }
        config.source = "validated-provider-controls".to_owned();
    }
    Ok(config)
}

#[derive(Clone, Debug)]
pub struct DriverSkill {
    pub name: String,
    pub path: PathBuf,
    pub content: String,
}

#[derive(Clone, Debug)]
pub enum DriverPromptContent {
    /// An image sent inline by the client, as base64; it has no file.
    Image { data: String, mime_type: String },
    /// An image file. The prompt text names it and the agent opens it itself,
    /// so its size never counts towards the protocol frame.
    LocalImage { path: PathBuf },
    /// Any other file, named in the prompt text.
    File { path: PathBuf },
}

#[derive(Clone, Debug)]
pub struct DriverTurnResult {
    pub native_session_id: Option<String>,
    pub stop_reason: String,
    pub cancelled: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionDecision {
    pub outcome: PermissionOutcome,
    #[serde(default, alias = "id")]
    pub option_id: Option<String>,
    #[serde(default)]
    pub data: Option<Value>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOutcome {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    AbortTurn,
    Answer,
}

impl PermissionOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AllowOnce => "allow_once",
            Self::AllowAlways => "allow_always",
            Self::RejectOnce => "reject_once",
            Self::RejectAlways => "reject_always",
            Self::AbortTurn => "abort_turn",
            Self::Answer => "answer",
        }
    }
}

/// When a turn's provider last showed signs of life (an emitted event or a
/// stdout frame), shared by every clone of the turn's sink.
#[derive(Clone, Debug)]
pub struct ProviderActivity {
    origin: Instant,
    last_millis: Arc<AtomicU64>,
}

impl ProviderActivity {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            last_millis: Arc::default(),
        }
    }

    pub fn touch(&self) {
        let millis = u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_millis.fetch_max(millis, Ordering::Relaxed);
    }

    pub fn idle_for(&self) -> Duration {
        self.origin.elapsed().saturating_sub(Duration::from_millis(
            self.last_millis.load(Ordering::Relaxed),
        ))
    }
}

impl Default for ProviderActivity {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
pub struct DriverEventSink {
    store: ConversationStore,
    hub: ConversationEventHub,
    permissions: PermissionBroker,
    conversation_id: String,
    current_turn_id: Option<String>,
    runtime_id: Option<String>,
    scope: Option<&'static str>,
    /// Shared by the clones of one turn (or one runtime scope).
    unparsed_lines: Arc<AtomicUsize>,
    /// The share of `unparsed_lines` dropped for exceeding
    /// MAX_PROTOCOL_LINE_BYTES, shared the same way.
    oversized_lines: Arc<AtomicUsize>,
    activity: Option<ProviderActivity>,
    /// Account-level quota snapshots (`quota.updated`) mirrored for
    /// `/v2/providers/quota`.
    quota: crate::quota_store::QuotaStore,
    /// Last journalled payload (after attribution) and event per
    /// [`REPEATABLE_SNAPSHOT_EVENTS`] type, shared like `unparsed_lines`.
    snapshots: Arc<Mutex<HashMap<String, (Value, ConversationEvent)>>>,
    /// Keys of the events [`Self::emit_once`] journalled, shared like
    /// `unparsed_lines`.
    emitted_once: Arc<Mutex<HashSet<String>>>,
    /// Set for a provider prewarm (see [`Self::muted`]); shared by clones.
    muted: Option<Arc<tokio::sync::Mutex<MutedState>>>,
    /// Set by [`Self::for_agent_call`]: permission prompts live as long as
    /// the agent tool call that asks them, not the turn.
    agent_call: bool,
}

/// What a prewarm's muted sink holds, shared by all of its clones.
#[derive(Default)]
struct MutedState {
    /// Events held back until a turn takes the sink over, oldest first.
    deferred: Vec<(String, Value)>,
    /// The sink of the turn that took it over; everything goes there since.
    redirect: Option<DriverEventSink>,
}

/// Where a call through a muted sink goes.
enum MutedRoute {
    /// Not a prewarm sink: handle it here.
    Unmuted,
    /// No turn took the prewarm over yet.
    Held,
    /// A turn took the prewarm over: delegate to its sink.
    To(Box<DriverEventSink>),
}

impl DriverEventSink {
    pub fn new(
        store: ConversationStore,
        hub: ConversationEventHub,
        permissions: PermissionBroker,
        conversation_id: impl Into<String>,
    ) -> Self {
        Self {
            store,
            hub,
            permissions,
            conversation_id: conversation_id.into(),
            current_turn_id: None,
            runtime_id: None,
            scope: None,
            unparsed_lines: Arc::default(),
            oversized_lines: Arc::default(),
            activity: None,
            quota: crate::quota_store::QuotaStore::default(),
            snapshots: Arc::default(),
            emitted_once: Arc::default(),
            muted: None,
            agent_call: false,
        }
    }

    /// For prompts asked from inside an agent tool call (outside the
    /// provider stream): such a call can outlast the turn (a background
    /// subagent), so `permission.requested` says `lifetime: "call"` and
    /// clients keep the prompt past the turn's end until it is resolved.
    pub fn for_agent_call(mut self) -> Self {
        self.agent_call = true;
        self
    }

    /// A sink for [`ProviderDriver::prewarm`]. Until a turn takes it over
    /// ([`Self::hand_over`]) events are held back, the provider state is not
    /// saved, streamed deltas are dropped and permission requests fail.
    pub fn muted(mut self) -> Self {
        self.muted = Some(Arc::default());
        self
    }

    /// Whether this sink was created by [`Self::muted`] for a prewarm.
    pub fn is_muted(&self) -> bool {
        self.muted.is_some()
    }

    /// Hands a prewarm's muted sink over to the sink of the turn that
    /// follows it: the events it held back are journalled there (a provider
    /// announces some state only once per session, such as its command
    /// catalog or a recreated native session), and from then on every clone
    /// of this sink delegates to `turn`, as a resident process's sink of its
    /// last turn does between turns. Both happen under the buffer lock, so a
    /// concurrent emit lands after the held-back events, never in between or
    /// in a later buffer. A muted `turn` (a newer prewarm) holds them in turn.
    pub async fn hand_over(&self, turn: &DriverEventSink) {
        let Some(muted) = &self.muted else {
            return;
        };
        let mut state = muted.lock().await;
        for (event_type, payload) in std::mem::take(&mut state.deferred) {
            if let Err(error) = Box::pin(turn.emit(event_type, payload)).await {
                tracing::warn!(
                    conversation_id = %self.conversation_id,
                    error = %error,
                    "could not journal an event from the prewarm"
                );
            }
        }
        state.redirect = Some(turn.clone());
    }

    /// Where a call through this sink goes; see [`MutedRoute`].
    async fn muted_route(&self) -> MutedRoute {
        let Some(muted) = &self.muted else {
            return MutedRoute::Unmuted;
        };
        match &muted.lock().await.redirect {
            Some(target) => MutedRoute::To(Box::new(self.redirected(target))),
            None => MutedRoute::Held,
        }
    }

    /// Applies a session title reported natively by the provider when the
    /// conversation still holds an automatic placeholder title (`title_auto`).
    /// Ignored while muted during a prewarm.
    pub async fn apply_provider_title(&self, title: &str) {
        let (store, conversation_id) = match self.muted_route().await {
            MutedRoute::Held => return,
            MutedRoute::To(target) => (target.store.clone(), target.conversation_id.clone()),
            MutedRoute::Unmuted => (self.store.clone(), self.conversation_id.clone()),
        };
        if let Err(error) = store.update_auto_title(&conversation_id, title).await {
            tracing::debug!(
                conversation_id = %conversation_id,
                error = %error,
                "skipping provider title update"
            );
        }
    }

    /// `target` with this clone's runtime attribution, if it has one.
    fn redirected(&self, target: &DriverEventSink) -> DriverEventSink {
        match &self.runtime_id {
            Some(runtime_id) => target.clone().for_runtime(runtime_id.clone()),
            None => target.clone(),
        }
    }

    fn muted_permission_refused() -> AppError {
        AppError::Conflict("a provider prewarm cannot ask for permission".to_owned())
    }

    /// Every event and stdout frame routed through this sink (and its clones,
    /// including runtime-scoped ones) counts as provider activity.
    pub fn with_activity(mut self, activity: ProviderActivity) -> Self {
        self.activity = Some(activity);
        self
    }

    fn touch(&self) {
        if let Some(activity) = &self.activity {
            activity.touch();
        }
    }

    /// Shares the daemon-wide quota store so `quota.updated` events also
    /// refresh the latest account-level snapshot per provider.
    pub fn with_quota(mut self, quota: crate::quota_store::QuotaStore) -> Self {
        self.quota = quota;
        self
    }

    pub fn with_turn_id(mut self, turn_id: impl Into<String>) -> Self {
        self.current_turn_id = Some(turn_id.into());
        self.unparsed_lines = Arc::default();
        self.oversized_lines = Arc::default();
        self.snapshots = Arc::default();
        self.emitted_once = Arc::default();
        if self.runtime_id.is_some() {
            self.scope = Some("turn");
        }
        self
    }

    /// Journals the event unless one with the same `key` already was through
    /// this sink (or a clone of it): a provider that reports one problem on
    /// several channels shows it once.
    pub async fn emit_once(
        &self,
        key: String,
        event_type: impl Into<String>,
        payload: Value,
    ) -> Result<Option<ConversationEvent>, AppError> {
        if !self
            .emitted_once
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key)
        {
            return Ok(None);
        }
        self.emit(event_type, payload).await.map(Some)
    }

    /// A resident provider can emit between turns without attributing those
    /// messages or dialogs to the most recently completed turn.
    pub fn for_runtime(mut self, runtime_id: impl Into<String>) -> Self {
        self.current_turn_id = None;
        self.runtime_id = Some(runtime_id.into());
        self.scope = Some("session");
        self.unparsed_lines = Arc::default();
        self.oversized_lines = Arc::default();
        self.snapshots = Arc::default();
        self
    }

    pub fn runtime_id(&self) -> Option<&str> {
        self.runtime_id.as_deref()
    }

    pub fn scope(&self) -> Option<&'static str> {
        self.scope
    }

    pub async fn emit(
        &self,
        event_type: impl Into<String>,
        mut payload: Value,
    ) -> Result<ConversationEvent, AppError> {
        let event_type = event_type.into();
        if let Some(muted) = &self.muted {
            let mut state = muted.lock().await;
            if let Some(target) = &state.redirect {
                let target = self.redirected(target);
                drop(state);
                return Box::pin(target.emit(event_type, payload)).await;
            }
            state.deferred.push((event_type.clone(), payload.clone()));
            return Ok(ConversationEvent::new(
                &self.conversation_id,
                0,
                event_type,
                payload,
            ));
        }
        self.touch();
        self.decorate(&event_type, &mut payload);
        if event_type == "quota.updated" {
            self.quota.record(&payload);
        }
        let snapshot = REPEATABLE_SNAPSHOT_EVENTS.contains(&event_type.as_str());
        if snapshot {
            if let Some(event) = self.repeated_snapshot(&event_type, &payload) {
                return Ok(event);
            }
        }
        let recorded = snapshot.then(|| (event_type.clone(), payload.clone()));
        let result = self
            .store
            .append_and_publish(&self.conversation_id, event_type, payload, &self.hub)
            .await;
        if let (Some((event_type, payload)), Ok(event)) = (recorded, &result) {
            self.snapshots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(event_type, (payload, event.clone()));
        }
        // Time spent journalling is the daemon's, not provider silence.
        self.touch();
        result
    }

    /// The journalled event when `payload` (already attributed, so turn,
    /// runtime and scope are part of the comparison) repeats the last
    /// journalled event of this type verbatim.
    fn repeated_snapshot(&self, event_type: &str, payload: &Value) -> Option<ConversationEvent> {
        let snapshots = self
            .snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        snapshots
            .get(event_type)
            .filter(|(last, _)| last == payload)
            .map(|(_, event)| event.clone())
    }

    /// Streaming text fragment (`message.delta` / `thought.delta`). Adjacent
    /// fragments with the same `key` are journalled as one event carrying the
    /// concatenated text at `text_pointers`; see
    /// [`ConversationStore::append_delta_and_publish`]. `key` must
    /// cover every field of `payload` outside `text_pointers` that can
    /// differ between fragments (a merged event keeps the newest
    /// fragment's other fields); the sink adds the fields it decorates
    /// payloads with (runtime, scope, turn).
    pub async fn emit_delta_keyed(
        &self,
        event_type: &str,
        mut payload: Value,
        key: String,
        text_pointers: &'static [&'static str],
    ) -> Result<(), AppError> {
        match self.muted_route().await {
            MutedRoute::Unmuted => {}
            MutedRoute::Held => return Ok(()),
            MutedRoute::To(target) => {
                return Box::pin(target.emit_delta_keyed(event_type, payload, key, text_pointers))
                    .await
            }
        }
        self.touch();
        self.decorate(event_type, &mut payload);
        let mergeable = text_pointers
            .iter()
            .all(|pointer| payload.pointer(pointer).is_some_and(Value::is_string));
        let result = if mergeable {
            let mut key = key;
            for field in ["runtimeId", "scope", "turnId", "nativeTurnId"] {
                key.push('\0');
                if let Some(value) = payload.get(field) {
                    key.push_str(&value.to_string());
                }
            }
            self.store
                .append_delta_and_publish(
                    &self.conversation_id,
                    event_type,
                    payload,
                    DeltaFragment::keyed(key, text_pointers),
                    &self.hub,
                )
                .await
        } else {
            self.store
                .append_and_publish(&self.conversation_id, event_type, payload, &self.hub)
                .await
                .map(|_| ())
        };
        self.touch();
        result
    }

    /// The frame of a provider read. An unparseable line becomes
    /// `Value::Null`, which readers skip like a blank line, after the first
    /// MAX_REPORTED_UNPARSED_LINES per turn are journalled as `provider.event`.
    pub async fn provider_frame(
        &self,
        read: Option<ProviderRead>,
    ) -> Result<Option<Value>, AppError> {
        self.touch();
        let payload = match read {
            None => return Ok(None),
            Some(ProviderRead::Frame(value)) => return Ok(Some(value)),
            Some(ProviderRead::Invalid { preview }) => {
                json!({ "kind": "invalid_line", "preview": preview })
            }
            Some(ProviderRead::Oversized { bytes }) => {
                self.oversized_lines.fetch_add(1, Ordering::Relaxed);
                json!({ "kind": "oversized_line", "bytes": bytes })
            }
        };
        let reported = self.unparsed_lines.fetch_add(1, Ordering::Relaxed);
        if reported < MAX_REPORTED_UNPARSED_LINES {
            self.emit("provider.event", payload).await?;
        } else if self.store.is_ephemeral(&self.conversation_id) {
            // A private conversation's content stays out of the logs.
            tracing::warn!(
                conversation_id = %self.conversation_id,
                "skipping unparseable provider line beyond the reporting limit"
            );
        } else {
            tracing::warn!(
                conversation_id = %self.conversation_id,
                line = %payload,
                "skipping unparseable provider line beyond the reporting limit"
            );
        }
        Ok(Some(Value::Null))
    }

    /// Provider lines this turn (or runtime scope) could not use: every
    /// unparseable line, reported or not.
    pub fn unparsed_line_count(&self) -> usize {
        self.unparsed_lines.load(Ordering::Relaxed)
    }

    /// The lines among [`Self::unparsed_line_count`] dropped for size: unlike
    /// a banner, each was a frame the provider meant to send.
    pub fn oversized_line_count(&self) -> usize {
        self.oversized_lines.load(Ordering::Relaxed)
    }

    /// Runtime, scope and turn attribution shared by every emitted event.
    fn decorate(&self, event_type: &str, payload: &mut Value) {
        if let Some(object) = payload.as_object_mut() {
            if let Some(runtime_id) = &self.runtime_id {
                object.insert("runtimeId".to_owned(), json!(runtime_id));
            }
            if let Some(scope) = self.scope {
                // Usage already defines scope=message for accounting identity;
                // quota snapshots carry scope=account, not the turn scope.
                let predefined = matches!(
                    (event_type, object.get("scope").and_then(Value::as_str)),
                    ("usage.updated", Some("message")) | ("quota.updated", Some("account"))
                );
                if !predefined {
                    object.insert("scope".to_owned(), json!(scope));
                }
            }
        }
        if let (Some(turn_id), Some(object)) = (&self.current_turn_id, payload.as_object_mut()) {
            if let Some(native_turn_id) = object
                .get("turnId")
                .and_then(Value::as_str)
                .filter(|value| *value != turn_id)
                .map(ToOwned::to_owned)
            {
                object
                    .entry("nativeTurnId")
                    .or_insert(Value::String(native_turn_id));
            }
            object.insert("turnId".to_owned(), Value::String(turn_id.clone()));
        }
    }

    pub async fn save_provider_state(&self, state: ProviderState) -> Result<(), AppError> {
        match self.muted_route().await {
            MutedRoute::Unmuted => {}
            MutedRoute::Held => return Ok(()),
            MutedRoute::To(target) => return Box::pin(target.save_provider_state(state)).await,
        }
        self.store
            .save_provider_state(&self.conversation_id, state)
            .await
    }

    pub async fn request_permission(
        &self,
        provider_request_id: String,
        kind: impl Into<String>,
        title: impl Into<String>,
        details: Value,
        options: Value,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<PermissionDecision, AppError> {
        self.request_permission_with_provider_cancel(
            provider_request_id,
            kind,
            title,
            details,
            options,
            None,
            cancel,
        )
        .await
    }

    /// Lets a provider retire one native approval without cancelling the whole turn.
    /// The broker still journals the resolution and removes the pending prompt.
    #[allow(clippy::too_many_arguments)]
    pub async fn request_permission_with_provider_cancel(
        &self,
        provider_request_id: String,
        kind: impl Into<String>,
        title: impl Into<String>,
        details: Value,
        options: Value,
        provider_cancel: Option<&mut watch::Receiver<bool>>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<PermissionDecision, AppError> {
        match self.muted_route().await {
            MutedRoute::Unmuted => {}
            MutedRoute::Held => return Err(Self::muted_permission_refused()),
            MutedRoute::To(target) => {
                return Box::pin(target.request_permission_with_provider_cancel(
                    provider_request_id,
                    kind,
                    title,
                    details,
                    options,
                    provider_cancel,
                    cancel,
                ))
                .await
            }
        }
        self.permissions
            .request(
                self.clone(),
                provider_request_id,
                kind.into(),
                title.into(),
                details,
                options,
                None,
                provider_cancel,
                cancel,
            )
            .await
            .map(|(decision, _)| decision)
    }

    /// Like [`Self::request_permission`], also returning the paired device
    /// that answered.
    pub async fn request_permission_answered(
        &self,
        provider_request_id: String,
        kind: impl Into<String>,
        title: impl Into<String>,
        details: Value,
        options: Value,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<(PermissionDecision, String), AppError> {
        match self.muted_route().await {
            MutedRoute::Unmuted => {}
            MutedRoute::Held => return Err(Self::muted_permission_refused()),
            MutedRoute::To(target) => {
                return Box::pin(target.request_permission_answered(
                    provider_request_id,
                    kind,
                    title,
                    details,
                    options,
                    cancel,
                ))
                .await
            }
        }
        self.permissions
            .request(
                self.clone(),
                provider_request_id,
                kind.into(),
                title.into(),
                details,
                options,
                None,
                None,
                cancel,
            )
            .await
    }

    /// Like [`Self::request_permission`], but only the listed paired devices
    /// may answer; clients see them as `allowedDeviceIds`. Returns the
    /// device that answered with the decision.
    #[allow(clippy::too_many_arguments)]
    pub async fn request_permission_on_devices(
        &self,
        provider_request_id: String,
        kind: impl Into<String>,
        title: impl Into<String>,
        details: Value,
        options: Value,
        allowed_devices: Vec<String>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<(PermissionDecision, String), AppError> {
        match self.muted_route().await {
            MutedRoute::Unmuted => {}
            MutedRoute::Held => return Err(Self::muted_permission_refused()),
            MutedRoute::To(target) => {
                return Box::pin(target.request_permission_on_devices(
                    provider_request_id,
                    kind,
                    title,
                    details,
                    options,
                    allowed_devices,
                    cancel,
                ))
                .await
            }
        }
        self.permissions
            .request(
                self.clone(),
                provider_request_id,
                kind.into(),
                title.into(),
                details,
                options,
                Some(allowed_devices),
                None,
                cancel,
            )
            .await
    }
}

/// What [`ProviderDriver::prewarm`] did. Every value but `Warmed` is a skip,
/// reported to the client as its `reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderPrewarm {
    /// The provider process was started and prepared for the next turn.
    Warmed,
    /// The conversation already has a live process.
    AlreadyWarm,
    /// The provider (or this profile) starts a process for every turn.
    Unsupported,
    /// The provider's resident process limit is reached; nothing is evicted.
    Limit,
    /// Signing in may need the user (a browser login), which a warm never
    /// starts; the first turn authenticates.
    AuthRequired,
}

impl ProviderPrewarm {
    /// The skip reason; `None` for [`Self::Warmed`].
    pub fn reason(self) -> Option<&'static str> {
        match self {
            Self::Warmed => None,
            Self::AlreadyWarm => Some("already_warm"),
            Self::Unsupported => Some("unsupported_provider"),
            Self::Limit => Some("limit"),
            Self::AuthRequired => Some("auth_required"),
        }
    }
}

#[async_trait]
pub trait ProviderDriver: Send + Sync {
    async fn refresh_control_capabilities(&self) {}
    fn control_probe(&self) -> Option<Value> {
        None
    }

    /// Controls must target the currently running TodeX turn. A driver must
    /// reject a stale target before writing to the native transport.
    fn supports_live_controls(&self) -> bool {
        false
    }

    fn supports_native_queue(&self) -> bool {
        false
    }

    async fn control(
        &self,
        _conversation_id: &str,
        _expected_turn_id: &str,
        _request_id: &str,
        _control: ProviderControl,
    ) -> Result<Value, AppError> {
        Err(AppError::Unsupported(
            "This provider has no live control channel.".to_owned(),
        ))
    }

    async fn shutdown_session(&self, _conversation_id: &str) {}

    async fn shutdown_session_with_reason(&self, conversation_id: &str, _reason: &str) {
        self.shutdown_session(conversation_id).await;
    }

    /// Conversation IDs of resident sessions that currently look safe to close
    /// (not already stopping and not holding background work the driver tracks).
    /// Callers still check active turns, queues, permissions and ephemerality.
    async fn idle_session_ids(&self) -> Vec<String> {
        Vec::new()
    }

    fn supports_runtime_stop(&self) -> bool {
        false
    }

    /// Whether [`Self::stop_background_tasks`] can stop the background
    /// tasks a session runs between turns.
    fn supports_background_task_stop(&self) -> bool {
        false
    }

    /// Stops the background tasks the conversation's session runs while no
    /// turn does; returns the ids of those stopped.
    async fn stop_background_tasks(&self, _conversation_id: &str) -> Result<Vec<String>, AppError> {
        Err(AppError::Unsupported(
            "This provider cannot stop background tasks.".to_owned(),
        ))
    }

    /// Whether the resident runtime exchanges extension messages and UI
    /// requests (Pi's extension protocol).
    fn supports_extension_ui(&self) -> bool {
        false
    }

    async fn stop_runtime(&self, _conversation_id: &str) -> Result<Value, AppError> {
        Err(AppError::Unsupported(
            "This provider has no resident runtime to close.".to_owned(),
        ))
    }

    async fn session_commands(
        &self,
        _conversation_id: &str,
    ) -> Result<Option<ProviderSessionCommands>, AppError> {
        Ok(None)
    }

    async fn shutdown(&self) {}

    fn supports_native_compact(&self) -> bool {
        false
    }

    /// Whether (and how) this provider runs private conversations; `None`
    /// refuses `ephemeral: true`. A driver returning `Some` must honour
    /// `context.manifest.ephemeral`: no native session persistence, no
    /// resume, and nothing of the conversation outside its private folder
    /// ([`crate::private_dirs`]).
    fn private_conversations(&self) -> Option<PrivateConversations> {
        None
    }

    /// Whether `compact_session` honours summarization instructions.
    fn supports_compact_instructions(&self) -> bool {
        false
    }

    /// `instructions` is only `Some` when `supports_compact_instructions`.
    async fn compact_session(
        &self,
        _context: DriverContext,
        _instructions: Option<String>,
        _cancel: watch::Receiver<bool>,
    ) -> Result<(), AppError> {
        Err(AppError::Unsupported(
            "provider does not support native session compaction".to_owned(),
        ))
    }

    fn supports_native_fork(&self) -> bool {
        false
    }

    /// Whether `fork_session_at` runs: a fork that keeps the native history
    /// only up to a given turn.
    fn supports_fork_at(&self) -> bool {
        false
    }

    /// Forks the native session through the turn `point` names, inclusive.
    async fn fork_session_at(
        &self,
        _context: DriverContext,
        _point: &ForkPoint,
    ) -> Result<ProviderState, AppError> {
        Err(AppError::Unsupported(
            "This provider can only fork the whole conversation.".to_owned(),
        ))
    }

    /// Whether `goal` runs: the provider keeps working toward a goal on its
    /// own, through provider-initiated turns.
    fn supports_goal(&self) -> bool {
        false
    }

    /// Reads or changes the conversation's goal and returns it (`null`
    /// when none is set). `context.handles.provider_work` opens the turns
    /// the provider starts for it; `settings` are the launch settings those
    /// turns report; `sink` journals goal changes.
    async fn goal(
        &self,
        _context: DriverContext,
        _settings: DriverPrompt,
        _sink: DriverEventSink,
        _request: GoalRequest,
    ) -> Result<Value, AppError> {
        Err(AppError::Unsupported(
            "This provider has no native goal.".to_owned(),
        ))
    }

    async fn fork_session(&self, _context: DriverContext) -> Result<ProviderState, AppError> {
        Err(AppError::Unsupported(
            "provider does not support native session fork".to_owned(),
        ))
    }

    fn descriptor(&self) -> ProviderDescriptor;

    /// Discovery may spawn an authenticated probe session; providers whose
    /// catalogs need expensive per-model sweeps can raise this budget. The
    /// default keeps local CLI reads responsive.
    fn discovery_timeout(&self) -> Duration {
        Duration::from_secs(8)
    }

    async fn discover_models(
        &self,
        _workspace: &Path,
    ) -> Result<Vec<ProviderModelDescriptor>, AppError> {
        Ok(self.descriptor().models)
    }

    /// Model catalog with optional lazy expansion (`include_more`). Providers
    /// that do not defer catalog loading fall back to [`Self::discover_models`].
    async fn discover_model_catalog(
        &self,
        workspace: &Path,
        _include_more: bool,
    ) -> Result<ProviderModelCatalog, AppError> {
        Ok(ProviderModelCatalog {
            models: self.discover_models(workspace).await?,
            has_more_models: false,
        })
    }

    async fn discover_commands(
        &self,
        _workspace: &Path,
    ) -> Result<Vec<ProviderCommandDescriptor>, AppError> {
        Ok(Vec::new())
    }

    async fn discover_image_input(
        &self,
        _workspace: &Path,
        _profile: Option<&str>,
    ) -> Result<bool, AppError> {
        Ok(self.descriptor().capabilities.image_input)
    }

    /// Starts the conversation's resident process and runs what its first
    /// turn would do before sending the prompt (spawn, initialize, session
    /// setup), so the next turn reuses it. `settings` is the prompt the
    /// process is prepared for (its text and content are empty); `sink` is
    /// [`DriverEventSink::muted`]. Never evicts another conversation's
    /// process.
    async fn prewarm(
        &self,
        _context: DriverContext,
        _settings: DriverPrompt,
        _sink: DriverEventSink,
    ) -> Result<ProviderPrewarm, AppError> {
        Ok(ProviderPrewarm::Unsupported)
    }

    async fn run_turn(
        &self,
        context: DriverContext,
        prompt: DriverPrompt,
        sink: DriverEventSink,
        cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError>;
}

/// Deliberately bounded public controls. Native method names and arbitrary
/// provider configuration never cross this boundary unchecked.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", deny_unknown_fields)]
pub enum ProviderControl {
    Steer {
        text: String,
    },
    Configure {
        #[serde(default)]
        model: Option<String>,
        #[serde(default, rename = "reasoningEffort")]
        reasoning_effort: Option<String>,
    },
    QueueAdd {
        #[serde(rename = "itemId")]
        item_id: String,
        text: String,
    },
    QueueRemove {
        #[serde(rename = "itemId")]
        item_id: String,
    },
    QueueList,
    QueueClear,
}

pub struct PendingProviderControl {
    pub expected_turn_id: String,
    pub request_id: String,
    pub control: ProviderControl,
    pub respond_to: oneshot::Sender<Result<Value, AppError>>,
}

/// Answers permission requests without a client for conversations whose
/// owner has a standing policy (API keys set to auto-approve or reject).
#[async_trait]
pub trait PermissionPolicy: Send + Sync {
    /// The decision and the answering principal for a request, or `None` to
    /// leave it to the conversation's clients. `device_bound` requests name
    /// the devices that may answer them.
    async fn decide(
        &self,
        conversation_id: &str,
        options: &Value,
        device_bound: bool,
    ) -> Option<(PermissionDecision, String)>;
}

#[derive(Clone, Default)]
pub struct PermissionBroker {
    pending: Arc<DashMap<String, PendingPermission>>,
    policy: Arc<std::sync::RwLock<Option<Arc<dyn PermissionPolicy>>>>,
}

struct PendingPermission {
    conversation_id: String,
    /// The decision and the device that sent it.
    sender: oneshot::Sender<(PermissionDecision, String)>,
    kind: String,
    details: Value,
    options: Value,
    /// Device ids allowed to answer; `None` lets any owner device answer.
    allowed_devices: Option<Vec<String>>,
}

struct PendingPermissionCleanup {
    pending: Arc<DashMap<String, PendingPermission>>,
    permission_id: String,
}

impl Drop for PendingPermissionCleanup {
    fn drop(&mut self) {
        self.pending.remove(&self.permission_id);
    }
}

impl PermissionBroker {
    pub fn set_policy(&self, policy: Arc<dyn PermissionPolicy>) {
        *self
            .policy
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(policy);
    }

    fn policy(&self) -> Option<Arc<dyn PermissionPolicy>> {
        self.policy
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    #[allow(clippy::too_many_arguments)]
    async fn request(
        &self,
        sink: DriverEventSink,
        provider_request_id: String,
        kind: String,
        title: String,
        details: Value,
        options: Value,
        allowed_devices: Option<Vec<String>>,
        mut provider_cancel: Option<&mut watch::Receiver<bool>>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<(PermissionDecision, String), AppError> {
        let options = normalize_permission_options(options)?;
        let permission_id = format!("perm_{}", Uuid::new_v4().simple());
        let (sender, receiver) = oneshot::channel();
        self.pending.insert(
            permission_id.clone(),
            PendingPermission {
                conversation_id: sink.conversation_id.clone(),
                sender,
                kind: kind.clone(),
                details: details.clone(),
                options: options.clone(),
                allowed_devices: allowed_devices.clone(),
            },
        );
        let _cleanup = PendingPermissionCleanup {
            pending: self.pending.clone(),
            permission_id: permission_id.clone(),
        };
        let mut requested = json!({
            "permissionId": permission_id,
            "providerRequestId": provider_request_id,
            "kind": kind,
            "title": title,
            "details": details,
            "options": options,
        });
        if let Some(allowed_devices) = &allowed_devices {
            requested["allowedDeviceIds"] = json!(allowed_devices);
        }
        if sink.agent_call {
            requested["lifetime"] = json!("call");
        }
        sink.emit("permission.requested", requested).await?;
        // A standing policy answers right away; the request and its
        // resolution are journalled like any other.
        if let Some(policy) = self.policy() {
            if let Some(answer) = policy
                .decide(&sink.conversation_id, &options, allowed_devices.is_some())
                .await
            {
                if let Some((_, pending)) = self.pending.remove(&permission_id) {
                    let _ = pending.sender.send(answer);
                }
            }
        }

        // No deadline: the request waits until the user answers, the provider
        // retires it, the turn is cancelled, or the broker drops it (shutdown).
        // A user who steps away comes back to the same prompt.
        let decision = if let Some(provider_cancel) = provider_cancel.as_mut() {
            tokio::select! {
                result = receiver => result.map_err(|_| AppError::InvalidRequest("permission request was closed".to_owned())),
                changed = cancel.changed() => { let _ = changed; Err(AppError::TurnCancelled) },
                changed = provider_cancel.changed() => { let _ = changed; Err(AppError::TurnCancelled) },
            }
        } else {
            tokio::select! {
                result = receiver => result.map_err(|_| AppError::InvalidRequest("permission request was closed".to_owned())),
                changed = cancel.changed() => { let _ = changed; Err(AppError::TurnCancelled) },
            }
        };
        let (decision, device_id) = match decision {
            Ok(answer) => answer,
            Err(error) => {
                sink.emit(
                    "permission.resolved",
                    json!({
                        "permissionId": permission_id,
                        "outcome": "cancelled",
                        "optionId": Value::Null,
                    }),
                )
                .await?;
                return Err(error);
            }
        };
        sink.emit(
            "permission.resolved",
            json!({
                "permissionId": permission_id,
                "outcome": decision.outcome.as_str(),
                "optionId": decision.option_id,
            }),
        )
        .await?;
        Ok((decision, device_id))
    }

    /// Answers a pending request on behalf of `device_id`, the paired device
    /// that sent the decision.
    pub async fn resolve(
        &self,
        conversation_id: &str,
        permission_id: &str,
        device_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), AppError> {
        let entry = match self.pending.entry(permission_id.to_owned()) {
            dashmap::mapref::entry::Entry::Occupied(entry) => entry,
            dashmap::mapref::entry::Entry::Vacant(_) => {
                return Err(AppError::NotFound(format!(
                    "pending permission {permission_id}"
                )))
            }
        };
        let pending = entry.get();
        if pending.conversation_id != conversation_id {
            return Err(AppError::Unauthorized(
                "permission belongs to another conversation".to_owned(),
            ));
        }
        if let Some(allowed) = &pending.allowed_devices {
            if !allowed.iter().any(|allowed| allowed == device_id) {
                return Err(AppError::Unauthorized(
                    "this request must be answered on the device it names".to_owned(),
                ));
            }
        }
        validate_permission_decision(&pending.kind, &pending.details, &pending.options, &decision)?;
        let pending = entry.remove();
        pending
            .sender
            .send((decision, device_id.to_owned()))
            .map_err(|_| AppError::Conflict("permission request is no longer active".to_owned()))
    }

    /// Whether a dialog for this conversation is waiting on the user; such a
    /// wait has no deadline and is exempt from the provider idle watchdog.
    pub fn has_pending(&self, conversation_id: &str) -> bool {
        self.pending
            .iter()
            .any(|entry| entry.value().conversation_id == conversation_id)
    }

    /// Whether `permission_id` still waits on the user in `conversation_id`
    /// and can be answered there. The journal may hold requests that cannot:
    /// copied into a fork, or left by a request its caller dropped.
    pub fn is_waiting(&self, conversation_id: &str, permission_id: &str) -> bool {
        self.pending
            .get(permission_id)
            .is_some_and(|entry| entry.value().conversation_id == conversation_id)
    }

    pub fn expire_all(&self) {
        self.pending.clear();
    }
}

fn validate_permission_decision(
    kind: &str,
    details: &Value,
    options: &Value,
    decision: &PermissionDecision,
) -> Result<(), AppError> {
    let invalid = || {
        AppError::InvalidRequest(
            "permission response does not match the pending request".to_owned(),
        )
    };
    let options = options.as_array().ok_or_else(invalid)?;
    if !options.iter().any(|option| {
        option.get("kind").and_then(Value::as_str) == Some(decision.outcome.as_str())
            && decision
                .option_id
                .as_deref()
                .is_none_or(|id| option.get("optionId").and_then(Value::as_str) == Some(id))
    }) {
        return Err(invalid());
    }
    if matches!(decision.outcome, PermissionOutcome::Answer) {
        // Grok choice answers are encoded by the advertised option id, without a data object.
        if kind == "question" && decision.data.is_none() && decision.option_id.is_some() {
            return Ok(());
        }
        let data = decision.data.as_ref().ok_or_else(invalid)?;
        if kind == "user_input" {
            let answers = data
                .get("answers")
                .and_then(Value::as_object)
                .ok_or_else(invalid)?;
            let questions = details
                .get("questions")
                .and_then(Value::as_array)
                .ok_or_else(invalid)?;
            if questions.is_empty()
                || answers.len() != questions.len()
                || !questions.iter().all(|question| {
                    question
                        .get("id")
                        .and_then(Value::as_str)
                        .and_then(|id| answers.get(id))
                        .and_then(|answer| answer.get("answers"))
                        .and_then(Value::as_array)
                        .is_some_and(|values| {
                            !values.is_empty() && values.iter().all(Value::is_string)
                        })
                })
            {
                return Err(invalid());
            }
        } else if kind == "extension_ui" {
            match details.get("method").and_then(Value::as_str) {
                Some("confirm") if data.get("confirmed").is_some_and(Value::is_boolean) => {}
                Some("input" | "editor") if data.get("value").is_some_and(Value::is_string) => {}
                Some("select")
                    if data
                        .get("value")
                        .and_then(Value::as_str)
                        .is_some_and(|value| {
                            details
                                .get("options")
                                .and_then(Value::as_array)
                                .is_some_and(|options| {
                                    options.iter().any(|option| option.as_str() == Some(value))
                                })
                        }) => {}
                _ => return Err(invalid()),
            }
        } else if kind == "elicitation" {
            if !data.is_object() {
                return Err(invalid());
            }
            if details.get("mode").and_then(Value::as_str) == Some("url") {
                if data != &json!({ "completed": true }) {
                    return Err(invalid());
                }
            } else if let Some(schema) = details
                .get("requestedSchema")
                .or_else(|| details.get("schema"))
            {
                validate_elicitation_value(schema, data, 0)?;
            }
        } else if !matches!(kind, "question" | "questions") {
            return Err(invalid());
        }
    } else if decision.data.is_some()
        && !(kind == "plan"
            && matches!(decision.outcome, PermissionOutcome::RejectOnce)
            && decision
                .data
                .as_ref()
                .and_then(|data| data.get("feedback"))
                .is_some_and(Value::is_string))
        // The camera card's choices (camera, capture settings); the camera
        // tool checks them against what the card offered.
        && !(kind == "desktop_camera"
            && matches!(
                decision.outcome,
                PermissionOutcome::AllowOnce | PermissionOutcome::AllowAlways
            )
            && decision.data.as_ref().is_some_and(Value::is_object))
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_elicitation_value(schema: &Value, value: &Value, depth: usize) -> Result<(), AppError> {
    let invalid =
        || AppError::InvalidRequest("Answer does not match the requested form schema.".to_owned());
    if depth > 16 {
        return Err(invalid());
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        if !options.contains(value) {
            return Err(invalid());
        }
    }
    if schema
        .get("const")
        .is_some_and(|expected| expected != value)
    {
        return Err(invalid());
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("object") => {
            let object = value.as_object().ok_or_else(invalid)?;
            let properties = schema.get("properties").and_then(Value::as_object);
            if schema
                .get("required")
                .and_then(Value::as_array)
                .is_some_and(|required| {
                    required
                        .iter()
                        .any(|key| key.as_str().is_none_or(|key| !object.contains_key(key)))
                })
            {
                return Err(invalid());
            }
            for (key, value) in object {
                if let Some(property) = properties.and_then(|properties| properties.get(key)) {
                    validate_elicitation_value(property, value, depth + 1)?;
                } else if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
                    return Err(invalid());
                }
            }
        }
        Some("array") => {
            let items = value.as_array().ok_or_else(invalid)?;
            if let Some(item_schema) = schema.get("items") {
                for item in items {
                    validate_elicitation_value(item_schema, item, depth + 1)?;
                }
            }
            if schema
                .get("minItems")
                .and_then(Value::as_u64)
                .is_some_and(|min| items.len() < min as usize)
                || schema
                    .get("maxItems")
                    .and_then(Value::as_u64)
                    .is_some_and(|max| items.len() > max as usize)
            {
                return Err(invalid());
            }
        }
        Some("string") => {
            let text = value.as_str().ok_or_else(invalid)?;
            if schema
                .get("minLength")
                .and_then(Value::as_u64)
                .is_some_and(|min| text.chars().count() < min as usize)
                || schema
                    .get("maxLength")
                    .and_then(Value::as_u64)
                    .is_some_and(|max| text.chars().count() > max as usize)
            {
                return Err(invalid());
            }
        }
        Some("boolean") if !value.is_boolean() => return Err(invalid()),
        Some("integer") if !value.is_i64() && !value.is_u64() => return Err(invalid()),
        Some("number") if !value.is_number() => return Err(invalid()),
        Some("null") if !value.is_null() => return Err(invalid()),
        _ => {}
    }
    if let Some(number) = value.as_f64() {
        if schema
            .get("minimum")
            .and_then(Value::as_f64)
            .is_some_and(|min| number < min)
            || schema
                .get("maximum")
                .and_then(Value::as_f64)
                .is_some_and(|max| number > max)
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn normalize_permission_options(options: Value) -> Result<Value, AppError> {
    let Value::Array(options) = options else {
        if options.is_null() {
            return Ok(Value::Array(Vec::new()));
        }
        return Err(AppError::InvalidRequest(
            "permission options must be an array".to_owned(),
        ));
    };
    options
        .into_iter()
        .map(|option| {
            let Value::Object(option) = option else {
                return Err(AppError::InvalidRequest(
                    "permission option must be an object".to_owned(),
                ));
            };
            let option_id = option
                .get("optionId")
                .or_else(|| option.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    AppError::InvalidRequest("permission option id is required".to_owned())
                })?;
            let name = option
                .get("name")
                .or_else(|| option.get("label"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    AppError::InvalidRequest("permission option name is required".to_owned())
                })?;
            let kind = option
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or(option_id);
            if !matches!(
                kind,
                "allow_once"
                    | "allow_always"
                    | "reject_once"
                    | "reject_always"
                    | "abort_turn"
                    | "answer"
            ) {
                return Err(AppError::InvalidRequest(format!(
                    "unsupported permission option kind {kind}"
                )));
            }
            Ok(json!({
                "optionId": option_id,
                "id": option_id,
                "name": name,
                "label": name,
                "kind": kind,
            }))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elicitation_form_validates_required_values_and_url_confirmation() {
        let options = json!([{ "kind": "answer", "optionId": "submit" }]);
        let schema = json!({"requestedSchema": {"type":"object", "required":["count","color"],
            "additionalProperties":false, "properties": {"count":{"type":"integer","minimum":1},
            "color":{"type":"string","enum":["red","blue"]}}}});
        let decision = |data| PermissionDecision {
            outcome: PermissionOutcome::Answer,
            option_id: Some("submit".to_owned()),
            data: Some(data),
        };
        assert!(validate_permission_decision(
            "elicitation",
            &schema,
            &options,
            &decision(json!({"count":2,"color":"red"}))
        )
        .is_ok());
        for data in [
            json!({"count":0,"color":"red"}),
            json!({"count":1.5,"color":"red"}),
            json!({"count":2,"color":"green"}),
            json!({"count":2}),
            json!({"count":2,"color":"red","extra":true}),
        ] {
            assert!(validate_permission_decision(
                "elicitation",
                &schema,
                &options,
                &decision(data)
            )
            .is_err());
        }
        assert!(validate_permission_decision(
            "elicitation",
            &json!({"mode":"url"}),
            &options,
            &decision(json!({"completed":true}))
        )
        .is_ok());
        assert!(validate_permission_decision(
            "elicitation",
            &json!({"mode":"url"}),
            &options,
            &decision(json!({}))
        )
        .is_err());
    }

    #[test]
    fn provider_capabilities_publish_image_input_in_camel_case() {
        let value = serde_json::to_value(ProviderCapabilities {
            image_input: true,
            image_input_mode: ImageInputMode::Always,
            ..super::super::profile::profile(ProviderKind::Codex).capabilities()
        })
        .unwrap();

        assert_eq!(value["imageInput"], true);
        assert_eq!(value["imageInputMode"], "always");
        assert!(value.get("image_input").is_none());
    }

    #[tokio::test]
    async fn permission_persistence_failure_cleans_pending_request() {
        let root = std::env::temp_dir().join(format!(
            "todex-permission-cleanup-{}",
            Uuid::new_v4().simple()
        ));
        let store = ConversationStore::new(root.clone()).await.unwrap();
        let broker = PermissionBroker::default();
        let sink = DriverEventSink::new(
            store,
            ConversationEventHub::default(),
            broker.clone(),
            "not-a-conversation-id",
        );
        let (_cancel, mut cancel_rx) = watch::channel(false);

        assert!(broker
            .request(
                sink,
                "provider-request".to_owned(),
                "tool".to_owned(),
                "Allow tool?".to_owned(),
                Value::Null,
                Value::Null,
                None,
                None,
                &mut cancel_rx,
            )
            .await
            .is_err());
        assert!(broker.pending.is_empty());
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[test]
    fn permission_options_are_canonical_and_keep_legacy_aliases() {
        let options = normalize_permission_options(json!([
            { "id": "allow_once", "label": "Allow once" },
            { "optionId": "answer", "name": "Answer", "kind": "answer" }
        ]))
        .unwrap();
        assert_eq!(options[0]["optionId"], "allow_once");
        assert_eq!(options[0]["name"], "Allow once");
        assert_eq!(options[0]["kind"], "allow_once");
        assert_eq!(options[1]["id"], "answer");
        assert_eq!(options[1]["label"], "Answer");
    }
    #[test]
    fn product_permission_modes_preserve_native_boundaries() {
        let config = |provider, mode, work| {
            resolve_execution_config(provider, Some(mode), Some(work), None, None, None)
        };
        let ask = config(ProviderKind::Codex, "ask", "implement").unwrap();
        assert_eq!(ask.approval_policy.as_deref(), Some("on-request"));
        assert_eq!(ask.approvals_reviewer.as_deref(), Some("user"));
        let auto = config(ProviderKind::Codex, "auto", "plan").unwrap();
        assert_eq!(auto.approvals_reviewer.as_deref(), Some("auto_review"));
        assert_eq!(auto.sandbox_mode.as_deref(), Some("workspace-write"));
        assert_eq!(auto.work_mode, "plan");
        let full = config(ProviderKind::Codex, "full-access", "implement").unwrap();
        assert_eq!(full.approval_policy.as_deref(), Some("never"));
        assert_eq!(full.sandbox_mode.as_deref(), Some("danger-full-access"));
        for (mode, native) in [
            ("ask", "default"),
            ("accept-edits", "acceptEdits"),
            ("auto", "auto"),
            ("full-access", "bypassPermissions"),
        ] {
            assert_eq!(
                config(ProviderKind::ClaudeCode, mode, "implement")
                    .unwrap()
                    .provider_mode
                    .as_deref(),
                Some(native)
            );
            assert_eq!(
                config(ProviderKind::ClaudeCode, mode, "plan")
                    .unwrap()
                    .provider_mode
                    .as_deref(),
                Some("plan")
            );
        }
        assert!(config(ProviderKind::Pi, "full-access", "implement").is_ok());
        assert!(config(ProviderKind::Pi, "auto", "implement").is_err());
        assert!(config(ProviderKind::Pi, "ask", "implement").is_err());
        assert!(config(ProviderKind::Pi, "full-access", "plan").is_ok());
        assert!(config(ProviderKind::Pi, "auto", "plan").is_err());
        // Devin offers only manual approval and full access; a stale `auto`
        // selection degrades to `ask` instead of erroring.
        let stale_auto = config(ProviderKind::Devin, "auto", "implement").unwrap();
        assert_eq!(stale_auto.permission_mode, "ask");
        assert!(config(ProviderKind::Devin, "ask", "plan").is_ok());
        assert!(config(ProviderKind::Devin, "full-access", "implement").is_ok());
        let auto = config(ProviderKind::Antigravity, "auto", "implement").unwrap();
        assert_eq!(auto.permission_mode, "auto");
        // `accept-edits` is Claude Code's alone; nobody else maps it.
        for provider in ProviderKind::ALL
            .into_iter()
            .filter(|provider| *provider != ProviderKind::ClaudeCode)
        {
            assert!(
                config(provider, "accept-edits", "implement").is_err(),
                "{provider:?}"
            );
        }
        for provider in [ProviderKind::Acp, ProviderKind::GrokBuild] {
            assert!(config(provider, "ask", "implement").is_ok());
            assert!(config(provider, "auto", "implement").is_err());
            assert!(config(provider, "full-access", "implement").is_err());
            assert!(config(provider, "ask", "plan").is_err());
        }
    }

    #[test]
    fn legacy_read_only_cannot_be_silently_replaced_by_new_modes() {
        for provider in [ProviderKind::Codex, ProviderKind::ClaudeCode] {
            for mode in ["ask", "accept-edits", "auto", "full-access"] {
                assert!(resolve_execution_config(
                    provider,
                    Some(mode),
                    None,
                    None,
                    Some("read-only"),
                    None
                )
                .is_err());
            }
            let legacy =
                resolve_execution_config(provider, None, None, None, Some("read-only"), None)
                    .unwrap();
            assert_eq!(legacy.sandbox_mode.as_deref(), Some("read-only"));
        }
        assert!(resolve_execution_config(
            ProviderKind::Codex,
            Some("ask"),
            Some("unknown"),
            None,
            None,
            None
        )
        .is_err());
    }

    #[test]
    fn permission_controls_reject_unsupported_and_conflicting_inputs() {
        assert!(resolve_permission_config(ProviderKind::Codex, None, Some("root"), None).is_err());
        assert!(resolve_permission_config(
            ProviderKind::Codex,
            Some("read-only"),
            Some("danger-full-access"),
            None
        )
        .is_err());
        assert!(
            resolve_permission_config(ProviderKind::Pi, None, Some("read-only"), None).is_err()
        );
        assert_eq!(
            resolve_permission_config(ProviderKind::ClaudeCode, None, Some("read-only"), None)
                .unwrap()
                .provider_mode
                .as_deref(),
            Some("plan")
        );
        assert_eq!(
            resolve_permission_config(ProviderKind::Codex, None, None, None)
                .unwrap()
                .approval_policy
                .as_deref(),
            Some("on-request")
        );
    }

    #[tokio::test]
    async fn invalid_permission_answers_preserve_pending_request() {
        let broker = PermissionBroker::default();
        let (sender, receiver) = oneshot::channel();
        broker.pending.insert(
            "p".to_owned(),
            PendingPermission {
                conversation_id: "c".to_owned(),
                sender,
                kind: "command".to_owned(),
                details: Value::Null,
                options: normalize_permission_options(
                    json!([{ "id": "allow", "kind": "allow_once", "name": "Allow" }]),
                )
                .unwrap(),
                allowed_devices: None,
            },
        );
        let answer = PermissionDecision {
            outcome: PermissionOutcome::Answer,
            option_id: None,
            data: Some(json!({"answers": {}})),
        };
        assert!(broker.resolve("c", "p", "dev", answer).await.is_err());
        assert!(broker.pending.contains_key("p"));
        let valid = PermissionDecision {
            outcome: PermissionOutcome::AllowOnce,
            option_id: Some("allow".to_owned()),
            data: None,
        };
        assert!(broker
            .resolve("other", "p", "dev", valid.clone())
            .await
            .is_err());
        assert!(broker
            .resolve(
                "c",
                "p",
                "dev",
                PermissionDecision {
                    option_id: Some("forged".to_owned()),
                    ..valid.clone()
                }
            )
            .await
            .is_err());
        broker
            .resolve("c", "p", "dev", valid.clone())
            .await
            .unwrap();
        assert!(matches!(
            receiver.await.unwrap().0.outcome,
            PermissionOutcome::AllowOnce
        ));
        assert!(broker.resolve("c", "p", "dev", valid).await.is_err());
    }

    #[tokio::test]
    async fn identical_quota_and_usage_repeats_are_journalled_once() {
        let root =
            std::env::temp_dir().join(format!("todex-snapshot-dedupe-{}", Uuid::new_v4().simple()));
        let store = ConversationStore::new(root.clone()).await.unwrap();
        let manifest = store
            .create(ConversationManifest::new(
                ProviderKind::Codex,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let quota = crate::quota_store::QuotaStore::default();
        let sink = DriverEventSink::new(
            store.clone(),
            ConversationEventHub::default(),
            PermissionBroker::default(),
            &manifest.id,
        )
        .with_turn_id("turn-1")
        .with_quota(quota.clone());
        let limits = |used: u64| json!({"provider": "codex", "scope": "account", "windows": [{"usedPercent": used}]});
        let usage = json!({"provider": "codex", "source": "provider", "usage": {"total": 5}});

        let first = sink.emit("quota.updated", limits(10)).await.unwrap();
        // Clones share the last snapshot; a repeat returns the journalled event.
        let repeat = sink
            .clone()
            .emit("quota.updated", limits(10))
            .await
            .unwrap();
        assert_eq!(repeat.sequence, first.sequence);
        sink.emit("quota.updated", limits(20)).await.unwrap();
        sink.emit("quota.updated", limits(20)).await.unwrap();
        sink.emit("quota.updated", limits(10)).await.unwrap();
        sink.emit("usage.updated", usage.clone()).await.unwrap();
        sink.emit("usage.updated", usage.clone()).await.unwrap();
        // Another turn attributes the same counters differently.
        let next_turn = sink.clone().with_turn_id("turn-2");
        next_turn
            .emit("usage.updated", usage.clone())
            .await
            .unwrap();
        // Other event types are never deduplicated.
        sink.emit("plan.updated", json!({"plan": []}))
            .await
            .unwrap();
        sink.emit("plan.updated", json!({"plan": []}))
            .await
            .unwrap();

        // Every update still refreshes the REST quota snapshot.
        sink.emit("quota.updated", limits(10)).await.unwrap();
        assert_eq!(quota.get("codex").unwrap()["windows"][0]["usedPercent"], 10);

        let history = store.complete_history(&manifest.id).await.unwrap();
        let journalled: Vec<_> = history
            .iter()
            .filter(|event| event.event_type != "conversation.created")
            .map(|event| {
                (
                    event.event_type.as_str(),
                    event.payload["windows"][0]["usedPercent"].as_u64(),
                    event.payload["turnId"].as_str(),
                )
            })
            .collect();
        assert_eq!(
            journalled,
            [
                ("quota.updated", Some(10), Some("turn-1")),
                ("quota.updated", Some(20), Some("turn-1")),
                ("quota.updated", Some(10), Some("turn-1")),
                ("usage.updated", None, Some("turn-1")),
                ("usage.updated", None, Some("turn-2")),
                ("plan.updated", None, Some("turn-1")),
                ("plan.updated", None, Some("turn-1")),
            ]
        );
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    /// A user who steps away for hours comes back to the same prompt.
    #[tokio::test(start_paused = true)]
    async fn pending_permissions_wait_for_the_user_without_a_deadline() {
        let root = std::env::temp_dir().join(format!(
            "todex-permission-no-deadline-{}",
            Uuid::new_v4().simple()
        ));
        let store = ConversationStore::new(root.clone()).await.unwrap();
        let manifest = store
            .create(ConversationManifest::new(
                ProviderKind::ClaudeCode,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let broker = PermissionBroker::default();
        let sink = DriverEventSink::new(
            store.clone(),
            ConversationEventHub::default(),
            broker.clone(),
            &manifest.id,
        );
        let (_cancel, mut cancel_rx) = watch::channel(false);
        let request = {
            let sink = sink.clone();
            tokio::spawn(async move {
                sink.request_permission(
                    "r".to_owned(),
                    "plan",
                    "Approve Claude's plan?",
                    Value::Null,
                    json!([{ "id": "allow", "kind": "allow_once", "name": "Approve" }]),
                    &mut cancel_rx,
                )
                .await
            })
        };
        let permission_id = loop {
            if let Some(entry) = broker.pending.iter().next() {
                break entry.key().clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
        assert!(!request.is_finished());
        assert!(broker.has_pending(&manifest.id));
        assert!(broker.is_waiting(&manifest.id, &permission_id));
        // A fork's copy of the request is not answerable in the fork.
        assert!(!broker.is_waiting("conv_fork", &permission_id));
        broker
            .resolve(
                &manifest.id,
                &permission_id,
                "dev",
                PermissionDecision {
                    outcome: PermissionOutcome::AllowOnce,
                    option_id: Some("allow".to_owned()),
                    data: None,
                },
            )
            .await
            .unwrap();
        let decision = request.await.unwrap().unwrap();
        assert!(matches!(decision.outcome, PermissionOutcome::AllowOnce));
        assert!(!broker.is_waiting(&manifest.id, &permission_id));
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn device_restricted_permissions_reject_other_devices() {
        let root = std::env::temp_dir().join(format!(
            "todex-permission-devices-{}",
            Uuid::new_v4().simple()
        ));
        let store = ConversationStore::new(root.clone()).await.unwrap();
        let manifest = store
            .create(ConversationManifest::new(
                ProviderKind::Codex,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let broker = PermissionBroker::default();
        let sink = DriverEventSink::new(
            store.clone(),
            ConversationEventHub::default(),
            broker.clone(),
            &manifest.id,
        );
        let (_cancel, mut cancel_rx) = watch::channel(false);
        let request = {
            let sink = sink.clone();
            tokio::spawn(async move {
                sink.request_permission_on_devices(
                    "r".to_owned(),
                    "desktop_browser",
                    "Allow?",
                    Value::Null,
                    json!([{ "id": "allow", "kind": "allow_always", "name": "Allow" }]),
                    vec!["dev_desk".to_owned()],
                    &mut cancel_rx,
                )
                .await
            })
        };
        let permission_id = loop {
            if let Some(entry) = broker.pending.iter().next() {
                break entry.key().clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        };
        let allow = PermissionDecision {
            outcome: PermissionOutcome::AllowAlways,
            option_id: Some("allow".to_owned()),
            data: None,
        };
        assert!(matches!(
            broker
                .resolve(&manifest.id, &permission_id, "dev_phone", allow.clone())
                .await,
            Err(AppError::Unauthorized(_))
        ));
        assert!(broker.pending.contains_key(&permission_id));
        broker
            .resolve(&manifest.id, &permission_id, "dev_desk", allow)
            .await
            .unwrap();
        let (decision, device) = request.await.unwrap().unwrap();
        assert!(matches!(decision.outcome, PermissionOutcome::AllowAlways));
        assert_eq!(device, "dev_desk");
        let replay = store.replay(&manifest.id, 0, 100).await.unwrap();
        let requested = replay
            .events
            .iter()
            .find(|event| event.event_type == "permission.requested")
            .unwrap();
        assert_eq!(requested.payload["allowedDeviceIds"], json!(["dev_desk"]));
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[test]
    fn user_input_and_extension_answers_require_the_expected_shape() {
        let options = normalize_permission_options(
            json!([{ "id": "answer", "kind": "answer", "name": "Answer" }]),
        )
        .unwrap();
        let mut decision = PermissionDecision {
            outcome: PermissionOutcome::Answer,
            option_id: None,
            data: Some(json!({"answers": {}})),
        };
        let details = json!({"questions": [{"id": "q"}]});
        assert!(validate_permission_decision("user_input", &details, &options, &decision).is_err());
        decision.data = Some(json!({"answers": {"q": {"answers": ["yes"]}}}));
        assert!(validate_permission_decision("user_input", &details, &options, &decision).is_ok());
        assert!(validate_permission_decision(
            "extension_ui",
            &json!({"method":"confirm"}),
            &options,
            &decision
        )
        .is_err());
        decision.data = Some(json!({"confirmed": false}));
        assert!(validate_permission_decision(
            "extension_ui",
            &json!({"method":"confirm"}),
            &options,
            &decision
        )
        .is_ok());
    }
    #[test]
    fn grok_advertised_choice_does_not_require_answer_data() {
        let options = normalize_permission_options(
            json!([{ "id":"answer:0:1", "kind":"answer", "name":"Choice" }]),
        )
        .unwrap();
        let decision = PermissionDecision {
            outcome: PermissionOutcome::Answer,
            option_id: Some("answer:0:1".to_owned()),
            data: None,
        };
        assert!(validate_permission_decision("question", &json!({}), &options, &decision).is_ok());
    }
    #[test]
    fn removing_sandbox_does_not_implicitly_disable_approvals() {
        let effective =
            resolve_permission_config(ProviderKind::Codex, None, Some("danger-full-access"), None)
                .unwrap();
        assert_eq!(effective.approval_policy.as_deref(), Some("on-request"));
        let preset =
            resolve_permission_config(ProviderKind::Codex, Some(":danger-full-access"), None, None)
                .unwrap();
        assert_eq!(preset.approval_policy.as_deref(), Some("never"));
    }
}
