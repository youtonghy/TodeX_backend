use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::task::JoinSet;

use crate::config::AgentConfig;
use crate::conversation::{DeltaFragment, PendingDelta, ProviderKind};
use crate::error::AppError;

use super::discovery::CatalogCache;
use super::process::{executable_available, provider_exit_error, CommandSpec, JsonLineProcess};
use super::profile::{
    CatalogProfile, CatalogSource, ConfigHome, McpInjection, ProcessModel, ProviderProfile,
    SkillInjection, UserConfigFile,
};
use super::types::{
    AfterPlan, DriverContext, DriverEventSink, DriverPrompt, DriverTurnResult, ImageInputMode,
    LostWork, PendingProviderControl, PermissionConfigCapabilities, PermissionOutcome,
    ProviderCommandDescriptor, ProviderControl, ProviderDescriptor, ProviderDriver,
    ProviderPrewarm, ProviderSessionCommands, ProviderWork, ProviderWorkHandle, TurnModeHandle,
};

mod plan_mode;
mod subagents;

const MAX_PI_SESSIONS: usize = PROFILE.process_model.max_sessions().unwrap();
/// A resident Pi process with no turn, query, background event or open
/// dialog for this long is stopped; the next turn resumes its session file.
/// The default of `[agent].provider_keepalive_seconds`.
#[cfg(all(test, unix))]
const SESSION_IDLE_TIMEOUT: Duration = PROFILE.process_model.idle_timeout().unwrap();
/// How long a turn waits for a stopping resident process (flush, dialog
/// closure and graceful termination) before reopening the session.
const PI_STOP_WAIT: Duration = Duration::from_secs(10);
/// The longest background subagents keep a process past its keepalive,
/// counted from the end of the last turn, as for Claude Code.
const MAX_BACKGROUND_HOLD: Duration = Duration::from_secs(6 * 3600);
/// How long settled background runs keep the process for the report Pi
/// starts on them: pi-subagents holds a group's notification up to 30 s.
const REPORT_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(60)
};
/// While background work holds the process, how often the hold is
/// re-evaluated: the plugin's status line can clear without a frame that
/// reaches the worker loop.
const HOLD_RECHECK: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(30)
};
/// How long a run Pi started on its own waits for the turn that takes it
/// over before it is journalled without one.
const ADOPT_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(10)
};
/// How long a stopping worker waits for the loss of its background work to
/// be journalled.
const REPORT_LOST_TIMEOUT: Duration = Duration::from_secs(2);
const PI_UI_UPDATE_INTERVAL: Duration = Duration::from_millis(100);
/// Pi streams thinking/text a few characters at a time; fragments of one block
/// are merged (shared window and size limits) so the journal does not store
/// one event per token.
const PI_DELTA_TEXT: &[&str] = &["/delta/delta"];
/// Minimum spacing between `tool_execution_update` snapshots of one tool
/// call, as for ACP: each carries the whole accumulated `partialResult`.
const PI_TOOL_UPDATE_INTERVAL: Duration = Duration::from_millis(500);

/// What Pi supports and how TodeX adapts to it.
pub(super) const PROFILE: ProviderProfile = ProviderProfile {
    kind: ProviderKind::Pi,
    display_name: "Pi",
    permission_config: PermissionConfigCapabilities {
        // TodeX's own extension keeps Pi read-only while it plans.
        supports_plan: true,
        description: "Pi runs its tools without approvals or a sandbox. Plan mode blocks tools that are not known to be read-only until the plan is approved.",
        ..PermissionConfigCapabilities::unsupported(&["full-access"])
    },
    native_fork: true,
    native_compact: true,
    native_resume: true,
    cancel: true,
    permissions: false,
    tool_events: true,
    native_skills: true,
    native_mcp: false,
    model_selection: true,
    image_input: true,
    image_input_mode: ImageInputMode::Model,
    mcp_injection: McpInjection::PiExtension,
    skill_injection: SkillInjection::PromptText,
    profile_required: false,
    recovery_full_scan: true,
    process_model: ProcessModel::Resident {
        idle: Some(Duration::from_secs(300)),
        max_sessions: 32,
    },
    discovery_cache_ttl: Some(Duration::from_secs(60)),
    catalog: CatalogProfile {
        source: CatalogSource::Filesystem,
        config_home: ConfigHome {
            env: Some("PI_CODING_AGENT_DIR"),
            home_relative: ".pi/agent",
        },
        project_skills: ".pi/skills",
        mcp_user_files: &[
            UserConfigFile::ConfigHome("mcp.json"),
            UserConfigFile::ConfigHome("settings.json"),
        ],
        mcp_project_files: &[".pi/mcp.json", ".mcp.json"],
        mcp_user_source: "pi-user",
        mcp_project_source: "pi-project",
    },
};

pub struct PiDriver {
    binary: String,
    /// TodeX's plan extension, loaded into every runtime (see [`plan_mode`]).
    plan_extension: PathBuf,
    sessions: Arc<Mutex<HashMap<String, PiSessionHandle>>>,
    /// Conversations whose process is being spawned. Reserved under the
    /// sessions lock, so the spawn itself runs without holding it.
    starting: std::sync::Mutex<HashMap<String, PendingStart>>,
    /// How long a resident process may sit without activity.
    idle_timeout: Duration,
    /// How long background subagents may keep it past the last turn.
    background_hold: Duration,
    /// Holds spawns until released, so tests can act while one is in flight.
    #[cfg(test)]
    spawn_gate: Option<Arc<tokio::sync::Semaphore>>,
    models: CatalogCache<Vec<super::types::ProviderModelDescriptor>>,
    commands: CatalogCache<Vec<ProviderCommandDescriptor>>,
}

#[derive(Clone)]
struct PiSessionHandle {
    turns: mpsc::Sender<PiTurnRequest>,
    controls: mpsc::Sender<PendingProviderControl>,
    requests: mpsc::Sender<PiSessionRequest>,
    shutdown: watch::Sender<Option<String>>,
    /// Set by the worker once it has decided to stop on its own (idle,
    /// process exit, protocol error). New turns wait for it to finish.
    stopping: Arc<AtomicBool>,
    /// Set by the worker while background subagents (or a run Pi started on
    /// its own) live in the process: restarting it would lose them.
    background: Arc<AtomicBool>,
    runtime_id: String,
    /// The TodeX MCP servers the resident process was spawned with; a turn
    /// whose [`DriverContext::agent_mcp`] differs reopens the runtime so newly
    /// enabled or disabled servers take effect.
    agent_mcp: Option<crate::agent_mcp::AgentMcpLaunch>,
    /// Managed config revision when this process was spawned (`None` when
    /// pinned/private so its in-memory context is never discarded).
    config_revision: Option<(u64, u64)>,
}

/// A spawn in progress. Closing paths record their reason here and wait
/// for the spawn to finish; the new runtime is then shut down at once.
struct PendingStart {
    close_reason: Option<String>,
    /// Dropped with the entry, which wakes every subscribed waiter.
    done: watch::Sender<()>,
}

impl PendingStart {
    fn new() -> Self {
        Self {
            close_reason: None,
            done: watch::channel(()).0,
        }
    }
}

struct PiSessionRequest {
    id: String,
    response: oneshot::Sender<Result<Vec<ProviderCommandDescriptor>, AppError>>,
}

/// Releases a conversation's spawn reservation in [`PiDriver::starting`].
struct StartingReservation<'a> {
    starting: &'a std::sync::Mutex<HashMap<String, PendingStart>>,
    conversation_id: &'a str,
}

impl Drop for StartingReservation<'_> {
    fn drop(&mut self) {
        self.starting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(self.conversation_id);
    }
}

struct PiTurnRequest {
    context: DriverContext,
    prompt: DriverPrompt,
    cancel: watch::Receiver<bool>,
    /// The turn's sink; a runtime a prewarm started journals through it
    /// from its first turn on.
    sink: Option<DriverEventSink>,
    result: oneshot::Sender<PiTurnReply>,
}

enum PiTurnReply {
    Finished(Result<DriverTurnResult, AppError>),
    /// The worker stopped before starting this turn. `retry` is false when
    /// the stop was requested, so the turn must not reopen the runtime.
    NotStarted {
        turn: Box<(DriverContext, DriverPrompt)>,
        retry: bool,
    },
}

fn pi_closing_error() -> AppError {
    AppError::Conflict("Pi runtime is closing; retry after it stops".to_owned())
}

impl PiDriver {
    /// A new session with Pi's branch before user entry `entry`, or all of it.
    async fn fork_before(
        &self,
        context: DriverContext,
        entry: Option<&str>,
    ) -> Result<crate::conversation::ProviderState, AppError> {
        self.ensure_no_background(&context.manifest.id).await?;
        self.close_session(&context.manifest.id, "maintenance_clone")
            .await;
        let mut process = self.open_existing(&context).await?;
        let result = async {
            let (_cancel, receiver) = watch::channel(false);
            let mut rpc = PiRpc::new(&mut process, None, receiver);
            rpc.process
                .send(&json!({"id":"state","type":"get_state"}))
                .await?;
            let state = rpc.wait_response("state").await?;
            verify_pi_session(&state, context.provider_state.native_session_id.as_deref())?;
            // clone keeps the full current leaf, while fork(entryId) restarts
            // from a selected user message.
            let command = match entry {
                Some(entry) => json!({"id":"clone","type":"fork","entryId":entry}),
                None => json!({"id":"clone","type":"clone"}),
            };
            rpc.process.send(&command).await?;
            let response = rpc.wait_response("clone").await?;
            if response.pointer("/data/cancelled").and_then(Value::as_bool) != Some(false) {
                return Err(AppError::ProviderUnavailable(
                    "Pi clone was cancelled or returned an invalid result".to_owned(),
                ));
            }
            rpc.process
                .send(&json!({"id":"cloned-state","type":"get_state"}))
                .await?;
            let state = rpc.wait_response("cloned-state").await?;
            let native = state
                .pointer("/data/sessionId")
                .and_then(Value::as_str)
                .filter(|id| {
                    !id.is_empty()
                        && Some(*id) != context.provider_state.native_session_id.as_deref()
                })
                .ok_or_else(|| {
                    AppError::ProviderUnavailable(
                        "Pi clone did not create a new session".to_owned(),
                    )
                })?;
            let mut result = crate::conversation::ProviderState::new(ProviderKind::Pi);
            result.native_session_id = Some(native.to_owned());
            result.recoverable = true;
            Ok(result)
        }
        .await;
        process.terminate().await;
        result
    }

    /// The command line of a runtime serving `context` with `prompt`'s model
    /// and thinking level.
    fn launch(
        &self,
        context: &DriverContext,
        prompt: &DriverPrompt,
    ) -> Result<CommandSpec, AppError> {
        super::types::resolve_execution_config(
            context.manifest.provider,
            prompt.permission_mode.as_deref(),
            prompt.work_mode.as_deref(),
            prompt.permission_profile.as_deref(),
            prompt.sandbox_mode.as_deref(),
            prompt.approval_policy.as_deref(),
        )?;
        let native_session_id = context
            .provider_state
            .native_session_id
            .clone()
            .unwrap_or_else(|| context.manifest.id.clone());
        let mut spec = CommandSpec::new(&self.binary, &context.manifest.workspace);
        let ephemeral = context.manifest.ephemeral;
        spec.args = vec![
            "--mode".to_owned(),
            "rpc".to_owned(),
            // A private conversation's session is never stored, so every
            // process starts it anew under the same id.
            if context.provider_state.native_session_id.is_some() && !ephemeral {
                "--session"
            } else {
                "--session-id"
            }
            .to_owned(),
            native_session_id,
            "--approve".to_owned(),
        ];
        // Always loaded, so a resident process enters and leaves Plan mode
        // without a restart.
        plan_mode::write_extension(&self.plan_extension)?;
        spec.args.push("-e".to_owned());
        spec.args
            .push(self.plan_extension.to_string_lossy().into_owned());
        if ephemeral {
            spec.private = true;
            spec.args.push("--no-session".to_owned());
            // Extensions (pi-subagents) persist their own sessions even with
            // `--no-session`; they land in the private folder.
            let sessions = crate::private_dirs::root()
                .ensure_subdir(&context.manifest.id, "pi-sessions")
                .map_err(|error| {
                    AppError::Io(std::io::Error::other(format!(
                        "the private conversation folder is unavailable: {error}"
                    )))
                })?;
            spec.env.insert(
                "PI_CODING_AGENT_SESSION_DIR".to_owned(),
                sessions.to_string_lossy().into_owned(),
            );
            // pi-subagents writes task output under `$TMPDIR`.
            crate::private_dirs::private_temp_env(&mut spec, &context.manifest.id)?;
        }
        if let Some(model) = &prompt.model {
            spec.push_flag_value("--model", model)?;
        }
        if let Some(effort) = &prompt.reasoning_effort {
            spec.push_flag_value("--thinking", effort)?;
        }
        if let Some(launch) = &context.agent_mcp {
            spec.args.extend(super::mcp_injection::pi_args(launch));
            let (key, val) = super::mcp_injection::pi_env(launch)?;
            spec.env.insert(key, val);
        }
        Ok(spec)
    }

    /// Spawns the conversation's runtime and registers it. The caller holds
    /// the conversation's [`StartingReservation`]. A runtime started with a
    /// muted `sink` (a prewarm) journals nothing until its first turn.
    async fn start_runtime(
        &self,
        conversation_id: &str,
        spec: &CommandSpec,
        sink: &DriverEventSink,
        agent_mcp: Option<crate::agent_mcp::AgentMcpLaunch>,
        pinned: bool,
    ) -> Result<PiSessionHandle, AppError> {
        let process = JsonLineProcess::spawn(spec).await?;
        let (turns, turn_rx) = mpsc::channel(1);
        let (controls, control_rx) = mpsc::channel(32);
        let (requests, request_rx) = mpsc::channel(16);
        let (shutdown, shutdown_rx) = watch::channel(None);
        let stopping = Arc::new(AtomicBool::new(false));
        let background = Arc::new(AtomicBool::new(false));
        let runtime_id = format!("pi-runtime-{}", uuid::Uuid::new_v4().simple());
        let session_sink = sink.clone().for_runtime(runtime_id.clone());
        let handle = PiSessionHandle {
            turns,
            controls,
            requests,
            shutdown,
            stopping: stopping.clone(),
            background: background.clone(),
            runtime_id,
            agent_mcp,
            config_revision: (!pinned)
                .then(|| crate::agent_providers::config_revision_for(ProviderKind::Pi)),
        };
        tokio::spawn(pi_session_worker(
            process,
            session_sink,
            turn_rx,
            control_rx,
            request_rx,
            shutdown_rx,
            stopping,
            background,
            // A private conversation's process holds its only context.
            if pinned {
                super::types::PINNED_IDLE_TIMEOUT
            } else {
                self.idle_timeout
            },
            self.background_hold,
        ));
        let mut sessions = self.sessions.lock().await;
        // A close that arrived during the spawn found only the
        // reservation; honor it now that there is a handle.
        let close_reason = self
            .starting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(conversation_id)
            .and_then(|pending| pending.close_reason.clone());
        let closing = close_reason.is_some();
        if closing {
            handle.shutdown.send_replace(close_reason);
        }
        sessions.insert(conversation_id.to_owned(), handle.clone());
        if closing {
            return Err(pi_closing_error());
        }
        Ok(handle)
    }

    pub fn new(config: &AgentConfig, data_dir: &Path) -> Self {
        Self {
            binary: config.pi_bin.clone(),
            plan_extension: plan_mode::extension_path(data_dir),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            starting: std::sync::Mutex::new(HashMap::new()),
            idle_timeout: config.provider_keepalive(),
            background_hold: MAX_BACKGROUND_HOLD,
            #[cfg(test)]
            spawn_gate: None,
            models: CatalogCache::new(ProviderKind::Pi, PROFILE.discovery_cache_ttl),
            commands: CatalogCache::new(ProviderKind::Pi, PROFILE.discovery_cache_ttl),
        }
    }

    /// Maintenance restarts the resident process; refused while that would
    /// take background subagents along.
    async fn ensure_no_background(&self, conversation_id: &str) -> Result<(), AppError> {
        let sessions = self.sessions.lock().await;
        if sessions.get(conversation_id).is_some_and(|handle| {
            !handle.turns.is_closed() && handle.background.load(Ordering::Acquire)
        }) {
            return Err(AppError::Conflict(
                "Pi background subagents are still running; wait for them to finish or stop the background run first".to_owned(),
            ));
        }
        Ok(())
    }

    async fn close_session(&self, conversation_id: &str, reason: &str) -> Option<String> {
        // Keep the handle in the map until shutdown completes so a new turn
        // cannot open a second process against the same native session file.
        let handle = loop {
            let mut spawned = {
                let sessions = self.sessions.lock().await;
                if let Some(handle) = sessions.get(conversation_id) {
                    break handle.clone();
                }
                let mut starting = self
                    .starting
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let pending = starting.get_mut(conversation_id)?;
                pending
                    .close_reason
                    .get_or_insert_with(|| reason.to_owned());
                pending.done.subscribe()
            };
            // The spawn inserts its handle (already told to stop) or fails;
            // either way the entry is dropped, which ends this wait.
            let _ = spawned.changed().await;
        };
        handle.shutdown.send_replace(Some(reason.to_owned()));
        handle.turns.closed().await;
        let mut sessions = self.sessions.lock().await;
        if sessions
            .get(conversation_id)
            .is_some_and(|current| current.runtime_id == handle.runtime_id)
        {
            sessions.remove(conversation_id);
        }
        Some(handle.runtime_id)
    }
    async fn open_existing(&self, context: &DriverContext) -> Result<JsonLineProcess, AppError> {
        let native = context
            .provider_state
            .native_session_id
            .as_deref()
            .ok_or_else(|| {
                AppError::Unsupported("Pi conversation has no native session".to_owned())
            })?;
        let mut spec = CommandSpec::new(&self.binary, &context.manifest.workspace);
        spec.args = vec![
            "--mode".to_owned(),
            "rpc".to_owned(),
            "--session".to_owned(),
            native.to_owned(),
            "--approve".to_owned(),
        ];
        JsonLineProcess::spawn(&spec).await
    }
}

#[async_trait]
impl ProviderDriver for PiDriver {
    fn supports_live_controls(&self) -> bool {
        true
    }
    fn supports_native_queue(&self) -> bool {
        true
    }

    async fn control(
        &self,
        conversation_id: &str,
        expected_turn_id: &str,
        request_id: &str,
        control: ProviderControl,
    ) -> Result<Value, AppError> {
        let handle = self
            .sessions
            .lock()
            .await
            .get(conversation_id)
            .cloned()
            .ok_or_else(|| {
                AppError::Conflict("Pi has no active session for this conversation".to_owned())
            })?;
        let (respond_to, response) = oneshot::channel();
        handle
            .controls
            .send(PendingProviderControl {
                expected_turn_id: expected_turn_id.to_owned(),
                request_id: request_id.to_owned(),
                control,
                respond_to,
            })
            .await
            .map_err(|_| AppError::Conflict("Pi session has closed".to_owned()))?;
        tokio::time::timeout(super::process::control_timeout()? * 4, response).await
            .map_err(|_| AppError::ProviderUnavailable("Pi live control timed out; inspect the effective configuration before retrying".to_owned()))?
            .map_err(|_| AppError::ProviderUnavailable("Pi closed before acknowledging the live control".to_owned()))?
    }

    async fn shutdown_session(&self, conversation_id: &str) {
        self.close_session(conversation_id, "session_closed").await;
    }

    async fn shutdown_session_with_reason(&self, conversation_id: &str, reason: &str) {
        self.close_session(conversation_id, reason).await;
    }

    async fn idle_session_ids(&self) -> Vec<String> {
        self.sessions
            .lock()
            .await
            .iter()
            .filter(|(_, handle)| {
                !handle.turns.is_closed()
                    && !handle.stopping.load(Ordering::Acquire)
                    && !handle.background.load(Ordering::Acquire)
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn supports_runtime_stop(&self) -> bool {
        true
    }

    fn supports_extension_ui(&self) -> bool {
        true
    }

    async fn stop_runtime(&self, conversation_id: &str) -> Result<Value, AppError> {
        let runtime_id = self.close_session(conversation_id, "user_closed").await;
        Ok(
            json!({"provider":"pi","conversationId":conversation_id,"runtimeId":runtime_id,"status":"stopped","reason":"user_closed"}),
        )
    }

    async fn session_commands(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ProviderSessionCommands>, AppError> {
        let handle = self.sessions.lock().await.get(conversation_id).cloned();
        let Some(handle) = handle.filter(|handle| !handle.turns.is_closed()) else {
            return Ok(None);
        };
        if handle.shutdown.borrow().is_some() {
            return Err(AppError::Conflict("Pi runtime is closing".to_owned()));
        }
        let (response, receiver) = oneshot::channel();
        handle
            .requests
            .send(PiSessionRequest {
                id: format!("commands-{}", uuid::Uuid::new_v4().simple()),
                response,
            })
            .await
            .map_err(|_| {
                AppError::Conflict("Pi runtime closed before command discovery".to_owned())
            })?;
        let commands = receiver.await.map_err(|_| {
            AppError::ProviderUnavailable("Pi runtime closed during command discovery".to_owned())
        })??;
        Ok(Some(ProviderSessionCommands {
            commands,
            runtime_id: handle.runtime_id,
        }))
    }

    async fn shutdown(&self) {
        let spawning: Vec<_> = {
            let _sessions = self.sessions.lock().await;
            self.starting
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .values_mut()
                .map(|pending| {
                    pending
                        .close_reason
                        .get_or_insert_with(|| "daemon_shutdown".to_owned());
                    pending.done.subscribe()
                })
                .collect()
        };
        for mut spawned in spawning {
            let _ = spawned.changed().await;
        }
        let sessions = std::mem::take(&mut *self.sessions.lock().await);
        for handle in sessions.values() {
            handle
                .shutdown
                .send_replace(Some("daemon_shutdown".to_owned()));
        }
        for handle in sessions.values() {
            handle.turns.closed().await;
        }
    }

    fn supports_native_compact(&self) -> bool {
        true
    }

    /// `--no-session` keeps the session file off the disk; what extensions
    /// still persist goes to the conversation's private folder.
    fn private_conversations(&self) -> Option<super::types::PrivateConversations> {
        Some(super::types::PrivateConversations::Native)
    }

    fn supports_compact_instructions(&self) -> bool {
        true
    }

    async fn compact_session(
        &self,
        context: DriverContext,
        instructions: Option<String>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(), AppError> {
        self.ensure_no_background(&context.manifest.id).await?;
        self.close_session(&context.manifest.id, "maintenance_compact")
            .await;
        let mut process = self.open_existing(&context).await?;
        let result = async {
            let mut rpc = PiRpc::new(&mut process, None, cancel.clone());
            rpc.process.send(&json!({"id":"state","type":"get_state"})).await?;
            let state = rpc.wait_response("state").await?;
            verify_pi_session(&state, context.provider_state.native_session_id.as_deref())?;
            let mut compact = json!({"id":"compact","type":"compact"});
            if let Some(instructions) = instructions {
                compact["customInstructions"] = json!(instructions);
            }
            rpc.process.send(&compact).await?;
            tokio::select! {
                response = rpc.wait_response_for("compact", super::process::compact_timeout()?) => { response?; Ok(()) },
                _ = cancel.changed() => Err(AppError::TurnCancelled),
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
        self.fork_before(context, None).await
    }

    fn supports_fork_at(&self) -> bool {
        true
    }

    /// Pi forks from a user message, keeping what came before it: through a
    /// reply is just before the next turn's prompt, or a clone for the latest.
    async fn fork_session_at(
        &self,
        context: DriverContext,
        point: &super::types::ForkPoint,
    ) -> Result<crate::conversation::ProviderState, AppError> {
        self.fork_before(context, point.next.as_deref()).await
    }

    fn descriptor(&self) -> ProviderDescriptor {
        let available = executable_available(&self.binary);
        ProviderDescriptor {
            id: ProviderKind::Pi,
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
                "--mode".to_owned(),
                "rpc".to_owned(),
                "--no-session".to_owned(),
                "--approve".to_owned(),
            ];
            let mut process = JsonLineProcess::spawn(&spec).await?;
            process
                .send(&json!({"id":"models","type":"get_available_models"}))
                .await?;
            let response = loop {
                let Some(value) = process.read().await? else {
                    return Err(AppError::ProviderUnavailable(
                        "Pi RPC process closed stdout".to_owned(),
                    ));
                };
                if value.get("id").and_then(Value::as_str) == Some("models") {
                    break value;
                }
            };
            if response.get("success").and_then(Value::as_bool) != Some(true) {
                process.terminate().await;
                return Err(pi_response_error(&response, "get_available_models"));
            }
            process
                .send(&json!({"id":"state","type":"get_state"}))
                .await?;
            let state = loop {
                let Some(value) = process.read().await? else {
                    return Err(AppError::ProviderUnavailable(
                        "Pi RPC process closed stdout".to_owned(),
                    ));
                };
                if value.get("id").and_then(Value::as_str) == Some("state") {
                    break value;
                }
            };
            process.terminate().await;
            if state.get("success").and_then(Value::as_bool) != Some(true) {
                return Err(pi_response_error(&state, "get_state"));
            }
            Ok(parse_pi_models(&response, &state))
        };
        self.models.fetch(&self.binary, workspace, fetch).await
    }

    async fn discover_commands(
        &self,
        workspace: &Path,
    ) -> Result<Vec<ProviderCommandDescriptor>, AppError> {
        let fetch = async {
            let mut spec = CommandSpec::new(&self.binary, workspace);
            spec.args = vec![
                "--mode".to_owned(),
                "rpc".to_owned(),
                "--no-session".to_owned(),
                "--approve".to_owned(),
            ];
            let mut process = JsonLineProcess::spawn(&spec).await?;
            let response = {
                let (_cancel, receiver) = watch::channel(false);
                let mut rpc = PiRpc::new(&mut process, None, receiver);
                rpc.process
                    .send(&json!({"id":"commands","type":"get_commands"}))
                    .await?;
                rpc.wait_response("commands").await?
            };
            process.terminate().await;
            pi_commands(&response).await
        };
        self.commands.fetch(&self.binary, workspace, fetch).await
    }

    /// Spawns the conversation's runtime when it has none. Its
    /// `provider.runtime` `ready` event waits for the first turn.
    async fn prewarm(
        &self,
        context: DriverContext,
        settings: DriverPrompt,
        sink: DriverEventSink,
    ) -> Result<ProviderPrewarm, AppError> {
        let spec = self.launch(&context, &settings)?;
        let conversation_id = context.manifest.id.clone();
        {
            let mut sessions = self.sessions.lock().await;
            sessions.retain(|_, handle| !handle.turns.is_closed());
            let mut starting = self
                .starting
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if sessions.contains_key(&conversation_id) || starting.contains_key(&conversation_id) {
                return Ok(ProviderPrewarm::AlreadyWarm);
            }
            if sessions.len() + starting.len() >= MAX_PI_SESSIONS {
                return Ok(ProviderPrewarm::Limit);
            }
            starting.insert(conversation_id.clone(), PendingStart::new());
        }
        let _reservation = StartingReservation {
            starting: &self.starting,
            conversation_id: &conversation_id,
        };
        let pinned = context.manifest.ephemeral;
        let context_lost = super::types::private_context_lost(&context);
        self.start_runtime(&conversation_id, &spec, &sink, context.agent_mcp, pinned)
            .await?;
        if context_lost {
            // Held by the muted sink until the next turn takes it over.
            super::types::journal_context_lost(&sink, ProviderKind::Pi).await;
        }
        Ok(ProviderPrewarm::Warmed)
    }

    async fn run_turn(
        &self,
        context: DriverContext,
        prompt: DriverPrompt,
        sink: DriverEventSink,
        cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError> {
        let spec = self.launch(&context, &prompt)?;

        let conversation_id = context.manifest.id.clone();
        // A provider-initiated turn takes over a run of the live process;
        // without one there is nothing to take over.
        let adopt = context.handles.adopt.is_some();
        let mut context = context;
        let mut prompt = prompt;
        let mut spawned = false;
        let mut retried = false;
        loop {
            enum Slot {
                Running(PiSessionHandle),
                Stopping(PiSessionHandle),
                Spawn,
            }
            let slot = {
                let mut sessions = self.sessions.lock().await;
                sessions.retain(|_, handle| !handle.turns.is_closed());
                if let Some(handle) = sessions.get(&conversation_id) {
                    if adopt
                        && (handle.shutdown.borrow().is_some()
                            || handle.stopping.load(Ordering::Acquire))
                    {
                        return Ok(nothing_to_adopt(pi_native_session(&context)));
                    }
                    if handle.shutdown.borrow().is_some() {
                        return Err(pi_closing_error());
                    }
                    if handle.stopping.load(Ordering::Acquire) {
                        Slot::Stopping(handle.clone())
                    } else {
                        Slot::Running(handle.clone())
                    }
                } else if adopt {
                    return Ok(nothing_to_adopt(pi_native_session(&context)));
                } else {
                    let mut starting = self
                        .starting
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if starting.contains_key(&conversation_id) {
                        return Err(AppError::Conflict(
                            "Pi runtime is starting; retry after it is ready".to_owned(),
                        ));
                    }
                    if sessions.len() + starting.len() >= MAX_PI_SESSIONS {
                        return Err(AppError::Conflict(format!("Pi has reached its limit of {MAX_PI_SESSIONS} live sessions; close an idle conversation first")));
                    }
                    starting.insert(conversation_id.clone(), PendingStart::new());
                    Slot::Spawn
                }
            };
            let handle = match slot {
                // Restarting would lose its background subagents (and an
                // adopted run belongs to this process): the new set of TodeX
                // MCP servers waits for the next restart.
                Slot::Running(handle)
                    if handle.agent_mcp != context.agent_mcp
                        && !adopt
                        && !handle.background.load(Ordering::Acquire) =>
                {
                    // The set of enabled TodeX MCP servers changed since this
                    // resident process was spawned (for example an SSH host
                    // was granted agent access after prewarm). Close it so the
                    // next iteration spawns with the updated `-e` / env.
                    self.close_session(&conversation_id, "mcp_changed").await;
                    continue;
                }
                Slot::Running(handle)
                    if handle.config_revision.is_some_and(|rev| {
                        rev != crate::agent_providers::config_revision_for(ProviderKind::Pi)
                    }) && !adopt
                        && !handle.background.load(Ordering::Acquire) =>
                {
                    // Managed provider/account config changed since this
                    // resident process was spawned; reopen it so new models
                    // and credentials take effect on the next turn.
                    self.close_session(&conversation_id, "config_changed").await;
                    continue;
                }
                Slot::Running(handle) => handle,
                Slot::Stopping(handle) => {
                    // The worker stopped on its own (usually idle). Wait for
                    // its process to exit so the session file is never shared,
                    // then reopen; the closed handle is pruned above.
                    tokio::time::timeout(PI_STOP_WAIT, handle.turns.closed())
                        .await
                        .map_err(|_| pi_closing_error())?;
                    continue;
                }
                Slot::Spawn => {
                    // Spawning takes a while; other conversations keep using
                    // the sessions map meanwhile. The reservation is released
                    // on every exit, including cancellation.
                    let _reservation = StartingReservation {
                        starting: &self.starting,
                        conversation_id: &conversation_id,
                    };
                    // A second launch within the same turn means the new
                    // process died immediately.
                    if std::mem::replace(&mut spawned, true) {
                        return Err(pi_closing_error());
                    }
                    #[cfg(test)]
                    if let Some(gate) = &self.spawn_gate {
                        let _ = gate.acquire().await;
                    }
                    let handle = self
                        .start_runtime(
                            &conversation_id,
                            &spec,
                            &sink,
                            context.agent_mcp.clone(),
                            context.manifest.ephemeral,
                        )
                        .await?;
                    if super::types::private_context_lost(&context) {
                        super::types::journal_context_lost(&sink, ProviderKind::Pi).await;
                    }
                    handle
                }
            };
            let (result, response) = oneshot::channel();
            handle
                .turns
                .send(PiTurnRequest {
                    context,
                    prompt,
                    cancel: cancel.clone(),
                    sink: Some(sink.clone()),
                    result,
                })
                .await
                .map_err(|_| {
                    AppError::ProviderUnavailable(
                        "Pi session closed before accepting the turn".to_owned(),
                    )
                })?;
            match response.await {
                Ok(PiTurnReply::Finished(result)) => return result,
                Ok(PiTurnReply::NotStarted { turn, retry }) => {
                    // The turn raced the worker's own stop and never reached
                    // Pi, so reopening the session once cannot repeat it.
                    if !retry || retried {
                        return Err(pi_closing_error());
                    }
                    retried = true;
                    (context, prompt) = *turn;
                }
                Err(_) => {
                    return Err(AppError::ProviderUnavailable(
                        "Pi session worker stopped".to_owned(),
                    ))
                }
            }
        }
    }
}

/// The JSON length of `value`, counted without building the string.
fn serialized_len(value: &Value) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    // Writing a Value to an infallible sink cannot fail.
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

async fn pi_commands(response: &Value) -> Result<Vec<ProviderCommandDescriptor>, AppError> {
    let items = response
        .pointer("/data/commands")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AppError::ProviderUnavailable("Pi returned an invalid command catalog".to_owned())
        })?;
    let mut commands = Vec::new();
    for item in items {
        let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .map(|name| name.trim().trim_start_matches('/'))
            .filter(|name| !name.is_empty() && *name != plan_mode::COMMAND)
        else {
            continue;
        };
        let mut command = ProviderCommandDescriptor {
            name: name.to_owned(),
            description: item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            source: item
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("extension")
                .to_owned(),
            source_info: item.get("sourceInfo").cloned(),
            invocation: "prompt".to_owned(),
            argument_hint: None,
            package_name: None,
            package_version: None,
        };
        if let Some(info) = command.source_info.as_ref() {
            if let Some(path) = info
                .get("path")
                .and_then(Value::as_str)
                .map(Path::new)
                .filter(|path| path.is_absolute())
            {
                // SourceInfo identifies the actual installed resource. A pinned
                // npm spec is not proof of the installed version, so read only
                // a nearby package manifest and never infer it from the name.
                let Ok(path) = tokio::fs::canonicalize(path).await else {
                    commands.push(command);
                    continue;
                };
                for parent in path.ancestors().skip(1).take(10) {
                    let manifest = parent.join("package.json");
                    let Ok(metadata) = tokio::fs::metadata(&manifest).await else {
                        continue;
                    };
                    if !metadata.is_file() || metadata.len() > 1024 * 1024 {
                        continue;
                    }
                    let Ok(bytes) = tokio::fs::read(&manifest).await else {
                        continue;
                    };
                    let Ok(package) = serde_json::from_slice::<Value>(&bytes) else {
                        continue;
                    };
                    let name = package
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty() && value.len() <= 214);
                    let version = package
                        .get("version")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty() && value.len() <= 128);
                    if let (Some(name), Some(version)) = (name, version) {
                        let expected_name = info
                            .get("source")
                            .and_then(Value::as_str)
                            .and_then(|source| source.strip_prefix("npm:"))
                            .map(|spec| {
                                spec.rsplit_once('@')
                                    .filter(|(name, _)| !name.is_empty())
                                    .map_or(spec, |(name, _)| name)
                            });
                        let declared_resource =
                            pi_package_declares_resource(&package, parent, &path).await;
                        let package_source =
                            info.get("origin").and_then(Value::as_str) == Some("package");
                        if (package_source || declared_resource)
                            && expected_name.is_none_or(|expected| expected == name)
                        {
                            command.package_name = Some(name.to_owned());
                            command.package_version = Some(version.to_owned());
                        }
                    }
                    // The nearest package is the only evidence; an ancestor
                    // application manifest must not masquerade as this plugin.
                    break;
                }
            }
        }
        commands.push(command);
    }
    Ok(commands)
}

async fn pi_package_declares_resource(package: &Value, package_root: &Path, source: &Path) -> bool {
    // Explicit -e resources are reported as top-level even when they belong to
    // an installed package. Verify the manifest's entry instead of its origin.
    for kind in ["extensions", "skills", "prompts"] {
        for entry in package
            .get("pi")
            .and_then(|pi| pi.get(kind))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if let Ok(resource) = tokio::fs::canonicalize(package_root.join(entry)).await {
                if source == resource || (resource.is_dir() && source.starts_with(resource)) {
                    return true;
                }
            }
        }
    }
    false
}

/// Launch settings of the last prompted turn and how to open a turn for a
/// run Pi starts on its own, as [`ProviderWork`] needs them.
type PiProviderWork = (ProviderWorkHandle, DriverPrompt);

/// A run Pi started on its own between turns, offered to the supervisor.
struct AwaitedRun {
    adoption: String,
    deadline: tokio::time::Instant,
    /// Its `agent_start`, replayed into the turn that takes it over.
    start: Value,
    /// Settled background runs it reports on.
    tasks: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
async fn pi_session_worker(
    mut process: JsonLineProcess,
    mut session_sink: DriverEventSink,
    mut turns: mpsc::Receiver<PiTurnRequest>,
    mut controls: mpsc::Receiver<PendingProviderControl>,
    mut requests: mpsc::Receiver<PiSessionRequest>,
    mut shutdown: watch::Receiver<Option<String>>,
    stopping: Arc<AtomicBool>,
    background: Arc<AtomicBool>,
    idle_timeout: Duration,
    background_hold: Duration,
) {
    let (_idle_cancel, idle_cancel) = watch::channel(false);
    let mut rpc = PiRpc::new(&mut process, Some(session_sink.clone()), idle_cancel);
    rpc.session_sink = Some(session_sink.clone());
    rpc.shutdown = Some(shutdown.clone());
    rpc.cancel = None;
    // A prewarmed runtime announces itself with its first turn's sink.
    let mut announced = !session_sink.is_muted();
    let ready = if announced {
        session_sink
            .emit(
                "provider.runtime",
                json!({"provider":"pi","status":"ready"}),
            )
            .await
            .map(drop)
    } else {
        Ok(())
    };
    let mut reason = "process_exited".to_owned();
    let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
    // Background subagents are held at most this long past the last turn.
    let mut hold_cap = tokio::time::Instant::now() + background_hold;
    let mut provider_work: Option<PiProviderWork> = None;
    let mut awaiting: Option<AwaitedRun> = None;
    // Pi runs on its own between turns and no turn took the run over.
    let mut own_run = false;
    if ready.is_ok() {
        loop {
            if let Some(requested) = shutdown.borrow().clone() {
                reason = requested;
                break;
            }
            let can_idle_stop = rpc.dialogs.is_empty() && rpc.session_dialogs.is_empty();
            let now = tokio::time::Instant::now();
            let held = own_run || rpc.subagents.running();
            let hold = if held {
                Some(hold_cap)
            } else {
                rpc.subagents
                    .report_due_until(REPORT_GRACE)
                    .map(|until| until.min(hold_cap))
            };
            background.store(held || awaiting.is_some(), Ordering::Release);
            let stop_at = match &awaiting {
                Some(run) => run.deadline,
                None => hold.map_or(idle_deadline, |until| until.max(idle_deadline)),
            };
            let wake_at = if held {
                stop_at.min(now + HOLD_RECHECK)
            } else {
                stop_at
            };
            // Biased: a requested shutdown wins, then a waiting turn, and the
            // idle deadline only when nothing else is ready.
            let turn = tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    reason = shutdown.borrow().clone().unwrap_or_else(|| "session_closed".to_owned());
                    break;
                }
                turn = turns.recv() => match turn { Some(turn) => turn, None => { reason = "session_closed".to_owned(); break; } },
                control = controls.recv() => {
                    if let Some(control) = control { let _ = control.respond_to.send(Err(AppError::Conflict("Pi turn is no longer active".to_owned()))); }
                    continue;
                }
                request = requests.recv() => {
                    idle_deadline = tokio::time::Instant::now() + idle_timeout;
                    if let Some(request) = request {
                        if let Err(error) = handle_pi_session_request(&mut rpc, request).await {
                            tracing::warn!(error = %error, "Pi session query lost synchronization");
                            reason = "protocol_error".to_owned();
                            break;
                        }
                    }
                    continue;
                }
                // A run offered to the supervisor stays unread until its turn
                // takes it over.
                frame = rpc.next_event(), if awaiting.is_none() => {
                    idle_deadline = tokio::time::Instant::now() + idle_timeout;
                    match frame {
                        Ok(frame) => {
                            match frame.get("type").and_then(Value::as_str) {
                                Some("agent_start") if !own_run => {
                                    if let Some(run) = offer_pi_run(&mut rpc, provider_work.as_ref(), &frame) {
                                        awaiting = Some(run);
                                        continue;
                                    }
                                    own_run = true;
                                }
                                Some("agent_settled") => own_run = false,
                                _ => {}
                            }
                            let settled = frame.get("type").and_then(Value::as_str) == Some("agent_settled");
                            let emitted = match emit_pi_idle_frame(&mut rpc, frame).await {
                                // The run reported; what still runs is awaited again.
                                Ok(()) if settled => emit_pi_background_pending(&mut rpc, &session_sink).await,
                                result => result,
                            };
                            if let Err(error) = emitted {
                                tracing::warn!(error = %error, "Pi background event failed");
                                reason = "protocol_error".to_owned();
                                break;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, "Pi resident process ended");
                            reason = shutdown.borrow().clone().unwrap_or_else(|| "process_exited".to_owned());
                            break;
                        }
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(wake_at), if can_idle_stop || awaiting.is_some() => {
                    if let Some(run) = awaiting.take_if(|run| run.deadline <= tokio::time::Instant::now()) {
                        // No turn took the run over: journal it without one.
                        tracing::warn!("no turn took over Pi's own run; journalling it between turns");
                        own_run = true;
                        if let Err(error) = emit_pi_idle_frame(&mut rpc, run.start).await {
                            tracing::warn!(error = %error, "Pi background event failed");
                            reason = "protocol_error".to_owned();
                            break;
                        }
                        continue;
                    }
                    if awaiting.is_some() || tokio::time::Instant::now() < stop_at {
                        continue;
                    }
                    reason = "idle_timeout".to_owned();
                    break;
                }
            };
            if let Err(error) = rpc.flush_streamed().await {
                tracing::warn!(error = %error, "failed to persist Pi background text");
            }
            if !announced {
                if let Some(sink) = &turn.sink {
                    let runtime_id = session_sink.runtime_id().unwrap_or_default().to_owned();
                    session_sink = sink.clone().for_runtime(runtime_id);
                    rpc.sink = Some(session_sink.clone());
                    rpc.session_sink = Some(session_sink.clone());
                    announced = true;
                    if let Err(error) = session_sink
                        .emit(
                            "provider.runtime",
                            json!({"provider":"pi","status":"ready"}),
                        )
                        .await
                    {
                        tracing::warn!(error = %error, "failed to persist Pi runtime start");
                    }
                }
            }
            let native = pi_native_session(&turn.context);
            let adopt = match (&turn.context.handles.adopt, &awaiting) {
                (Some(token), Some(run)) if *token == run.adoption => true,
                // The run it was opened for is gone (another turn read it,
                // or it was journalled without one): nothing to take over.
                (Some(_), _) => {
                    let _ = turn
                        .result
                        .send(PiTurnReply::Finished(Ok(nothing_to_adopt(native))));
                    continue;
                }
                (None, _) => false,
            };
            // The offered run is read by this turn: adopted, or followed by
            // this prompt.
            if let Some(run) = awaiting.take() {
                rpc.push_front_buffered(run.start);
            }
            if !adopt {
                rpc.subagents.begin_turn();
                // The settings a later provider-initiated turn reports.
                let settings = DriverPrompt {
                    text: String::new(),
                    content: Vec::new(),
                    skills: Vec::new(),
                    ..turn.prompt.clone()
                };
                provider_work = turn
                    .context
                    .handles
                    .provider_work
                    .clone()
                    .map(|handle| (handle, settings))
                    .or(provider_work.take());
            }
            let prompt = turn.prompt.clone();
            let sink = session_sink.clone().with_turn_id(prompt.turn_id.clone());
            rpc.begin_turn(sink.clone(), turn.cancel.clone());
            let mut queue = Vec::new();
            let mut result = tokio::select! {
                result = run_pi_turn(&mut rpc, turn.context, turn.prompt, &sink, &mut controls, &mut requests, &mut queue, adopt) => result,
                _ = shutdown.changed() => Err(AppError::TurnCancelled),
            };
            // Runs Pi starts later belong to the implementation, not the plan.
            if let (Some(after_plan), Some((_, settings))) =
                (rpc.plan_exit.take(), provider_work.as_mut())
            {
                plan_mode::leave_plan(settings, after_plan.as_ref());
            }
            // Text and tool progress streamed right before a cancel or failure
            // still belong to this turn.
            if let Err(error) = rpc.flush_streamed().await {
                tracing::error!(error = %error, "failed to persist Pi streamed text");
                if result.is_ok() {
                    result = Err(error);
                }
            }
            let requested_shutdown = shutdown.borrow().clone();
            if requested_shutdown.is_none() && matches!(result, Err(AppError::TurnCancelled)) {
                // Abort acknowledgement plus an idle state is the authority for
                // reusing this process. A transport failure never causes replay.
                rpc.cancel = None;
                rpc.close_dialogs().await;
                result = match wait_for_pi_abort(&mut rpc, &sink, &prompt, &mut queue).await {
                    Ok(state) => {
                        rpc.reusable = true;
                        Ok(DriverTurnResult {
                            native_session_id: state
                                .pointer("/data/sessionId")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned)
                                .or(Some(native)),
                            stop_reason: "aborted".to_owned(),
                            cancelled: true,
                        })
                    }
                    Err(error) => Err(error),
                };
            } else if requested_shutdown.is_none()
                && matches!(result, Err(AppError::InvalidRequest(_)))
                && !rpc.reusable
            {
                // An explicitly rejected command may be reused only after an
                // authoritative state response; uncertain exchanges still close.
                rpc.cancel = None;
                let response = async {
                    rpc.process
                        .send(&json!({"id":"rejected-state","type":"get_state"}))
                        .await?;
                    rpc.wait_response("rejected-state").await
                }
                .await;
                if let Ok(state) = response {
                    rpc.reusable = pi_is_idle(&state);
                }
            }
            // The turn's prompt is now the last user entry on Pi's branch:
            // its id is where a later fork from this reply restarts. Skipped
            // while background subagents may start Pi's own runs: that
            // exchange must not interleave with them.
            let quiet =
                !rpc.subagents.running() && rpc.subagents.report_due_until(REPORT_GRACE).is_none();
            if quiet
                && !adopt
                && shutdown.borrow().is_none()
                && result.as_ref().is_ok_and(|done| !done.cancelled)
            {
                if let Err(error) = record_pi_fork_point(&mut rpc, &sink).await {
                    tracing::warn!(error = %error, "could not record Pi's fork point for the turn");
                }
            }
            let requested_shutdown = shutdown.borrow().clone();
            let closing = requested_shutdown.is_some()
                || !rpc.reusable
                || matches!(
                    result,
                    Err(AppError::Io(_)
                        | AppError::Serialization(_)
                        | AppError::StreamClosed
                        | AppError::Anyhow(_))
                );
            // A foreground subagent whose call never returned (stopped, or
            // the process went) does not run on without its turn.
            for (kind, payload) in rpc.subagents.close_foreground() {
                if let Err(error) = sink.emit(kind, payload).await {
                    tracing::warn!(error = %error, "failed to persist Pi subagent closure");
                }
            }
            rpc.close_dialogs().await;
            if closing {
                reason = requested_shutdown.unwrap_or_else(|| "protocol_error".to_owned());
                if let Err(error) = pause_pi_queue(&sink, &mut queue).await {
                    tracing::error!(error = %error, "failed to persist Pi queue closure");
                }
            } else if result.is_ok() {
                // Before `turn.completed`: clients keep waiting on the
                // background runs the turn leaves behind.
                if let Err(error) = emit_pi_background_pending(&mut rpc, &sink).await {
                    tracing::warn!(error = %error, "failed to persist Pi background tasks");
                }
            }
            rpc.end_turn();
            own_run = false;
            let _ = turn.result.send(PiTurnReply::Finished(result));
            if closing {
                break;
            }
            idle_deadline = tokio::time::Instant::now() + idle_timeout;
            hold_cap = tokio::time::Instant::now() + background_hold;
        }
    } else {
        reason = "persistence_error".to_owned();
    }
    // From here on new turns wait for this worker to finish instead of
    // queueing behind a process that is about to be terminated.
    stopping.store(true, Ordering::Release);
    if let Err(error) = rpc.flush_streamed().await {
        tracing::warn!(error = %error, "failed to persist Pi background text");
    }
    rpc.close_all_dialogs().await;
    if let Err(error) = rpc.flush_pending_ui(true).await {
        tracing::warn!(error = %error, "failed to persist final Pi UI state");
    }
    // Background runs, and reports nobody took over, go with the process.
    let mut lost = rpc.subagents.lost_task_ids(REPORT_GRACE);
    if let Some(run) = awaiting.take() {
        lost.extend(run.tasks);
        lost.sort();
        lost.dedup();
    }
    rpc.process.terminate().await;
    // A prewarmed runtime that stops before its first turn never journalled
    // `ready`, so it has no closure to journal either.
    if announced {
        if let Err(error) = session_sink
            .emit(
                "provider.runtime",
                json!({"provider":"pi","status":"stopped","reason":reason}),
            )
            .await
        {
            tracing::warn!(error = %error, "failed to persist Pi runtime closure");
        }
    }
    if let Some((handle, _)) = provider_work.filter(|_| !lost.is_empty()) {
        let lost = handle.lost(LostWork {
            task_ids: lost,
            reason: pi_lost_reason(&reason),
        });
        if tokio::time::timeout(REPORT_LOST_TIMEOUT, lost)
            .await
            .is_err()
        {
            tracing::warn!("journalling Pi's lost background work timed out");
        }
    }
    turns.close();
    controls.close();
    requests.close();
    while let Ok(control) = controls.try_recv() {
        let _ = control
            .respond_to
            .send(Err(AppError::Conflict("Pi session closed".to_owned())));
    }
    while let Ok(request) = requests.try_recv() {
        let _ = request
            .response
            .send(Err(AppError::Conflict("Pi session closed".to_owned())));
    }
    // A turn queued before `stopping` was visible never reached Pi; hand it
    // back so the caller can reopen the session unless a stop was requested.
    let retry = shutdown.borrow().is_none();
    while let Ok(turn) = turns.try_recv() {
        let _ = turn.result.send(PiTurnReply::NotStarted {
            turn: Box::new((turn.context, turn.prompt)),
            retry,
        });
    }
}

/// Journals the id of the last user entry on Pi's branch (`get_fork_messages`)
/// as the turn's `nativeTurnId`.
async fn record_pi_fork_point(rpc: &mut PiRpc<'_>, sink: &DriverEventSink) -> Result<(), AppError> {
    rpc.process
        .send(&json!({"id":"fork-point","type":"get_fork_messages"}))
        .await?;
    let response = rpc
        .wait_response_for("fork-point", super::process::control_timeout()?)
        .await?;
    let Some(entry) = response
        .pointer("/data/messages")
        .and_then(Value::as_array)
        .and_then(|messages| messages.last())
        .and_then(|message| message.get("entryId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Ok(());
    };
    sink.emit(
        "provider.event",
        json!({"provider":"pi","providerMethod":"fork_point","nativeTurnId":entry}),
    )
    .await?;
    Ok(())
}

/// Offers a run Pi just started on its own (`start`, its `agent_start`) to
/// the supervisor as a provider-initiated turn; `None` when no turn can be
/// opened for it.
fn offer_pi_run(
    rpc: &mut PiRpc<'_>,
    provider_work: Option<&PiProviderWork>,
    start: &Value,
) -> Option<AwaitedRun> {
    let (handle, settings) = provider_work?;
    let adoption = uuid::Uuid::new_v4().simple().to_string();
    let trigger = rpc.subagents.take_trigger();
    let tasks = trigger
        .get("taskIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let work = ProviderWork {
        adoption: adoption.clone(),
        settings: settings.clone(),
        trigger,
    };
    let handle = handle.clone();
    tokio::spawn(async move {
        if let Err(error) = handle.start(work).await {
            tracing::warn!(%error, "could not open a turn for Pi's own run");
        }
    });
    Some(AwaitedRun {
        adoption,
        deadline: tokio::time::Instant::now() + ADOPT_TIMEOUT,
        start: start.clone(),
        tasks,
    })
}

/// Tells clients which background runs Pi still owes a report on.
async fn emit_pi_background_pending(
    rpc: &mut PiRpc<'_>,
    sink: &DriverEventSink,
) -> Result<(), AppError> {
    let tasks = rpc.subagents.background_tasks();
    if tasks.is_empty() {
        return Ok(());
    }
    let task_ids: Vec<Value> = tasks
        .iter()
        .filter_map(|task| task.get("taskId"))
        .cloned()
        .collect();
    sink.emit(
        "provider.event",
        json!({
            "provider": "pi",
            "providerMethod": "background_tasks_pending",
            "metadata": { "taskIds": task_ids, "tasks": tasks },
        }),
    )
    .await
    .map(drop)
}

/// The [`LostWork`] reason for a worker that stopped for `reason`.
fn pi_lost_reason(reason: &str) -> &'static str {
    match reason {
        "idle_timeout" => "expired",
        "mcp_changed" | "config_changed" => "settings_changed",
        "process_exited" | "protocol_error" | "persistence_error" => "process_ended",
        _ => "stopped",
    }
}

fn pi_native_session(context: &DriverContext) -> String {
    context
        .provider_state
        .native_session_id
        .clone()
        .unwrap_or_else(|| context.manifest.id.clone())
}

/// The result of a provider-initiated turn whose run was already gone.
fn nothing_to_adopt(session_id: String) -> DriverTurnResult {
    DriverTurnResult {
        native_session_id: Some(session_id),
        stop_reason: "no_work".to_owned(),
        cancelled: false,
    }
}

async fn handle_pi_session_request(
    rpc: &mut PiRpc<'_>,
    request: PiSessionRequest,
) -> Result<(), AppError> {
    if request.response.is_closed() {
        return Ok(());
    }
    let result = tokio::time::timeout(Duration::from_secs(8), async {
        rpc.process
            .send(&json!({"id":request.id,"type":"get_commands"}))
            .await?;
        let response = rpc.wait_response(&request.id).await?;
        pi_commands(&response).await
    })
    .await
    .unwrap_or_else(|_| {
        Err(AppError::ProviderUnavailable(
            "Pi command discovery timed out".to_owned(),
        ))
    });
    let uncertain = matches!(
        &result,
        Err(AppError::ProviderUnavailable(_)
            | AppError::Io(_)
            | AppError::StreamClosed
            | AppError::Anyhow(_))
    );
    let _ = request.response.send(result);
    if uncertain {
        Err(AppError::ProviderUnavailable(
            "Pi command discovery lost synchronization".to_owned(),
        ))
    } else {
        Ok(())
    }
}

fn parse_pi_models(response: &Value, state: &Value) -> Vec<super::types::ProviderModelDescriptor> {
    let default_model = state.pointer("/data/model").and_then(pi_model_id);
    let default_effort = state.pointer("/data/thinkingLevel").and_then(Value::as_str);
    response
        .pointer("/data/models")
        .or_else(|| response.get("data"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = pi_model_id(item)?;
            let is_default = default_model.as_deref() == Some(id.as_str())
                || item
                    .get("isDefault")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            let efforts = pi_supported_thinking_levels(item);
            Some(super::types::ProviderModelDescriptor {
                id,
                display_name: item
                    .get("name")
                    .or_else(|| item.get("displayName"))
                    .and_then(Value::as_str)
                    .unwrap_or("Pi model")
                    .to_owned(),
                description: item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                is_default,
                supported_reasoning_efforts: efforts.clone(),
                default_reasoning_effort: is_default
                    .then(|| {
                        default_effort.filter(|effort| efforts.iter().any(|item| item == effort))
                    })
                    .flatten()
                    .map(str::to_owned),
                context_window: item.get("contextWindow").and_then(Value::as_u64),
                image_input: Some(item.get("input").and_then(Value::as_array).is_some_and(
                    |inputs| inputs.iter().any(|input| input.as_str() == Some("image")),
                )),
                family: item
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|provider| !provider.is_empty())
                    .map(str::to_lowercase),
                pinned: None,
            })
        })
        .collect()
}

fn pi_model_id(item: &Value) -> Option<String> {
    let model_id = item
        .get("id")
        .or_else(|| item.get("modelId"))
        .and_then(Value::as_str)?;
    Some(
        item.get("provider")
            .and_then(Value::as_str)
            .map(|provider| format!("{provider}/{model_id}"))
            .unwrap_or_else(|| model_id.to_owned()),
    )
}

fn pi_supported_thinking_levels(item: &Value) -> Vec<String> {
    if item.get("reasoning").and_then(Value::as_bool) != Some(true) {
        return vec!["off".to_owned()];
    }
    let map = item.get("thinkingLevelMap").and_then(Value::as_object);
    ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
        .into_iter()
        .filter(|level| {
            let mapped = map.and_then(|values| values.get(*level));
            !mapped.is_some_and(Value::is_null)
                && (!matches!(*level, "xhigh" | "max") || mapped.is_some())
        })
        .map(str::to_owned)
        .collect()
}

/// Runs one turn: sends `prompt`, or with `adopt` takes over the run Pi
/// already started on its own (its frames wait in the buffer) without
/// sending anything.
#[allow(clippy::too_many_arguments)]
async fn run_pi_turn(
    rpc: &mut PiRpc<'_>,
    context: DriverContext,
    prompt: DriverPrompt,
    sink: &DriverEventSink,
    controls: &mut mpsc::Receiver<PendingProviderControl>,
    requests: &mut mpsc::Receiver<PiSessionRequest>,
    queue: &mut Vec<PiQueueItem>,
    adopt: bool,
) -> Result<DriverTurnResult, AppError> {
    let native_session_id = context
        .provider_state
        .native_session_id
        .clone()
        .unwrap_or_else(|| context.manifest.id.clone());
    let mode = context.handles.mode.clone();
    if let Some(after_plan) = &prompt.after_plan {
        validate_pi_config(
            Some(&after_plan.model),
            after_plan.reasoning_effort.as_deref(),
        )?;
    }
    if adopt {
        // Everything the adopted run says from here on is this turn's.
        rpc.activate_turn();
    }
    rpc.process
        .send(&json!({ "id": "state", "type": "get_state" }))
        .await?;
    let mut state = rpc.wait_response("state").await?;
    verify_pi_session(&state, context.provider_state.native_session_id.as_deref())?;
    rpc.reusable = true;
    // Pi is running on its own (an extension started the run, e.g. to
    // report finished background subagents): the prompt follows that run.
    let follows_run = !adopt
        && state.pointer("/data/isStreaming").and_then(Value::as_bool) == Some(true)
        && state.pointer("/data/isCompacting").and_then(Value::as_bool) != Some(true);
    if !adopt && !follows_run && !pi_is_idle(&state) {
        return Err(AppError::Conflict("A Pi extension is still working in this runtime; wait for it to finish before starting another turn".to_owned()));
    }
    // The running model and level stay: they cannot change mid-run.
    let requested_model = prompt.model.as_deref().filter(|_| !adopt && !follows_run);
    let requested_thinking = prompt
        .reasoning_effort
        .as_deref()
        .filter(|_| !adopt && !follows_run);
    validate_pi_config(requested_model, requested_thinking)?;
    // Only values the runtime does not report are sent. Even a fresh
    // process is checked: `--session` may restore the saved session's model
    // over the `--model` it was started with.
    let current_model = state.pointer("/data/model").and_then(pi_model_id);
    let set_model = requested_model.filter(|model| current_model.as_deref() != Some(*model));
    // A model switch may reset the level, so a requested level follows it.
    let set_thinking = requested_thinking.filter(|level| {
        set_model.is_some()
            || state.pointer("/data/thinkingLevel").and_then(Value::as_str) != Some(*level)
    });
    if set_model.is_some() || set_thinking.is_some() {
        rpc.reusable = false;
        pi_configure(rpc, "turn-config", set_model, set_thinking).await?;
        rpc.process
            .send(&json!({"id":"configured-state","type":"get_state"}))
            .await?;
        state = rpc.wait_response("configured-state").await?;
        rpc.reusable = true;
    }
    // An adopted run keeps the gate it started under.
    if !adopt {
        rpc.reusable = false;
        plan_mode::set_gate(rpc, prompt.work_mode.as_deref() == Some("plan")).await?;
        rpc.reusable = true;
    }
    sink.emit("turn.configuration", pi_configuration(&state, &prompt))
        .await?;
    // Clients drop the plan when a turn starts; unfinished tasks carry over.
    if rpc.tasks.has_open() {
        sink.emit("plan.updated", rpc.tasks.plan_payload()).await?;
    }

    let mut provider_state = context.provider_state;
    provider_state.native_session_id = Some(native_session_id.clone());
    provider_state.recoverable = true;
    provider_state.last_error = None;
    sink.save_provider_state(provider_state.clone()).await?;

    if adopt {
        rpc.reusable = false;
        return read_pi_turn(
            rpc,
            &prompt,
            mode.as_ref(),
            sink,
            controls,
            requests,
            queue,
            provider_state,
            None,
        )
        .await;
    }

    let mut request = json!({
        "id": prompt.turn_id,
        "type": "prompt",
        "message": prompt.text,
    });
    let images = prompt
        .content
        .iter()
        .filter_map(|content| match content {
            super::types::DriverPromptContent::Image { data, mime_type } => Some(json!({
                "type": "image",
                "data": data,
                "mimeType": mime_type,
            })),
            // The prompt text names them.
            super::types::DriverPromptContent::LocalImage { .. }
            | super::types::DriverPromptContent::File { .. } => None,
        })
        .collect::<Vec<_>>();
    if !images.is_empty() {
        request["images"] = Value::Array(images);
    }
    if follows_run {
        request["streamingBehavior"] = json!("followUp");
    }
    // State/configuration responses can be interleaved with background output.
    // These frames predate this prompt and must keep their session scope even
    // when the worker accepted the next turn before draining its idle buffer.
    while let Some(event) = rpc.pop_buffered() {
        emit_pi_idle_frame(rpc, event).await?;
    }
    rpc.reusable = false;
    rpc.activate_turn();
    rpc.process.send(&request).await?;
    let accepted = rpc
        .wait_prompt_acceptance(
            sink,
            &prompt.turn_id,
            super::process::control_timeout()?,
            super::process::compact_timeout()?,
        )
        .await?;
    if accepted.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(pi_response_error(&accepted, "prompt"));
    }

    // This is a barrier after the authoritative prompt acknowledgement, not idle polling.
    // Pi's normal prompt calls _runAgentPrompt -> agent.prompt -> runWithLifecycle
    // synchronously after preflightResult(true), setting isStreaming before stdin can
    // process this command. A handled extension/input command instead returns idle.
    rpc.process
        .send(&json!({"id":"accepted-state","type":"get_state"}))
        .await?;
    let accepted_state = rpc.wait_response("accepted-state").await?;
    let handled_without_run = pi_is_idle(&accepted_state)
        && !rpc.events.iter().any(|event| {
            matches!(
                event.get("type").and_then(Value::as_str),
                Some("agent_start" | "agent_end")
            )
        });
    read_pi_turn(
        rpc,
        &prompt,
        mode.as_ref(),
        sink,
        controls,
        requests,
        queue,
        provider_state,
        handled_without_run.then_some(accepted_state),
    )
    .await
}

/// Reads the turn's run until Pi settles. `handled` is the state after a
/// prompt an extension or input handler consumed without starting a run.
#[allow(clippy::too_many_arguments)]
async fn read_pi_turn(
    rpc: &mut PiRpc<'_>,
    prompt: &DriverPrompt,
    mode: Option<&TurnModeHandle>,
    sink: &DriverEventSink,
    controls: &mut mpsc::Receiver<PendingProviderControl>,
    requests: &mut mpsc::Receiver<PiSessionRequest>,
    queue: &mut Vec<PiQueueItem>,
    mut provider_state: crate::conversation::ProviderState,
    handled: Option<Value>,
) -> Result<DriverTurnResult, AppError> {
    // The settings in force: an approved plan moves them on to implementing.
    let mut settings = DriverPrompt {
        text: String::new(),
        content: Vec::new(),
        skills: Vec::new(),
        ..prompt.clone()
    };
    let mut stop_reason = "completed".to_owned();
    let mut terminal_error = None;
    let mut extension_error = None;
    let mut message_sequence = 0u64;
    let mut message_open = false;
    let mut active_message_id = format!("{}-message-1", prompt.turn_id);
    loop {
        if let Some(accepted_state) = handled.as_ref().filter(|_| rpc.events.is_empty()) {
            rpc.close_dialogs().await;
            save_pi_state(sink, &mut provider_state, accepted_state, &settings).await?;
            rpc.reusable = true;
            return pi_turn_result(
                provider_state.native_session_id.clone(),
                stop_reason.clone(),
                if matches!(stop_reason.as_str(), "stop" | "length" | "aborted") {
                    terminal_error
                } else {
                    terminal_error.or(extension_error)
                },
            );
        }
        let next = tokio::select! {
            biased;
            event = rpc.next_event() => event,
            control = controls.recv() => {
                // Controls emit queue/configuration events after streamed text.
                rpc.flush_pending_delta().await?;
                if let Some(control) = control {
                    if control.expected_turn_id != prompt.turn_id || control.respond_to.is_closed() || rpc.events.iter().any(|event| event.get("type").and_then(Value::as_str) == Some("agent_settled")) {
                        let _ = control.respond_to.send(Err(AppError::Conflict("Pi live control targets a stale turn".to_owned())));
                    } else {
                        let result = pi_control(rpc, &settings, sink, queue, &control.request_id, control.control).await;
                        let uncertain = matches!(&result, Err(AppError::ProviderUnavailable(_) | AppError::Io(_) | AppError::StreamClosed | AppError::Anyhow(_)));
                        let _ = control.respond_to.send(result);
                        if uncertain { return Err(AppError::ProviderUnavailable("Pi live control outcome is unknown; the resident process was closed".to_owned())); }
                    }
                }
                continue;
            }
            request = requests.recv() => {
                if let Some(request) = request { handle_pi_session_request(rpc, request).await?; }
                continue;
            }
        };
        let message = next?;
        if message.is_null() {
            continue;
        }
        match message.get("type").and_then(Value::as_str) {
            Some("agent_settled") => {
                rpc.close_dialogs().await;
                rpc.process
                    .send(&json!({"id":"settled-state","type":"get_state"}))
                    .await?;
                let state = rpc.wait_response("settled-state").await?;
                save_pi_state(sink, &mut provider_state, &state, &settings).await?;
                // Pi may already be on a run of its own (a background
                // subagent settled right after the turn and Pi started its
                // report): its `agent_start` is among the frames held for the
                // answer, and the worker loop takes that run over between
                // turns. Only a busy state nothing explains closes the runtime.
                rpc.reusable = pi_is_idle(&state) || pi_started_own_run(&state, &rpc.events);
                return pi_turn_result(
                    provider_state.native_session_id.clone(),
                    stop_reason.clone(),
                    if matches!(stop_reason.as_str(), "stop" | "length" | "aborted") {
                        terminal_error
                    } else {
                        terminal_error.or(extension_error)
                    },
                );
            }
            Some(plan_mode::DECISION_FRAME) => {
                plan_mode::apply_decision(rpc, &mut settings, sink, mode, &message).await?;
            }
            Some("queue_update") => {
                reconcile_pi_queue(&message, queue);
                emit_pi_queue(sink, queue).await?;
            }
            Some("message_start") => {
                if message.pointer("/message/role").and_then(Value::as_str) == Some("user") {
                    let text = pi_user_text(&message);
                    if let Some(item) = queue.iter_mut().find(|item| {
                        item.native_text == text
                            && matches!(item.status.as_str(), "queued" | "delivering")
                    }) {
                        item.status = "consumed".to_owned();
                        sink.emit("message.created", json!({"provider":"pi","turnId":prompt.turn_id,"role":"user","text":text,"clientRequestId":item.id})).await?;
                        emit_pi_queue(sink, queue).await?;
                    }
                }
                message_sequence = message_sequence.saturating_add(1);
                message_open = true;
                rpc.streamed_text_blocks.clear();
                active_message_id = pi_message_id(&message)
                    .unwrap_or_else(|| format!("{}-message-{message_sequence}", prompt.turn_id));
            }
            Some("extension_error") => {
                extension_error = Some(
                    message
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("Pi extension failed")
                        .to_owned(),
                );
                sink.emit(
                    "provider.event",
                    json!({"provider":"pi","providerMethod":"extension_error","metadata":message}),
                )
                .await?;
            }
            Some("compaction_start" | "compaction_end") => {
                emit_pi_compaction(sink, Some(&prompt.turn_id), &message).await?;
            }
            Some("message_end") => {
                if !message_open {
                    message_sequence = message_sequence.saturating_add(1);
                }
                message_open = false;
                let streamed = std::mem::take(&mut rpc.streamed_text_blocks);
                for (event_type, payload) in pi_completed_message_events(
                    &message,
                    &prompt.turn_id,
                    message_sequence,
                    &streamed,
                ) {
                    sink.emit(event_type, payload).await?;
                }
                let reason = message
                    .pointer("/message/stopReason")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if message.pointer("/message/role").and_then(Value::as_str) == Some("assistant")
                    && !reason.is_empty()
                {
                    stop_reason = reason.to_owned();
                    terminal_error = (reason == "error").then(|| {
                        message
                            .pointer("/message/errorMessage")
                            .and_then(Value::as_str)
                            .unwrap_or("Pi model request failed")
                            .to_owned()
                    });
                }
            }
            Some("message_update") => {
                let event = message.get("assistantMessageEvent").unwrap_or(&Value::Null);
                let delta = slim_pi_stream_event(event);
                let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                // Argument fragments carry no tool call id on the wire; they
                // would surface as an orphan card next to the execution events.
                // A start frame without an id cannot merge either, so the
                // toolcall_end frame gets to introduce the card instead.
                if delta_type == "toolcall_delta"
                    || (delta_type == "toolcall_start"
                        && delta.get("id").and_then(Value::as_str).is_none())
                {
                    continue;
                }
                let (event_type, category) = if delta_type.starts_with("thinking_") {
                    ("thought.delta", "reasoning")
                } else if delta_type.starts_with("toolcall_") {
                    ("tool.updated", "tool")
                } else {
                    ("message.delta", "assistant_progress")
                };
                let phase = if delta_type.ends_with("_start") {
                    "started"
                } else if delta_type.ends_with("_end") {
                    "completed"
                } else {
                    "delta"
                };
                let content_index = delta.get("contentIndex").and_then(Value::as_u64);
                let block_id = pi_delta_block_id(event, &active_message_id, category);
                note_pi_text_block(&mut rpc.streamed_text_blocks, category, &block_id);
                // Streaming frames carry no final usage; `usage.updated` reports it.
                let mut payload = json!({
                    "provider": "pi",
                    "role": "assistant",
                    "delta": delta,
                    "block": {
                        "category": category,
                        "id": block_id,
                        "turnId": prompt.turn_id,
                        "phase": phase,
                        "contentIndex": content_index,
                    },
                });
                // `toolcall_start` only carries id/toolName; lift them so the
                // card shows the tool name instead of the raw delta envelope.
                if delta_type == "toolcall_start" {
                    payload["toolCallId"] = delta.get("id").cloned().unwrap_or(Value::Null);
                    payload["toolName"] = delta.get("toolName").cloned().unwrap_or(Value::Null);
                }
                if pi_frame_is_mergeable_delta(&message) {
                    rpc.queue_delta(sink, event_type, payload).await?;
                } else {
                    sink.emit(event_type, payload).await?;
                }
            }
            Some("tool_execution_start") => {
                cache_pi_tool_args(&mut rpc.tool_args, &message);
                let payload = pi_tool_payload(&message, &prompt.turn_id, "started", &rpc.tool_args);
                rpc.emit_tool(sink, "tool.started", payload).await?;
            }
            Some("tool_execution_update") => {
                cache_pi_tool_args(&mut rpc.tool_args, &message);
                let payload = pi_tool_payload(&message, &prompt.turn_id, "delta", &rpc.tool_args);
                rpc.queue_tool_update(sink, payload).await?;
            }
            Some("tool_execution_end") => {
                let payload =
                    pi_tool_payload(&message, &prompt.turn_id, "completed", &rpc.tool_args);
                if let Some(id) = message.get("toolCallId").and_then(Value::as_str) {
                    rpc.tool_args.remove(id);
                }
                rpc.finish_tool_updates(&payload).await?;
                rpc.emit_tool(sink, "tool.completed", payload).await?;
            }
            Some("response" | "agent_start" | "agent_end" | "turn_start" | "turn_end") => {}
            Some("entry_appended") if rpc.emit_subagent_record(sink, &message).await? => {}
            Some(event_type) => {
                sink.emit(
                    "provider.event",
                    json!({ "provider": "pi", "providerMethod": event_type, "metadata": message }),
                )
                .await?;
            }
            None => {}
        }
    }
}

#[derive(Clone, serde::Serialize)]
struct PiQueueItem {
    id: String,
    text: String,
    status: String,
    #[serde(skip)]
    native_text: String,
}

fn pi_user_text(message: &Value) -> String {
    message
        .pointer("/message/content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn reconcile_pi_queue(event: &Value, queue: &mut Vec<PiQueueItem>) {
    let Some(pending) = event.get("followUp").and_then(Value::as_array) else {
        return;
    };
    let mut pending = pending.iter().filter_map(Value::as_str).collect::<Vec<_>>();
    for item in queue
        .iter_mut()
        .filter(|item| matches!(item.status.as_str(), "queued" | "delivering"))
    {
        if let Some(index) = pending.iter().position(|text| *text == item.native_text) {
            pending.remove(index);
            item.status = "queued".to_owned();
        } else {
            item.status = "delivering".to_owned();
        }
    }
    for text in pending {
        queue.push(PiQueueItem {
            id: format!("pi-native-{}", uuid::Uuid::new_v4().simple()),
            text: text.to_owned(),
            native_text: text.to_owned(),
            status: "queued".to_owned(),
        });
    }
}

fn pi_added_native_text(
    events: &VecDeque<Value>,
    offset: usize,
    queue: &[PiQueueItem],
    text: &str,
) -> Result<String, AppError> {
    // Ordinary follow_up text is unchanged by Pi. Only slash templates/skills
    // need identity reconciliation with their expanded native content.
    if !text.starts_with('/') {
        return Ok(text.to_owned());
    }
    let mut previous = queue
        .iter()
        .filter(|item| item.status == "queued")
        .map(|item| item.native_text.clone())
        .collect::<Vec<_>>();
    let mut appended = Vec::new();
    for event in events.iter().skip(offset) {
        if event.get("type").and_then(Value::as_str) != Some("queue_update") {
            continue;
        }
        let Some(items) = event.get("followUp").and_then(Value::as_array) else {
            continue;
        };
        let current = items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if current.len() == previous.len() + 1 && current[..previous.len()] == previous {
            appended.push(current.last().unwrap().clone());
        }
        previous = current;
    }
    if appended.len() == 1 {
        return Ok(appended.remove(0));
    }
    Err(AppError::ProviderUnavailable("Pi accepted the queue input but its expanded identity is ambiguous; it will not be submitted again".to_owned()))
}

async fn pause_pi_queue(sink: &DriverEventSink, queue: &mut [PiQueueItem]) -> Result<(), AppError> {
    let mut unresolved = false;
    for item in queue
        .iter_mut()
        .filter(|item| matches!(item.status.as_str(), "queued" | "delivering"))
    {
        // Cancellation/error can race the native delivery notification. The
        // process is gone, but we cannot claim this input was never executed.
        item.status = "unknown".to_owned();
        unresolved = true;
    }
    if unresolved {
        sink.emit(
            "queue.updated",
            json!({"provider":"pi","items":queue,"paused":true}),
        )
        .await?;
        sink.emit("queue.paused", json!({"provider":"pi","reason":"native_session_closed","message":"The Pi process closed. Pending input delivery is unknown and will not be replayed automatically; inspect the conversation before submitting again."})).await?;
    }
    Ok(())
}

async fn emit_pi_queue(sink: &DriverEventSink, queue: &[PiQueueItem]) -> Result<(), AppError> {
    sink.emit("queue.updated", json!({"provider":"pi","items":queue}))
        .await?;
    Ok(())
}

async fn pi_configure(
    rpc: &mut PiRpc<'_>,
    id: &str,
    model: Option<&str>,
    thinking: Option<&str>,
) -> Result<(), AppError> {
    // Validate the entire request before applying either part.
    let model = validate_pi_config(model, thinking)?;
    if let Some((provider, model)) = model {
        let request_id = format!("{id}-model");
        rpc.process
            .send(&json!({"id":request_id,"type":"set_model","provider":provider,"modelId":model}))
            .await?;
        rpc.wait_response(&request_id).await?;
    }
    if let Some(level) = thinking {
        let request_id = format!("{id}-thinking");
        rpc.process
            .send(&json!({"id":request_id,"type":"set_thinking_level","level":level}))
            .await?;
        rpc.wait_response(&request_id).await?;
    }
    Ok(())
}

/// Checks a requested model (`provider/model`) and thinking level; returns
/// the model split into provider and id.
fn validate_pi_config<'a>(
    model: Option<&'a str>,
    thinking: Option<&str>,
) -> Result<Option<(&'a str, &'a str)>, AppError> {
    let model = model
        .map(|model| {
            model
                .split_once('/')
                .filter(|(provider, model)| !provider.is_empty() && !model.is_empty())
                .ok_or_else(|| {
                    AppError::InvalidRequest(
                        "Pi model must include its provider (provider/model)".to_owned(),
                    )
                })
        })
        .transpose()?;
    if thinking.is_some_and(|level| {
        !matches!(
            level,
            "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        )
    }) {
        return Err(AppError::InvalidRequest(
            "Unsupported Pi thinking level".to_owned(),
        ));
    }
    Ok(model)
}

/// Maps Pi `compaction_start`/`compaction_end` onto `compaction.*`; `turn_id`
/// is absent for compactions Pi runs while idle.
async fn emit_pi_compaction(
    sink: &DriverEventSink,
    turn_id: Option<&str>,
    message: &Value,
) -> Result<(), AppError> {
    let kind = if message["type"] == "compaction_start" {
        "compaction.started"
    } else if message["aborted"] == true {
        "compaction.cancelled"
    } else if message
        .get("errorMessage")
        .is_some_and(|error| error.is_string())
    {
        "compaction.failed"
    } else {
        "compaction.completed"
    };
    let mut payload = json!({"provider":"pi","source":"provider","reason":message.get("reason"),"result":message.get("result"),"error":message.get("errorMessage")});
    if let Some(turn_id) = turn_id {
        payload["turnId"] = json!(turn_id);
    }
    sink.emit(kind, payload).await?;
    Ok(())
}

async fn pi_control(
    rpc: &mut PiRpc<'_>,
    prompt: &DriverPrompt,
    sink: &DriverEventSink,
    queue: &mut Vec<PiQueueItem>,
    request_id: &str,
    control: ProviderControl,
) -> Result<Value, AppError> {
    match control {
        ProviderControl::Steer { text } => {
            rpc.process
                .send(&json!({"id":request_id,"type":"steer","message":text}))
                .await?;
            rpc.wait_response(request_id).await?;
            sink.emit("message.created", json!({"provider":"pi","turnId":prompt.turn_id,"role":"user","text":text,"clientRequestId":request_id})).await?;
            Ok(json!({"accepted":true,"effectiveAt":"next-model-request"}))
        }
        ProviderControl::Configure {
            model,
            reasoning_effort,
        } => {
            let result = pi_configure(
                rpc,
                request_id,
                model.as_deref(),
                reasoning_effort.as_deref(),
            )
            .await;
            let state_id = format!("{request_id}-state");
            rpc.process
                .send(&json!({"id":state_id,"type":"get_state"}))
                .await?;
            let state = rpc.wait_response(&state_id).await?;
            let mut requested = prompt.clone();
            requested.model = model;
            requested.reasoning_effort = reasoning_effort;
            let mut config = pi_configuration(&state, &requested);
            config["requestId"] = json!(request_id);
            config["effectiveAt"] = json!("next-model-request");
            sink.emit("turn.configuration", config.clone()).await?;
            result?;
            Ok(config)
        }
        ProviderControl::QueueAdd { item_id, text } => {
            if let Some(item) = queue.iter().find(|item| item.id == item_id) {
                if item.text != text {
                    return Err(AppError::Conflict(
                        "Queue item id already refers to different text".to_owned(),
                    ));
                }
                return Ok(json!({"provider":"pi","items":queue}));
            }
            if queue.len() >= 100 {
                return Err(AppError::Conflict(
                    "Pi turn queue is limited to 100 items".to_owned(),
                ));
            }
            let event_offset = rpc.events.len();
            rpc.process
                .send(&json!({"id":request_id,"type":"follow_up","message":text}))
                .await?;
            rpc.wait_response(request_id).await?;
            let native_text = pi_added_native_text(&rpc.events, event_offset, queue, &text)?;
            queue.push(PiQueueItem {
                id: item_id,
                text,
                native_text,
                status: "queued".to_owned(),
            });
            emit_pi_queue(sink, queue).await?;
            Ok(json!({"provider":"pi","items":queue}))
        }
        ProviderControl::QueueList => Ok(json!({"provider":"pi","items":queue})),
        ProviderControl::QueueClear => {
            rpc.process
                .send(&json!({"id":request_id,"type":"clear_queue"}))
                .await?;
            let response = rpc.wait_response(request_id).await?;
            let mut cleared = response
                .pointer("/data/followUp")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in queue
                .iter_mut()
                .filter(|item| matches!(item.status.as_str(), "queued" | "delivering"))
            {
                if let Some(index) = cleared
                    .iter()
                    .position(|text| text.as_str() == Some(item.native_text.as_str()))
                {
                    cleared.remove(index);
                    item.status = "cleared".to_owned();
                }
            }
            emit_pi_queue(sink, queue).await?;
            Ok(json!({"provider":"pi","items":queue,"cleared":response.get("data")}))
        }
        ProviderControl::QueueRemove { .. } => Err(AppError::Unsupported(
            "Pi cannot atomically remove one queued message; use clear pending inputs instead"
                .to_owned(),
        )),
    }
}

/// One reader owns stdout. Responses are correlated without discarding events;
/// extension dialogs wait independently so timeout/agent events continue to flow.
struct PiRpc<'a> {
    process: &'a mut JsonLineProcess,
    sink: Option<DriverEventSink>,
    session_sink: Option<DriverEventSink>,
    turn_sink: Option<DriverEventSink>,
    turn_active: bool,
    cancel: Option<watch::Receiver<bool>>,
    shutdown: Option<watch::Receiver<Option<String>>>,
    events: VecDeque<Value>,
    /// Serialized size of each buffered event, in `events` order.
    event_sizes: VecDeque<usize>,
    dialogs: JoinSet<Result<Value, AppError>>,
    session_dialogs: JoinSet<Result<Value, AppError>>,
    dialog_cancel: watch::Sender<bool>,
    session_dialog_cancel: watch::Sender<bool>,
    dialog_wait: Duration,
    buffered_bytes: usize,
    reusable: bool,
    custom_sequence: u64,
    idle_message_sequence: u64,
    ui_values: HashMap<String, Value>,
    ui_emitted_at: HashMap<String, tokio::time::Instant>,
    ui_pending: HashMap<String, (DriverEventSink, Value)>,
    /// `tool_execution_end` drops `args`; the last known arguments are kept so
    /// the completed card still shows what ran.
    tool_args: HashMap<String, Value>,
    /// Latest thinking/text fragment, held back so following fragments of the
    /// same block can be appended. Any other frame flushes it first.
    pending_delta: Option<PendingDelta<DriverEventSink>>,
    /// Newest throttled `tool.updated` per tool block id, and when that block
    /// last emitted one (see [`PI_TOOL_UPDATE_INTERVAL`]).
    tool_pending: HashMap<String, (DriverEventSink, Value)>,
    tool_emitted_at: HashMap<String, tokio::time::Instant>,
    /// Assistant-text blocks streamed for the open native message. Its final
    /// answer lists them in `block.supersedes` so clients drop the progress
    /// copy instead of showing the answer twice.
    streamed_text_blocks: Vec<String>,
    /// `@tintinweb/pi-subagents` runs, mapped onto `subagent.*` events.
    subagents: subagents::PiSubagents,
    /// `@tintinweb/pi-tasks` tasks, reported as `plan.updated`. They live as
    /// long as the runtime, across turns.
    tasks: super::plan::PiTasks,
    /// Whether the plan extension holds this runtime to read-only tools.
    plan_gate: bool,
    /// Set when the turn's plan was approved and Pi went on to implement it,
    /// with what it switched to.
    plan_exit: Option<Option<AfterPlan>>,
}

/// Clients append `delta.delta` per block, so a merged fragment renders
/// exactly like the sequence it replaces. Identity is the block alone.
fn pi_delta_fragment(payload: &Value) -> DeltaFragment {
    let identity: Vec<_> = ["/block/id", "/delta/type", "/delta/contentIndex"]
        .iter()
        .map(|pointer| payload.pointer(pointer))
        .collect();
    DeltaFragment::keyed(json!(identity).to_string(), PI_DELTA_TEXT)
}

/// Only fragments inside an open thinking/text block are merged.
fn pi_frame_is_mergeable_delta(message: &Value) -> bool {
    message.get("type").and_then(Value::as_str) == Some("message_update")
        && matches!(
            message
                .pointer("/assistantMessageEvent/type")
                .and_then(Value::as_str),
            Some("thinking_delta" | "text_delta")
        )
}

impl<'a> PiRpc<'a> {
    fn new(
        process: &'a mut JsonLineProcess,
        sink: Option<DriverEventSink>,
        cancel: watch::Receiver<bool>,
    ) -> Self {
        let (dialog_cancel, _) = watch::channel(false);
        let (session_dialog_cancel, _) = watch::channel(false);
        Self {
            process,
            sink,
            session_sink: None,
            turn_sink: None,
            turn_active: false,
            cancel: Some(cancel),
            shutdown: None,
            events: VecDeque::new(),
            event_sizes: VecDeque::new(),
            dialogs: JoinSet::new(),
            session_dialogs: JoinSet::new(),
            dialog_cancel,
            session_dialog_cancel,
            dialog_wait: Duration::ZERO,
            buffered_bytes: 0,
            reusable: false,
            custom_sequence: 0,
            idle_message_sequence: 0,
            ui_values: HashMap::new(),
            ui_emitted_at: HashMap::new(),
            ui_pending: HashMap::new(),
            tool_args: HashMap::new(),
            pending_delta: None,
            tool_pending: HashMap::new(),
            tool_emitted_at: HashMap::new(),
            streamed_text_blocks: Vec::new(),
            subagents: subagents::PiSubagents::default(),
            tasks: super::plan::PiTasks::default(),
            plan_gate: false,
            plan_exit: None,
        }
    }

    async fn queue_delta(
        &mut self,
        sink: &DriverEventSink,
        event_type: &'static str,
        mut payload: Value,
    ) -> Result<(), AppError> {
        let fragment = pi_delta_fragment(&payload);
        if let Some(pending) = self.pending_delta.as_mut() {
            match pending.try_append(event_type, &fragment, payload) {
                Ok(()) => return Ok(()),
                Err(unmerged) => payload = unmerged,
            }
        }
        self.flush_pending_delta().await?;
        self.pending_delta = Some(PendingDelta::new(
            sink.clone(),
            event_type,
            fragment,
            payload,
        ));
        Ok(())
    }

    async fn flush_pending_delta(&mut self) -> Result<(), AppError> {
        if let Some(pending) = self.pending_delta.take() {
            let (sink, event_type, payload) = pending.into_parts();
            sink.emit(event_type, payload).await?;
        }
        Ok(())
    }

    /// Everything held back for the journal: text first, then the newest
    /// progress of every running tool. Called before a turn ends.
    async fn flush_streamed(&mut self) -> Result<(), AppError> {
        self.flush_pending_delta().await?;
        self.flush_tool_updates(true).await
    }

    /// A `tool.*` event, followed by the `subagent.*` event it implies.
    async fn emit_tool(
        &mut self,
        sink: &DriverEventSink,
        kind: &'static str,
        payload: Value,
    ) -> Result<(), AppError> {
        let subagent = self.subagents.tool_event(kind, &payload);
        let tasks_changed = kind == "tool.completed" && self.tasks.apply(&payload);
        sink.emit(kind, payload).await?;
        if let Some((kind, payload)) = subagent {
            sink.emit(kind, payload).await?;
        }
        if tasks_changed {
            sink.emit("plan.updated", self.tasks.plan_payload()).await?;
        }
        Ok(())
    }

    /// Whether an `entry_appended` frame was a subagent session record; those
    /// become `subagent.*` events instead of a raw `provider.event`.
    async fn emit_subagent_record(
        &mut self,
        sink: &DriverEventSink,
        message: &Value,
    ) -> Result<bool, AppError> {
        let Some(events) = self.subagents.record_entry(message) else {
            return Ok(false);
        };
        for (kind, payload) in events {
            sink.emit(kind, payload).await?;
        }
        Ok(true)
    }

    /// `tool.updated` for an execution in progress; within
    /// [`PI_TOOL_UPDATE_INTERVAL`] of the block's previous one only the newest
    /// snapshot is kept, journalled by the read loop's timer or a flush.
    async fn queue_tool_update(
        &mut self,
        sink: &DriverEventSink,
        payload: Value,
    ) -> Result<(), AppError> {
        let Some(id) = payload.pointer("/block/id").and_then(Value::as_str) else {
            return self.emit_tool(sink, "tool.updated", payload).await;
        };
        let id = id.to_owned();
        let now = tokio::time::Instant::now();
        if self
            .tool_emitted_at
            .get(&id)
            .is_some_and(|at| now < *at + PI_TOOL_UPDATE_INTERVAL)
        {
            self.tool_pending.insert(id, (sink.clone(), payload));
            return Ok(());
        }
        self.tool_pending.remove(&id);
        self.emit_tool(sink, "tool.updated", payload).await?;
        self.tool_emitted_at.insert(id, now);
        Ok(())
    }

    /// Journals the held-back progress of the tool `completed` closes, so its
    /// last update still precedes `tool.completed`, and forgets the block.
    async fn finish_tool_updates(&mut self, completed: &Value) -> Result<(), AppError> {
        let Some(id) = completed.pointer("/block/id").and_then(Value::as_str) else {
            return Ok(());
        };
        self.tool_emitted_at.remove(id);
        if let Some((sink, payload)) = self.tool_pending.remove(id) {
            self.emit_tool(&sink, "tool.updated", payload).await?;
        }
        Ok(())
    }

    fn tool_flush_deadline(&self) -> Option<tokio::time::Instant> {
        self.tool_pending
            .keys()
            .filter_map(|id| self.tool_emitted_at.get(id))
            .min()
            .map(|at| *at + PI_TOOL_UPDATE_INTERVAL)
    }

    async fn flush_tool_updates(&mut self, force: bool) -> Result<(), AppError> {
        let now = tokio::time::Instant::now();
        let due: Vec<_> = self
            .tool_pending
            .keys()
            .filter(|id| {
                force
                    || self
                        .tool_emitted_at
                        .get(*id)
                        .is_none_or(|at| now >= *at + PI_TOOL_UPDATE_INTERVAL)
            })
            .cloned()
            .collect();
        if !due.is_empty() {
            self.flush_pending_delta().await?;
        }
        for id in due {
            if let Some((sink, payload)) = self.tool_pending.remove(&id) {
                self.emit_tool(&sink, "tool.updated", payload).await?;
                self.tool_emitted_at.insert(id, now);
            }
        }
        if force {
            // At a turn boundary; calls that never completed (a cancelled
            // turn) would otherwise stay tracked for the runtime's lifetime.
            self.tool_emitted_at.clear();
        }
        Ok(())
    }

    fn begin_turn(&mut self, sink: DriverEventSink, cancel: watch::Receiver<bool>) {
        self.turn_sink = Some(sink);
        self.cancel = Some(cancel);
        self.dialog_cancel = watch::channel(false).0;
        self.reusable = false;
    }

    fn activate_turn(&mut self) {
        self.turn_active = true;
        self.sink = self.turn_sink.clone();
    }

    fn end_turn(&mut self) {
        self.sink = self.session_sink.clone();
        self.turn_sink = None;
        self.turn_active = false;
        self.cancel = None;
    }

    async fn close_dialogs(&mut self) {
        self.dialog_cancel.send_replace(true);
        while let Some(result) = self.dialogs.join_next().await {
            if let Ok(Ok(answer)) = result {
                if !answer.is_null() {
                    let answer = plan_mode::settle_unread(answer);
                    let _ = self.process.send(&answer).await;
                }
            }
        }
    }

    async fn close_all_dialogs(&mut self) {
        self.close_dialogs().await;
        self.session_dialog_cancel.send_replace(true);
        while let Some(result) = self.session_dialogs.join_next().await {
            if let Ok(Ok(answer)) = result {
                if !answer.is_null() {
                    let answer = plan_mode::settle_unread(answer);
                    let _ = self.process.send(&answer).await;
                }
            }
        }
    }

    async fn flush_pending_ui(&mut self, force: bool) -> Result<(), AppError> {
        let now = tokio::time::Instant::now();
        let keys: Vec<_> = self
            .ui_pending
            .keys()
            .filter(|key| {
                force
                    || self
                        .ui_emitted_at
                        .get(*key)
                        .is_none_or(|last| now >= *last + PI_UI_UPDATE_INTERVAL)
            })
            .cloned()
            .collect();
        if !keys.is_empty() {
            self.flush_pending_delta().await?;
        }
        for key in keys {
            if let Some((sink, message)) = self.ui_pending.remove(&key) {
                sink.emit("extension.ui", message).await?;
                self.ui_emitted_at.insert(key, now);
            }
        }
        Ok(())
    }

    async fn read_frame(
        &mut self,
        mut deadline: Option<tokio::time::Instant>,
    ) -> Result<Value, AppError> {
        loop {
            if self.cancel.as_ref().is_some_and(|cancel| *cancel.borrow())
                || self
                    .shutdown
                    .as_ref()
                    .is_some_and(|shutdown| shutdown.borrow().is_some())
            {
                return Err(AppError::TurnCancelled);
            }
            let waiting_for_dialog = !self.dialogs.is_empty() || !self.session_dialogs.is_empty();
            let started = tokio::time::Instant::now();
            let read_deadline = deadline.filter(|_| !waiting_for_dialog);
            let ui_deadline = self
                .ui_pending
                .keys()
                .filter_map(|key| self.ui_emitted_at.get(key))
                .min()
                .map(|last| *last + PI_UI_UPDATE_INTERVAL);
            let delta_deadline = self.pending_delta.as_ref().map(PendingDelta::deadline);
            let tool_deadline = self.tool_flush_deadline();
            let message = tokio::select! {
                _ = async {
                    match tool_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.flush_tool_updates(false).await?;
                    continue;
                }
                _ = async {
                    match ui_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.flush_pending_ui(false).await?;
                    continue;
                }
                _ = async {
                    match delta_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.flush_pending_delta().await?;
                    continue;
                }
                value = async {
                    match read_deadline {
                        Some(deadline) => self.process.read_frame_until(deadline).await,
                        None => self.process.read_frame().await,
                    }
                } => match &self.sink {
                    Some(sink) => sink.provider_frame(value?).await?,
                    None => {
                        let private = self.process.is_private();
                        value?.map(|read| read.into_frame_logged(private))
                    }
                },
                _ = async {
                    match self.cancel.as_mut() {
                        Some(cancel) => { let _ = cancel.changed().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => return Err(AppError::TurnCancelled),
                _ = async {
                    match self.shutdown.as_mut() {
                        Some(shutdown) => { let _ = shutdown.changed().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => return Err(AppError::TurnCancelled),
                answer = self.dialogs.join_next(), if !self.dialogs.is_empty() => {
                    let answer = answer.expect("nonempty dialog task set").map_err(|error| AppError::ProviderUnavailable(format!("Pi input task failed: {error}")))??;
                    let decision = answer.get("type").and_then(Value::as_str) == Some(plan_mode::DECISION_FRAME);
                    if !answer.is_null() && !decision { self.process.send(&answer).await?; }
                    if waiting_for_dialog {
                        let elapsed = started.elapsed();
                        self.dialog_wait += elapsed;
                        deadline = deadline.map(|deadline| deadline + elapsed);
                    }
                    // The turn acts on a plan decision before Pi is answered.
                    if decision { return Ok(answer); }
                    continue;
                }
                answer = self.session_dialogs.join_next(), if !self.session_dialogs.is_empty() => {
                    let answer = answer.expect("nonempty session dialog task set").map_err(|error| AppError::ProviderUnavailable(format!("Pi input task failed: {error}")))??;
                    if !answer.is_null() { self.process.send(&answer).await?; }
                    if waiting_for_dialog {
                        let elapsed = started.elapsed();
                        self.dialog_wait += elapsed;
                        deadline = deadline.map(|deadline| deadline + elapsed);
                    }
                    continue;
                }
            };
            let Some(mut message) = message else {
                return Err(
                    provider_exit_error(self.process, "Pi RPC process closed stdout").await,
                );
            };
            if waiting_for_dialog {
                let elapsed = started.elapsed();
                self.dialog_wait += elapsed;
                deadline = deadline.map(|deadline| deadline + elapsed);
            }
            if !pi_frame_is_mergeable_delta(&message) {
                self.flush_pending_delta().await?;
            }
            if pi_is_custom_message(&message) {
                // Frames held while a control answer was awaited came first:
                // a custom message (a subagent's completion notice) joins them
                // instead of overtaking, e.g., the session record it follows.
                if !self.events.is_empty() {
                    self.buffer_before_response(message)?;
                } else {
                    self.consume_custom_message(&message).await?;
                }
                continue;
            }
            if message.get("type").and_then(Value::as_str) != Some("extension_ui_request") {
                return Ok(message);
            }
            let method = message
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if method == "setStatus"
                && message.get("statusKey").and_then(Value::as_str) == Some(subagents::STATUS_KEY)
            {
                self.subagents
                    .set_status(message.get("statusText").and_then(Value::as_str));
            }
            if plan_mode::is_review(&message) {
                match self.sink.as_ref().filter(|_| self.turn_active) {
                    Some(sink) => {
                        self.dialogs.spawn(plan_mode::review(
                            message,
                            sink.clone(),
                            self.cancel.clone(),
                            self.dialog_cancel.subscribe(),
                        ));
                    }
                    None => {
                        self.process
                            .send(&plan_mode::refuse_between_turns(&message))
                            .await?;
                    }
                }
            } else if matches!(method.as_str(), "select" | "confirm" | "input" | "editor") {
                if self.dialogs.len() + self.session_dialogs.len() >= 32 {
                    return Err(AppError::ProviderUnavailable(
                        "Pi exceeded the concurrent input dialog limit".to_owned(),
                    ));
                }
                if let Some(sink) = &self.sink {
                    if let Some(object) = message.as_object_mut() {
                        if let Some(runtime_id) = sink.runtime_id() {
                            object.insert("runtimeId".to_owned(), json!(runtime_id));
                        }
                        if let Some(scope) = sink.scope() {
                            object.insert("scope".to_owned(), json!(scope));
                        }
                    }
                    if self.turn_active {
                        self.dialogs.spawn(resolve_extension_ui(
                            message,
                            sink.clone(),
                            self.cancel.clone(),
                            self.dialog_cancel.subscribe(),
                        ));
                    } else {
                        self.session_dialogs.spawn(resolve_extension_ui(
                            message,
                            sink.clone(),
                            None,
                            self.session_dialog_cancel.subscribe(),
                        ));
                    }
                } else {
                    // Maintenance operations have no interactive sink. Cancel the request
                    // rather than hanging or approving an extension's action implicitly.
                    self.process.send(&json!({"type":"extension_ui_response","id":message.get("id"),"cancelled":true})).await?;
                }
            } else if let Some(sink) = &self.sink {
                if matches!(
                    method.as_str(),
                    "notify"
                        | "setStatus"
                        | "setWidget"
                        | "setTitle"
                        | "set_editor_text"
                        | "setEditorText"
                ) {
                    let key = match method.as_str() {
                        "setStatus" => message
                            .get("statusKey")
                            .and_then(Value::as_str)
                            .map(|key| format!("status:{key}")),
                        "setWidget" => message
                            .get("widgetKey")
                            .and_then(Value::as_str)
                            .map(|key| format!("widget:{key}")),
                        "setTitle" => Some("title".to_owned()),
                        _ => None,
                    };
                    if let Some(object) = message.as_object_mut() {
                        object.insert("provider".to_owned(), json!("pi"));
                    }
                    if let Some(key) = key {
                        let mut value = message.clone();
                        if let Some(object) = value.as_object_mut() {
                            object.remove("id");
                        }
                        if self.ui_values.get(&key) == Some(&value) {
                            continue;
                        }
                        if self.ui_values.len() < 512 || self.ui_values.contains_key(&key) {
                            self.ui_values.insert(key.clone(), value);
                            if self
                                .ui_emitted_at
                                .get(&key)
                                .is_some_and(|last| last.elapsed() < PI_UI_UPDATE_INTERVAL)
                            {
                                // Preserve only the latest value for each key, including
                                // explicit clears, while keeping notify/editor immediate.
                                self.ui_pending.insert(key, (sink.clone(), message));
                                continue;
                            }
                            self.ui_pending.remove(&key);
                            self.ui_emitted_at.insert(key, tokio::time::Instant::now());
                        }
                    }
                    sink.emit("extension.ui", message).await?;
                } else {
                    sink.emit("provider.event", json!({"provider":"pi","providerMethod":"extension_ui_request","metadata":message})).await?;
                }
            }
        }
    }

    async fn wait_response(&mut self, id: &str) -> Result<Value, AppError> {
        self.wait_response_for(id, super::process::control_timeout()?)
            .await
    }

    /// Waits for the acknowledgement of prompt `id`. Pi compacts before it
    /// starts the run and only then acknowledges, which on a slow model takes
    /// minutes: from `compaction_start` to `compaction_end` the wait is bounded
    /// by `compact` instead of `control`, and those events reach the client
    /// as they happen rather than after the acknowledgement.
    async fn wait_prompt_acceptance(
        &mut self,
        sink: &DriverEventSink,
        id: &str,
        control: Duration,
        compact: Duration,
    ) -> Result<Value, AppError> {
        let mut deadline = tokio::time::Instant::now() + control;
        let mut compacting = false;
        loop {
            let dialog_wait = self.dialog_wait;
            let message = match self.read_frame(Some(deadline)).await {
                Err(AppError::ProviderUnavailable(error))
                    if compacting && error == "provider control response timed out" =>
                {
                    return Err(AppError::ProviderUnavailable(
                        "Pi auto-compaction exceeded the compact timeout".to_owned(),
                    ))
                }
                result => result?,
            };
            deadline += self.dialog_wait - dialog_wait;
            match message.get("type").and_then(Value::as_str) {
                Some("compaction_start" | "compaction_end") => {
                    compacting = message["type"] == "compaction_start";
                    deadline =
                        tokio::time::Instant::now() + if compacting { compact } else { control };
                    emit_pi_compaction(sink, Some(id), &message).await?;
                    continue;
                }
                Some("response") if message.get("id").and_then(Value::as_str) == Some(id) => {
                    return match message.get("success").and_then(Value::as_bool) {
                        Some(true) => Ok(message),
                        Some(false) => Err(pi_response_error(&message, id)),
                        None => Err(AppError::ProviderUnavailable(
                            "Pi sent a control response without an outcome".to_owned(),
                        )),
                    };
                }
                _ => {}
            }
            self.buffer_before_response(message)?;
        }
    }

    async fn wait_response_for(&mut self, id: &str, timeout: Duration) -> Result<Value, AppError> {
        let mut deadline = tokio::time::Instant::now() + timeout;
        loop {
            let dialog_wait = self.dialog_wait;
            let message = self.read_frame(Some(deadline)).await?;
            deadline += self.dialog_wait - dialog_wait;
            if message.get("type").and_then(Value::as_str) == Some("response")
                && message.get("id").and_then(Value::as_str) == Some(id)
            {
                match message.get("success").and_then(Value::as_bool) {
                    Some(true) => return Ok(message),
                    Some(false) => return Err(pi_response_error(&message, id)),
                    None => {
                        return Err(AppError::ProviderUnavailable(
                            "Pi sent a control response without an outcome".to_owned(),
                        ))
                    }
                }
            }
            self.buffer_before_response(message)?;
        }
    }

    /// Holds `message` for later, bounding unexpected notifications while a
    /// provider withholds its response.
    fn buffer_before_response(&mut self, message: Value) -> Result<(), AppError> {
        let size = serialized_len(&message);
        self.buffered_bytes = self.buffered_bytes.saturating_add(size);
        if self.events.len() >= 1024 || self.buffered_bytes > 16 * 1024 * 1024 {
            return Err(AppError::ProviderUnavailable(
                "Pi exceeded the event buffer limit before its control response".to_owned(),
            ));
        }
        self.events.push_back(message);
        self.event_sizes.push_back(size);
        Ok(())
    }

    /// Puts `event` back to be read next.
    fn push_front_buffered(&mut self, event: Value) {
        let size = serialized_len(&event);
        self.buffered_bytes = self.buffered_bytes.saturating_add(size);
        self.events.push_front(event);
        self.event_sizes.push_front(size);
    }

    /// The oldest buffered event, releasing its share of the buffer budget.
    fn pop_buffered(&mut self) -> Option<Value> {
        let event = self.events.pop_front()?;
        let size = self.event_sizes.pop_front().unwrap_or(0);
        self.buffered_bytes = self.buffered_bytes.saturating_sub(size);
        Some(event)
    }

    async fn next_event(&mut self) -> Result<Value, AppError> {
        if self.cancel.as_ref().is_some_and(|cancel| *cancel.borrow()) {
            return Err(AppError::TurnCancelled);
        }
        while let Some(event) = self.pop_buffered() {
            if pi_is_custom_message(&event) {
                self.consume_custom_message(&event).await?;
                continue;
            }
            if !pi_frame_is_mergeable_delta(&event) {
                self.flush_pending_delta().await?;
            }
            return Ok(event);
        }
        self.read_frame(None).await
    }

    /// A custom-role message (an extension's message, a subagent's completion
    /// notice): `message_end` is journalled and settles the runs it reports;
    /// `message_start` carries nothing more.
    async fn consume_custom_message(&mut self, message: &Value) -> Result<(), AppError> {
        if message.get("type").and_then(Value::as_str) != Some("message_end") {
            return Ok(());
        }
        let Some(sink) = self.sink.clone() else {
            return Ok(());
        };
        self.custom_sequence = self.custom_sequence.saturating_add(1);
        let message_id = pi_message_id(message).unwrap_or_else(|| {
            format!(
                "{}-custom-{}",
                sink.runtime_id().unwrap_or("pi"),
                self.custom_sequence
            )
        });
        sink.emit(
            "extension.message",
            json!({"provider":"pi","messageId":message_id,"message":message.get("message")}),
        )
        .await?;
        for (kind, payload) in self.subagents.notification(message.get("message")) {
            sink.emit(kind, payload).await?;
        }
        Ok(())
    }
}

async fn resolve_extension_ui(
    request: Value,
    sink: DriverEventSink,
    mut parent_cancel: Option<watch::Receiver<bool>>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<Value, AppError> {
    let Some(id) = request.get("id").and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let (cancel_tx, mut cancel) = watch::channel(false);
    let decision = sink.request_permission(
        id.to_owned(),
        "extension_ui",
        request
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Pi requests input"),
        request.clone(),
        json!([
            {"id":"answer","kind":"answer","name":"Respond"},
            {"id":"reject_once","kind":"reject_once","name":"Cancel"}
        ]),
        &mut cancel,
    );
    tokio::pin!(decision);
    let timeout = request
        .get("timeout")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .unwrap_or(10 * 60 * 1000);
    let response = tokio::select! {
        result = &mut decision => match result {
            Ok(decision) => decision,
            Err(AppError::InvalidRequest(_)) => return Ok(json!({"type":"extension_ui_response","id":id,"cancelled":true})),
            Err(error) => return Err(error),
        },
        _ = tokio::time::sleep(Duration::from_millis(timeout)) => {
            cancel_tx.send_replace(true);
            let _ = decision.await;
            return Ok(if request.get("timeout").and_then(Value::as_u64).is_some_and(|value| value > 0) { Value::Null } else { json!({"type":"extension_ui_response","id":id,"cancelled":true}) });
        }
        _ = async {
            match parent_cancel.as_mut() {
                Some(parent_cancel) => { if !*parent_cancel.borrow() { let _ = parent_cancel.changed().await; } }
                None => std::future::pending::<()>().await,
            }
        } => {
            cancel_tx.send_replace(true);
            let _ = decision.await;
            return Ok(json!({"type":"extension_ui_response","id":id,"cancelled":true}));
        }
        _ = async { if !*shutdown.borrow() { let _ = shutdown.changed().await; } } => {
            cancel_tx.send_replace(true);
            let _ = decision.await;
            return Ok(json!({"type":"extension_ui_response","id":id,"cancelled":true}));
        }
    };
    Ok(match response.outcome {
        PermissionOutcome::RejectOnce
        | PermissionOutcome::RejectAlways
        | PermissionOutcome::AbortTurn => {
            json!({"type":"extension_ui_response","id":id,"cancelled":true})
        }
        _ if method == "confirm" => {
            json!({"type":"extension_ui_response","id":id,"confirmed":response.data.as_ref().and_then(|data| data.get("confirmed")).and_then(Value::as_bool).unwrap_or(false)})
        }
        _ => {
            json!({"type":"extension_ui_response","id":id,"value":response.data.as_ref().and_then(|data| data.get("value")).and_then(Value::as_str).unwrap_or_default()})
        }
    })
}

/// Whether Pi is busy only with a run it started itself after the turn
/// settled: streaming, not compacting, nothing queued, and that run's
/// `agent_start` among the frames read before `state` was answered.
fn pi_started_own_run(state: &Value, held: &VecDeque<Value>) -> bool {
    state.pointer("/data/isStreaming").and_then(Value::as_bool) == Some(true)
        && state.pointer("/data/isCompacting").and_then(Value::as_bool) == Some(false)
        && state
            .pointer("/data/pendingMessageCount")
            .and_then(Value::as_u64)
            == Some(0)
        && held
            .iter()
            .any(|frame| frame.get("type").and_then(Value::as_str) == Some("agent_start"))
}

fn pi_is_idle(state: &Value) -> bool {
    state.pointer("/data/isStreaming").and_then(Value::as_bool) == Some(false)
        && state.pointer("/data/isCompacting").and_then(Value::as_bool) == Some(false)
        && state
            .pointer("/data/pendingMessageCount")
            .and_then(Value::as_u64)
            == Some(0)
}

fn verify_pi_session(state: &Value, expected: Option<&str>) -> Result<(), AppError> {
    if let Some(expected) = expected {
        if state.pointer("/data/sessionId").and_then(Value::as_str) != Some(expected) {
            return Err(AppError::ProviderUnavailable(
                "Pi resumed a different session; refusing to continue without the original context"
                    .to_owned(),
            ));
        }
    }
    Ok(())
}

fn pi_configuration(state: &Value, prompt: &DriverPrompt) -> Value {
    json!({"provider":"pi","turnId":prompt.turn_id,
        "requested":{"model":prompt.model,"reasoningEffort":prompt.reasoning_effort},
        "effective":{"model":state.pointer("/data/model").and_then(pi_model_id),"reasoningEffort":state.pointer("/data/thinkingLevel"),"source":"provider-confirmed"}})
}

async fn save_pi_state(
    sink: &DriverEventSink,
    provider_state: &mut crate::conversation::ProviderState,
    state: &Value,
    prompt: &DriverPrompt,
) -> Result<(), AppError> {
    if let Some(id) = state
        .pointer("/data/sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        provider_state.native_session_id = Some(id.to_owned());
    }
    sink.save_provider_state(provider_state.clone()).await?;
    sink.emit("turn.configuration", pi_configuration(state, prompt))
        .await?;
    Ok(())
}

fn pi_turn_result(
    native_session_id: Option<String>,
    stop_reason: String,
    error: Option<String>,
) -> Result<DriverTurnResult, AppError> {
    if stop_reason == "error" || error.is_some() {
        return Err(AppError::ProviderUnavailable(
            error.unwrap_or_else(|| "Pi model request failed".to_owned()),
        ));
    }
    Ok(DriverTurnResult {
        native_session_id,
        cancelled: stop_reason == "aborted",
        stop_reason,
    })
}

async fn wait_for_pi_abort(
    rpc: &mut PiRpc<'_>,
    sink: &DriverEventSink,
    prompt: &DriverPrompt,
    queue: &mut [PiQueueItem],
) -> Result<Value, AppError> {
    tokio::time::timeout(super::process::cancel_timeout()?, async {
        rpc.process
            .send(&json!({"id":"abort","type":"abort"}))
            .await?;
        rpc.wait_response("abort").await?;
        rpc.process
            .send(&json!({"id":"abort-clear","type":"clear_queue"}))
            .await?;
        let cleared = rpc.wait_response("abort-clear").await?;
        let cleared_text = cleared.pointer("/data/followUp").and_then(Value::as_array);
        for item in queue
            .iter_mut()
            .filter(|item| matches!(item.status.as_str(), "queued" | "delivering"))
        {
            item.status = if cleared_text.is_some_and(|texts| {
                texts
                    .iter()
                    .any(|text| text.as_str() == Some(item.native_text.as_str()))
            }) {
                "cleared".to_owned()
            } else {
                "unknown".to_owned()
            };
        }
        if !queue.is_empty() {
            emit_pi_queue(sink, queue).await?;
        }
        rpc.process
            .send(&json!({"id":"abort-state","type":"get_state"}))
            .await?;
        let state = rpc.wait_response("abort-state").await?;
        if !pi_is_idle(&state) {
            return Err(AppError::ProviderUnavailable(
                "Pi did not confirm an idle state after abort".to_owned(),
            ));
        }
        sink.emit("turn.configuration", pi_configuration(&state, prompt))
            .await?;
        // Preserve output produced while aborting, but do not turn those frames
        // into a second execution or replay the cancelled input.
        while let Some(event) = rpc.pop_buffered() {
            emit_pi_idle_frame(rpc, event).await?;
        }
        Ok(state)
    })
    .await
    .map_err(|_| {
        AppError::ProviderUnavailable("Pi abort timed out; its runtime was closed".to_owned())
    })?
}

/// A `message_start` / `message_end` of a custom-role message (extension
/// output, subagent completion notices), handled by `consume_custom_message`.
fn pi_is_custom_message(message: &Value) -> bool {
    matches!(
        message.get("type").and_then(Value::as_str),
        Some("message_start" | "message_end")
    ) && message.pointer("/message/role").and_then(Value::as_str) == Some("custom")
}

/// Between user turns an extension may still emit messages, tool progress or
/// compaction events. They use the session sink, never a stale turn identifier.
async fn emit_pi_idle_frame(rpc: &mut PiRpc<'_>, message: Value) -> Result<(), AppError> {
    // A custom message held in the buffer behind earlier frames.
    if pi_is_custom_message(&message) {
        return rpc.consume_custom_message(&message).await;
    }
    let Some(sink) = rpc.sink.clone() else {
        return Ok(());
    };
    // Buffered frames bypass `next_event`, which otherwise orders the flush.
    if !pi_frame_is_mergeable_delta(&message) {
        rpc.flush_pending_delta().await?;
    }
    match message.get("type").and_then(Value::as_str) {
        Some("message_start") => {
            rpc.idle_message_sequence = rpc.idle_message_sequence.saturating_add(1);
            rpc.streamed_text_blocks.clear();
            if message.pointer("/message/role").and_then(Value::as_str) == Some("user") {
                sink.emit(
                    "message.created",
                    json!({"provider":"pi","role":"user","text":pi_user_text(&message)}),
                )
                .await?;
            }
        }
        Some("message_end") => {
            let identity = format!("{}-background", sink.runtime_id().unwrap_or("pi"));
            let streamed = std::mem::take(&mut rpc.streamed_text_blocks);
            for (kind, mut payload) in pi_completed_message_events(
                &message,
                &identity,
                rpc.idle_message_sequence,
                &streamed,
            ) {
                clear_pi_turn_identity(&mut payload);
                sink.emit(kind, payload).await?;
            }
        }
        Some("message_update") => {
            let event = message.get("assistantMessageEvent").unwrap_or(&Value::Null);
            let delta = slim_pi_stream_event(event);
            let kind = delta.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "toolcall_delta"
                || (kind == "toolcall_start" && delta.get("id").and_then(Value::as_str).is_none())
            {
                return Ok(());
            }
            let (event_type, category) = if kind.starts_with("thinking_") {
                ("thought.delta", "reasoning")
            } else if kind.starts_with("toolcall_") {
                ("tool.updated", "tool")
            } else {
                ("message.delta", "assistant_progress")
            };
            let phase = if kind.ends_with("_start") {
                "started"
            } else if kind.ends_with("_end") {
                "completed"
            } else {
                "delta"
            };
            let message_id = format!(
                "{}-background-{}",
                sink.runtime_id().unwrap_or("pi"),
                rpc.idle_message_sequence
            );
            let block_id = pi_delta_block_id(event, &message_id, category);
            note_pi_text_block(&mut rpc.streamed_text_blocks, category, &block_id);
            let mut payload = json!({"provider":"pi","role":"assistant","delta":delta,
                "block":{"category":category,"id":block_id,"phase":phase}});
            if kind == "toolcall_start" {
                payload["toolCallId"] = delta.get("id").cloned().unwrap_or(Value::Null);
                payload["toolName"] = delta.get("toolName").cloned().unwrap_or(Value::Null);
            }
            if pi_frame_is_mergeable_delta(&message) {
                rpc.queue_delta(&sink, event_type, payload).await?;
            } else {
                sink.emit(event_type, payload).await?;
            }
        }
        Some("tool_execution_start" | "tool_execution_update" | "tool_execution_end") => {
            let (kind, phase) = match message.get("type").and_then(Value::as_str) {
                Some("tool_execution_start") => ("tool.started", "started"),
                Some("tool_execution_update") => ("tool.updated", "delta"),
                _ => ("tool.completed", "completed"),
            };
            if phase == "completed" {
                let mut payload = pi_tool_payload(
                    &message,
                    sink.runtime_id().unwrap_or("pi"),
                    phase,
                    &rpc.tool_args,
                );
                clear_pi_turn_identity(&mut payload);
                if let Some(id) = message.get("toolCallId").and_then(Value::as_str) {
                    rpc.tool_args.remove(id);
                }
                rpc.finish_tool_updates(&payload).await?;
                rpc.emit_tool(&sink, kind, payload).await?;
            } else {
                cache_pi_tool_args(&mut rpc.tool_args, &message);
                let mut payload = pi_tool_payload(
                    &message,
                    sink.runtime_id().unwrap_or("pi"),
                    phase,
                    &rpc.tool_args,
                );
                clear_pi_turn_identity(&mut payload);
                if phase == "delta" {
                    rpc.queue_tool_update(&sink, payload).await?;
                } else {
                    rpc.emit_tool(&sink, kind, payload).await?;
                }
            }
        }
        Some("compaction_start" | "compaction_end") => {
            emit_pi_compaction(&sink, None, &message).await?;
        }
        Some("response") | None => {}
        // The turn it was meant for was cancelled.
        Some(plan_mode::DECISION_FRAME) => {
            rpc.process.send(&plan_mode::settle_unread(message)).await?;
        }
        Some("entry_appended") if rpc.emit_subagent_record(&sink, &message).await? => {}
        Some(kind) => {
            sink.emit(
                "provider.event",
                json!({"provider":"pi","providerMethod":kind,"metadata":message}),
            )
            .await?;
        }
    }
    Ok(())
}

/// Pi's stream events repeat `partial`, the whole assistant message so far
/// (every earlier block plus a usage/cost object), on every frame, so the
/// journal grew quadratically with the reply. Clients render a frame from
/// its own `delta`/`content`/`toolCall` and the event's `block`, and the
/// final message arrives with `message_end`. Block identity is derived from
/// the unslimmed event.
fn slim_pi_stream_event(event: &Value) -> Value {
    match event.as_object() {
        Some(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| key.as_str() != "partial")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
        None => event.clone(),
    }
}

fn clear_pi_turn_identity(payload: &mut Value) {
    if let Some(object) = payload.as_object_mut() {
        object.remove("turnId");
    }
    if let Some(block) = payload.get_mut("block").and_then(Value::as_object_mut) {
        block.remove("turnId");
    }
}

fn cache_pi_tool_args(cache: &mut HashMap<String, Value>, message: &Value) {
    if let (Some(id), Some(args)) = (
        message.get("toolCallId").and_then(Value::as_str),
        message.get("args").filter(|args| !args.is_null()),
    ) {
        cache.insert(id.to_owned(), args.clone());
    }
}

fn pi_tool_payload(
    message: &Value,
    turn_id: &str,
    phase: &str,
    args_cache: &HashMap<String, Value>,
) -> Value {
    let tool_call_id = message
        .get("toolCallId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            format!(
                "{turn_id}-tool-{}",
                message
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            )
        });
    let arguments = message.get("args").cloned().or_else(|| {
        message
            .get("toolCallId")
            .and_then(Value::as_str)
            .and_then(|id| args_cache.get(id).cloned())
    });
    json!({
        "provider": "pi",
        "toolCallId": message.get("toolCallId"),
        "toolName": message.get("toolName"),
        "arguments": arguments,
        "partialResult": message.get("partialResult"),
        "result": message.get("result"),
        "isError": message.get("isError"),
        "block": {
            "category": "tool",
            "id": tool_call_id,
            "turnId": turn_id,
            "phase": phase,
        },
    })
}

fn is_pi_final_message(message: &Value) -> bool {
    message.pointer("/message/role").and_then(Value::as_str) == Some("assistant")
        && message
            .pointer("/message/stopReason")
            .and_then(Value::as_str)
            .is_some_and(|reason| matches!(reason, "stop" | "length"))
}

fn note_pi_text_block(blocks: &mut Vec<String>, category: &str, block_id: &str) {
    if category == "assistant_progress" && !blocks.iter().any(|known| known == block_id) {
        blocks.push(block_id.to_owned());
    }
}

fn pi_delta_block_id(delta: &Value, turn_id: &str, category: &str) -> String {
    delta
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| delta.pointer("/toolCall/id").and_then(Value::as_str))
        .or_else(|| {
            delta
                .get("contentIndex")
                .and_then(Value::as_u64)
                .and_then(|index| {
                    delta
                        .pointer("/partial/content")
                        .and_then(Value::as_array)?
                        .get(index as usize)
                })
                .and_then(|part| part.get("id"))
                .and_then(Value::as_str)
        })
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            let index = delta
                .get("contentIndex")
                .and_then(Value::as_u64)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "current".to_owned());
            format!("{turn_id}-{category}-{index}")
        })
}

/// The usage and final-message events represent one native message and must
/// share identity even when Pi omitted its optional text signature.
fn pi_completed_message_events(
    message: &Value,
    turn_id: &str,
    sequence: u64,
    streamed_text_blocks: &[String],
) -> Vec<(&'static str, Value)> {
    let message_id =
        pi_message_id(message).unwrap_or_else(|| format!("{turn_id}-message-{sequence}"));
    let mut events = Vec::new();
    if let Some(usage) = message
        .pointer("/message/usage")
        .filter(|usage| usage.is_object())
    {
        events.push((
            "usage.updated",
            json!({
                "provider": "pi", "turnId": turn_id, "messageId": message_id,
                "source": "provider", "scope": "message", "usage": usage,
            }),
        ));
    }
    // Tool-use messages carry usage but are not the turn's final answer.
    if is_pi_final_message(message) {
        let mut payload = json!({
            "provider": "pi", "turnId": turn_id, "messageId": message_id,
            "role": "assistant", "message": message.get("message"),
            "block": { "category": "assistant_final", "id": message_id, "turnId": turn_id, "phase": "completed" },
        });
        // The answer was streamed as progress blocks under another identity;
        // naming them lets clients replace that copy with the final answer.
        if !streamed_text_blocks.is_empty() {
            payload["block"]["supersedes"] = json!(streamed_text_blocks);
        }
        events.push(("message.completed", payload));
    }
    if let Some(notice) = pi_output_limit_notice(message) {
        events.push(("provider.event", notice));
    }
    events
}

/// The warning clients show when a reply stopped at the model's output token
/// limit (`stopReason` `length`). Pi ends the turn there without saying so,
/// often mid-thought, so the turn would otherwise look like it just stopped.
fn pi_output_limit_notice(message: &Value) -> Option<Value> {
    let message = message.get("message")?;
    if message.get("role").and_then(Value::as_str) != Some("assistant")
        || message.get("stopReason").and_then(Value::as_str) != Some("length")
    {
        return None;
    }
    let limit = message
        .pointer("/usage/output")
        .and_then(Value::as_u64)
        .map(|tokens| format!(" ({tokens} tokens)"))
        .unwrap_or_default();
    let model = [message.get("provider"), message.get("model")]
        .into_iter()
        .map(|part| part.and_then(Value::as_str).unwrap_or(""))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let model = if model.is_empty() {
        "this model".to_owned()
    } else {
        model
    };
    Some(json!({
        "provider": "pi",
        "providerMethod": "provider_warning",
        "metadata": {
            "kind": "warning",
            "reason": format!(
                "The reply hit the model's output limit{limit} and was cut off. Raise maxTokens for {model} in the Pi provider settings, or lower the reasoning effort."
            ),
        },
        "nativeMethod": "message_end",
    }))
}

fn pi_message_id(message: &Value) -> Option<String> {
    if let Some(id) = message
        .pointer("/message/id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        return Some(id.to_owned());
    }
    message
        .pointer("/message/content")
        .and_then(Value::as_array)
        .and_then(|content| {
            content.iter().find_map(|part| {
                part.get("textSignature")
                    .and_then(Value::as_str)
                    .and_then(|signature| serde_json::from_str::<Value>(signature).ok())
                    .and_then(|signature| {
                        signature
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                            .map(ToOwned::to_owned)
                    })
            })
        })
}

fn pi_response_error(response: &Value, command: &str) -> AppError {
    let error = response
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("Pi rejected the command");
    AppError::InvalidRequest(format!("Pi {command} failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsigned_messages_share_usage_identity_with_final_output() {
        let message = json!({ "type": "message_end", "message": { "role": "assistant", "stopReason": "stop", "content": [{ "type": "text", "text": "answer" }], "usage": { "input": 10, "output": 4 } } });
        let events = pi_completed_message_events(&message, "turn-local", 1, &[]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, "usage.updated");
        assert_eq!(events[1].0, "message.completed");
        assert_eq!(events[0].1["messageId"], "turn-local-message-1");
        assert_eq!(events[0].1["messageId"], events[1].1["messageId"]);
        assert_eq!(events[0].1["messageId"], events[1].1["block"]["id"]);
        assert_ne!(
            events[0].1["messageId"],
            pi_completed_message_events(&message, "turn-local", 2, &[])[0].1["messageId"]
        );
        let mut tool_message = message;
        tool_message["message"]["stopReason"] = json!("toolUse");
        tool_message["message"]["id"] = json!("native-message");
        let streamed = ["turn-local-message-3-assistant_progress-0".to_owned()];
        let events = pi_completed_message_events(&tool_message, "turn-local", 3, &streamed);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1["messageId"], "native-message");
        // Only a final answer replaces its streamed progress copy.
        tool_message["message"]["stopReason"] = json!("stop");
        let events = pi_completed_message_events(&tool_message, "turn-local", 3, &streamed);
        assert_eq!(events[1].1["block"]["supersedes"], json!(streamed));
        let events = pi_completed_message_events(&tool_message, "turn-local", 3, &[]);
        assert!(events[1].1["block"].get("supersedes").is_none());
        assert!(events.iter().all(|(kind, _)| *kind != "provider.event"));
    }

    #[test]
    fn a_reply_cut_off_at_the_output_limit_adds_a_warning() {
        let message = json!({ "type": "message_end", "message": { "role": "assistant", "stopReason": "length", "provider": "retoo", "model": "auto", "content": [{ "type": "thinking", "thinking": "…" }], "usage": { "input": 822, "output": 16384 } } });
        let events = pi_completed_message_events(&message, "turn-local", 1, &[]);
        let (kind, notice) = events.last().unwrap();
        assert_eq!(*kind, "provider.event");
        assert_eq!(notice["providerMethod"], "provider_warning");
        let reason = notice["metadata"]["reason"].as_str().unwrap();
        assert!(
            reason.contains("(16384 tokens)") && reason.contains("retoo/auto"),
            "{reason}"
        );
    }

    #[test]
    fn parses_model_specific_thinking_levels_and_default() {
        let response = json!({"data":{"models":[
            {"provider":"zai","id":"glm-5.3","input":["text","image"],"reasoning":true,"thinkingLevelMap":{"off":null,"xhigh":"xhigh","max":"max"}},
            {"provider":"retoo","id":"deepseek-v4","reasoning":true,"thinkingLevelMap":{"off":null,"minimal":null,"low":null,"medium":null,"high":null,"xhigh":null,"max":"max"}},
            {"provider":"plain","id":"chat","reasoning":false}
        ]}});
        let state =
            json!({"data":{"model":{"provider":"zai","id":"glm-5.3"},"thinkingLevel":"high"}});
        let models = parse_pi_models(&response, &state);
        assert_eq!(
            models[0].supported_reasoning_efforts,
            ["minimal", "low", "medium", "high", "xhigh", "max"]
        );
        assert!(models[0].is_default);
        assert_eq!(models[0].default_reasoning_effort.as_deref(), Some("high"));
        assert_eq!(models[0].image_input, Some(true));
        assert_eq!(models[0].family.as_deref(), Some("zai"));
        assert_eq!(models[1].image_input, Some(false));
        assert_eq!(models[1].family.as_deref(), Some("retoo"));
        assert_eq!(models[1].supported_reasoning_efforts, ["max"]);
        assert_eq!(models[2].family.as_deref(), Some("plain"));
        assert_eq!(models[2].supported_reasoning_efforts, ["off"]);
    }

    #[test]
    fn omits_an_invalid_default_thinking_level() {
        let response = json!({"data":{"models":[{"provider":"retoo","id":"deepseek-v4","reasoning":true,"thinkingLevelMap":{"off":null,"minimal":null,"low":null,"medium":null,"high":null,"xhigh":null,"max":"max"}}]}});
        let state = json!({"data":{"model":{"provider":"retoo","id":"deepseek-v4"},"thinkingLevel":"high"}});
        assert_eq!(
            parse_pi_models(&response, &state)[0].default_reasoning_effort,
            None
        );
    }

    #[test]
    fn only_terminal_assistant_messages_are_final_answers() {
        assert!(!is_pi_final_message(&json!({
            "type": "message_end",
            "message": { "role": "assistant", "stopReason": "toolUse" }
        })));
        assert!(!is_pi_final_message(&json!({
            "type": "message_end",
            "message": { "role": "toolResult" }
        })));
        assert!(is_pi_final_message(&json!({
            "type": "message_end",
            "message": { "role": "assistant", "stopReason": "stop" }
        })));
    }

    #[test]
    fn delta_block_ids_separate_content_indexes_and_keep_tool_ids() {
        assert_eq!(
            pi_delta_block_id(&json!({ "contentIndex": 2 }), "turn-1", "reasoning"),
            "turn-1-reasoning-2"
        );
        assert_eq!(
            pi_delta_block_id(
                &json!({ "id": "call-1", "contentIndex": 2 }),
                "turn-1",
                "tool"
            ),
            "call-1"
        );
    }

    #[test]
    fn tool_execution_end_restores_cached_arguments() {
        let mut cache = HashMap::new();
        cache_pi_tool_args(
            &mut cache,
            &json!({ "toolCallId": "call-1", "toolName": "bash", "args": { "command": "ls" } }),
        );
        let payload = pi_tool_payload(
            &json!({ "toolCallId": "call-1", "toolName": "bash", "result": { "content": [] }, "isError": false }),
            "turn-1",
            "completed",
            &cache,
        );
        assert_eq!(payload["arguments"], json!({ "command": "ls" }));
        assert_eq!(payload["block"]["id"], "call-1");
        // Calls without a cached start still emit rather than inventing args.
        let orphan = pi_tool_payload(
            &json!({ "toolCallId": "call-2", "toolName": "read", "result": null }),
            "turn-1",
            "completed",
            &cache,
        );
        assert!(orphan["arguments"].is_null());
    }
    /// Waits for the `turn-1` prompt acknowledgement from a shell `script`
    /// with a 300 ms control and 1.5 s compact timeout; returns the outcome
    /// and the event types recorded meanwhile.
    #[cfg(unix)]
    async fn prompt_acceptance(script: &str) -> (Result<Value, AppError>, Vec<String>) {
        use crate::conversation::{ConversationEventHub, ConversationManifest, ConversationStore};
        let root = std::env::temp_dir().join(format!(
            "todex-pi-compaction-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let store = ConversationStore::new(root.join("data")).await.unwrap();
        let manifest = store
            .create(ConversationManifest::new(
                ProviderKind::Pi,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let sink = DriverEventSink::new(
            store.clone(),
            ConversationEventHub::default(),
            super::super::types::PermissionBroker::default(),
            &manifest.id,
        )
        .with_turn_id("turn-1");
        let mut spec = CommandSpec::new("/bin/sh", &root);
        spec.args = vec!["-c".to_owned(), script.to_owned()];
        let mut process = JsonLineProcess::spawn(&spec).await.unwrap();
        let (_cancel, receiver) = watch::channel(false);
        let outcome = PiRpc::new(&mut process, None, receiver)
            .wait_prompt_acceptance(
                &sink,
                "turn-1",
                Duration::from_millis(300),
                Duration::from_millis(1500),
            )
            .await;
        let events = store
            .complete_history(&manifest.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_type.starts_with("compaction."))
            .inspect(|event| assert_eq!(event.payload["turnId"], "turn-1"))
            .map(|event| event.event_type)
            .collect();
        std::fs::remove_dir_all(root).unwrap();
        (outcome, events)
    }

    #[cfg(unix)]
    const COMPACTION_START: &str = r#"echo '{"type":"compaction_start","reason":"threshold"}'"#;
    #[cfg(unix)]
    const COMPACTION_END: &str =
        r#"echo '{"type":"compaction_end","reason":"threshold","result":{},"aborted":false}'"#;
    #[cfg(unix)]
    const PROMPT_ACCEPTED: &str = r#"echo '{"type":"response","id":"turn-1","success":true}'"#;

    #[tokio::test]
    #[cfg(unix)]
    async fn prompt_acceptance_waits_out_an_auto_compaction_past_the_control_timeout() {
        let (outcome, events) = prompt_acceptance(&format!(
            "{COMPACTION_START}; sleep 0.8; {COMPACTION_END}; {PROMPT_ACCEPTED}; sleep 5"
        ))
        .await;
        outcome.unwrap();
        assert_eq!(events, ["compaction.started", "compaction.completed"]);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn prompt_acceptance_bounds_an_auto_compaction_by_the_compact_timeout() {
        let (outcome, events) = prompt_acceptance(&format!("{COMPACTION_START}; sleep 5")).await;
        let error = outcome.unwrap_err().to_string();
        assert!(error.contains("auto-compaction exceeded"), "{error}");
        assert_eq!(events, ["compaction.started"]);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn prompt_acceptance_returns_to_the_control_timeout_after_compaction() {
        let (outcome, _) =
            prompt_acceptance(&format!("{COMPACTION_START}; {COMPACTION_END}; sleep 5")).await;
        let error = outcome.unwrap_err().to_string();
        assert!(error.contains("control response timed out"), "{error}");
    }

    #[cfg(unix)]
    struct Fixture {
        root: std::path::PathBuf,
        driver: Arc<PiDriver>,
        store: crate::conversation::ConversationStore,
        manifest: crate::conversation::ConversationManifest,
        permissions: super::super::types::PermissionBroker,
    }

    #[cfg(unix)]
    impl Fixture {
        async fn new() -> Self {
            use crate::conversation::{ConversationManifest, ConversationStore};
            use std::os::unix::fs::PermissionsExt;
            let root = std::env::temp_dir().join(format!(
                "todex-pi-contract-{}",
                uuid::Uuid::new_v4().simple()
            ));
            tokio::fs::create_dir_all(&root).await.unwrap();
            let root = tokio::fs::canonicalize(root).await.unwrap();
            let script = root.join("pi.py");
            tokio::fs::write(
                &script,
                include_str!("../../tests/fixtures/pi_rpc_audit.py"),
            )
            .await
            .unwrap();
            tokio::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
                .await
                .unwrap();
            tokio::fs::write(
                root.join("package.json"),
                br#"{"name":"fixture-plugin","version":"1.2.3","pi":{"extensions":["./pi.py"]}}"#,
            )
            .await
            .unwrap();
            let store = ConversationStore::new(root.join("data")).await.unwrap();
            let manifest = store
                .create(ConversationManifest::new(
                    ProviderKind::Pi,
                    root.clone(),
                    None,
                    None,
                ))
                .await
                .unwrap();
            let plan_extension = plan_mode::extension_path(&root.join("data"));
            Self {
                root,
                driver: Arc::new(PiDriver {
                    binary: script.display().to_string(),
                    plan_extension,
                    sessions: Arc::new(Mutex::new(HashMap::new())),
                    starting: std::sync::Mutex::new(HashMap::new()),
                    idle_timeout: SESSION_IDLE_TIMEOUT,
                    background_hold: MAX_BACKGROUND_HOLD,
                    spawn_gate: None,
                    models: CatalogCache::new(ProviderKind::Pi, None),
                    commands: CatalogCache::new(ProviderKind::Pi, None),
                }),
                store,
                manifest,
                permissions: super::super::types::PermissionBroker::default(),
            }
        }

        async fn start(
            &self,
            scenario: &str,
            turn: &str,
        ) -> tokio::task::JoinHandle<Result<DriverTurnResult, AppError>> {
            self.start_cancellable(scenario, turn).await.0
        }

        async fn turn_parts(&self, scenario: &str, turn: &str) -> (DriverContext, DriverPrompt) {
            let context = DriverContext {
                manifest: self.manifest.clone(),
                provider_state: self.store.provider_state(&self.manifest.id).await.unwrap(),
                agent_mcp: None,
                instructions: None,
                handles: Default::default(),
            };
            let prompt = DriverPrompt {
                turn_id: turn.to_owned(),
                text: scenario.to_owned(),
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
            };
            (context, prompt)
        }

        async fn start_cancellable(
            &self,
            scenario: &str,
            turn: &str,
        ) -> (
            tokio::task::JoinHandle<Result<DriverTurnResult, AppError>>,
            watch::Sender<bool>,
        ) {
            use crate::conversation::ConversationEventHub;
            let driver = self.driver.clone();
            let (context, prompt) = self.turn_parts(scenario, turn).await;
            let sink = DriverEventSink::new(
                self.store.clone(),
                ConversationEventHub::default(),
                self.permissions.clone(),
                &self.manifest.id,
            )
            .with_turn_id(turn);
            let (cancel, receiver) = watch::channel(false);
            let keep_cancel = cancel.clone();
            let task = tokio::spawn(async move {
                let _keep_cancel = keep_cancel;
                driver.run_turn(context, prompt, sink, receiver).await
            });
            (task, cancel)
        }

        async fn wait_event(
            &self,
            matches: impl Fn(&crate::conversation::ConversationEvent) -> bool,
        ) -> crate::conversation::ConversationEvent {
            // A deadline, not a count of polls: under a loaded test run each
            // history read takes longer too.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while tokio::time::Instant::now() < deadline {
                if let Some(event) = self
                    .store
                    .complete_history(&self.manifest.id)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(&matches)
                {
                    return event;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let seen = self
                .store
                .complete_history(&self.manifest.id)
                .await
                .unwrap()
                .into_iter()
                .map(|event| {
                    let turn = event
                        .payload
                        .get("turnId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let status = event
                        .payload
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let reason = event
                        .payload
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    format!("{}@{turn}:{status}:{reason}", event.event_type)
                })
                .collect::<Vec<_>>();
            panic!("fixture event did not arrive; journal: {seen:?}");
        }

        /// Runs `scenario` requesting `model` and `effort`.
        async fn run_configured(
            &self,
            scenario: &str,
            turn: &str,
            model: &str,
            effort: &str,
        ) -> Result<DriverTurnResult, AppError> {
            use crate::conversation::ConversationEventHub;
            let (context, mut prompt) = self.turn_parts(scenario, turn).await;
            prompt.model = Some(model.to_owned());
            prompt.reasoning_effort = Some(effort.to_owned());
            let sink = DriverEventSink::new(
                self.store.clone(),
                ConversationEventHub::default(),
                self.permissions.clone(),
                &self.manifest.id,
            )
            .with_turn_id(turn);
            let (_cancel, receiver) = watch::channel(false);
            tokio::time::timeout(
                Duration::from_secs(10),
                self.driver.run_turn(context, prompt, sink, receiver),
            )
            .await
            .expect("Pi turn hung")
        }

        /// Commands the fixture received with this `type` or `id`.
        async fn commands(&self, kind: &str) -> usize {
            tokio::fs::read_to_string(self.root.join("pi-commands"))
                .await
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|command| command["type"] == kind || command["id"] == kind)
                .count()
        }

        /// Lets the `schedule-idle` scenario send its between-turn events,
        /// once the turn that started them has ended.
        async fn release_idle_events(&self) {
            tokio::fs::write(self.root.join("idle-go"), b"")
                .await
                .unwrap();
        }

        async fn launches(&self) -> usize {
            tokio::fs::read_to_string(self.root.join("pi-launches"))
                .await
                .unwrap()
                .lines()
                .count()
        }

        /// Runs `scenario` with `handles` (provider work, adoption).
        async fn run_with(
            &self,
            scenario: &str,
            turn: &str,
            handles: super::super::types::TurnHandles,
        ) -> Result<DriverTurnResult, AppError> {
            use crate::conversation::ConversationEventHub;
            let (mut context, prompt) = self.turn_parts(scenario, turn).await;
            context.handles = handles;
            let sink = DriverEventSink::new(
                self.store.clone(),
                ConversationEventHub::default(),
                self.permissions.clone(),
                &self.manifest.id,
            )
            .with_turn_id(turn);
            let (_cancel, receiver) = watch::channel(false);
            tokio::time::timeout(
                Duration::from_secs(10),
                self.driver.run_turn(context, prompt, sink, receiver),
            )
            .await
            .expect("Pi turn hung")
        }

        async fn run(&self, scenario: &str, turn: &str) -> Result<DriverTurnResult, AppError> {
            tokio::time::timeout(Duration::from_secs(10), self.start(scenario, turn).await)
                .await
                .expect("Pi turn hung")
                .unwrap()
        }

        async fn running(&self) {
            for _ in 0..200 {
                if self
                    .store
                    .complete_history(&self.manifest.id)
                    .await
                    .unwrap()
                    .iter()
                    .any(|event| event.event_type == "tool.started")
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("fixture never started");
        }

        async fn finish(self) {
            self.driver.shutdown().await;
            tokio::fs::remove_dir_all(self.root).await.unwrap();
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_prewarmed_runtime_serves_the_first_turn_and_announces_itself_then() {
        use crate::conversation::ConversationEventHub;
        let fixture = Fixture::new().await;
        let (context, settings) = fixture.turn_parts("", "prewarm").await;
        let sink = DriverEventSink::new(
            fixture.store.clone(),
            ConversationEventHub::default(),
            fixture.permissions.clone(),
            &fixture.manifest.id,
        )
        .muted();
        assert_eq!(
            fixture
                .driver
                .prewarm(context, settings, sink)
                .await
                .unwrap(),
            ProviderPrewarm::Warmed
        );
        // The process records its launch once it runs. The fixture opens the
        // marker before it writes the line, so wait for the whole line.
        tokio::time::timeout(Duration::from_secs(10), async {
            while !tokio::fs::read_to_string(fixture.root.join("pi-launches"))
                .await
                .is_ok_and(|text| text.ends_with('\n'))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the prewarmed process starts");
        assert_eq!(fixture.launches().await, 1);
        // Nothing is journalled before the first turn.
        assert!(fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap()
            .is_empty());
        assert!(!fixture.run("pure", "one").await.unwrap().cancelled);
        assert_eq!(fixture.launches().await, 1);
        let history = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|event| event.event_type == "provider.runtime"
                    && event.payload["status"] == "ready")
                .count(),
            1
        );
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_prewarmed_runtime_stopped_before_any_turn_journals_no_closure() {
        use crate::conversation::ConversationEventHub;
        let fixture = Fixture::new().await;
        let (context, settings) = fixture.turn_parts("", "prewarm").await;
        let sink = DriverEventSink::new(
            fixture.store.clone(),
            ConversationEventHub::default(),
            fixture.permissions.clone(),
            &fixture.manifest.id,
        );
        let muted = sink.clone().muted();
        assert_eq!(
            fixture
                .driver
                .prewarm(context, settings, muted.clone())
                .await
                .unwrap(),
            ProviderPrewarm::Warmed
        );
        fixture
            .driver
            .shutdown_session_with_reason(&fixture.manifest.id, "idle_timeout")
            .await;
        // A later turn takes the prewarm over: it must not inherit a
        // `stopped` for a runtime whose `ready` was never journalled.
        muted.hand_over(&sink).await;
        assert!(!fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap()
            .iter()
            .any(|event| event.event_type == "provider.runtime"));
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn idle_resident_runtime_stops_and_the_next_turn_reopens_it() {
        let mut fixture = Fixture::new().await;
        Arc::get_mut(&mut fixture.driver).unwrap().idle_timeout = Duration::from_millis(200);
        fixture.run("pure", "one").await.unwrap();
        fixture
            .wait_event(|event| {
                event.event_type == "provider.runtime"
                    && event.payload.get("reason") == Some(&json!("idle_timeout"))
            })
            .await;
        assert!(fixture
            .driver
            .sessions
            .lock()
            .await
            .values()
            .all(|handle| handle.turns.is_closed()));
        fixture.run("pure", "two").await.unwrap();
        assert_eq!(fixture.launches().await, 2);
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_handles_pure_commands_preack_events_and_reuses_process() {
        let fixture = Fixture::new().await;
        assert!(!fixture.run("pure", "one").await.unwrap().cancelled);
        assert!(!fixture.run("preack", "two").await.unwrap().cancelled);
        assert!(!fixture.run("normal", "three").await.unwrap().cancelled);
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "message.completed"
                && event.payload.to_string().contains("before ack")));
        assert!(events
            .iter()
            .any(|event| event.event_type == "message.completed"
                && event.payload.to_string().contains("answer")));
        assert_eq!(
            tokio::fs::read_to_string(fixture.root.join("pi-launches"))
                .await
                .unwrap()
                .lines()
                .count(),
            1
        );
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_distinguishes_final_error_and_successful_retry() {
        let fixture = Fixture::new().await;
        assert!(fixture
            .run("error", "failed")
            .await
            .unwrap_err()
            .to_string()
            .contains("fixture model failure"));
        assert_eq!(
            fixture.run("retry", "retried").await.unwrap().stop_reason,
            "stop"
        );
        assert_eq!(
            fixture
                .run("extension-warning", "warned")
                .await
                .unwrap()
                .stop_reason,
            "stop"
        );
        assert!(fixture
            .run("extension-error", "command-failed")
            .await
            .unwrap_err()
            .to_string()
            .contains("fixture extension failed"));
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "message.completed"
                && event
                    .payload
                    .pointer("/message/stopReason")
                    .and_then(Value::as_str)
                    == Some("error")));
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_separates_reasoning_messages_and_does_not_block_on_dialogs() {
        let fixture = Fixture::new().await;
        fixture.run("thoughts", "thought-turn").await.unwrap();
        fixture.run("dialog", "dialog-turn").await.unwrap();
        fixture
            .run("preack-dialog", "expired-dialog-turn")
            .await
            .unwrap();
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        let thoughts = events
            .iter()
            .filter(|event| event.event_type == "thought.delta")
            .collect::<Vec<_>>();
        assert_eq!(thoughts.len(), 2);
        assert_ne!(
            thoughts[0].payload.pointer("/block/id"),
            thoughts[1].payload.pointer("/block/id")
        );
        // The streamed answer text is replaced by the final message only when
        // the message is final; tool-use narration stays as progress.
        let progress = events
            .iter()
            .filter(|event| event.event_type == "message.delta")
            .collect::<Vec<_>>();
        assert_eq!(progress.len(), 2);
        let finals = events
            .iter()
            .filter(|event| {
                event.event_type == "message.completed"
                    && event.payload.pointer("/block/category") == Some(&json!("assistant_final"))
                    && event.payload["turnId"] == "thought-turn"
            })
            .collect::<Vec<_>>();
        assert_eq!(finals.len(), 1);
        assert_eq!(
            finals[0].payload["block"]["supersedes"],
            json!([progress[1].payload["block"]["id"]])
        );
        // Fragments of one block merge into a single journal event.
        assert_eq!(thoughts[0].payload["delta"]["delta"], "thought0 more");
        assert_eq!(thoughts[1].payload["delta"]["delta"], "thought1 more");
        assert!(thoughts[0].payload.get("usage").is_none());
        let requested = events
            .iter()
            .filter(|event| event.event_type == "permission.requested")
            .count();
        let resolved = events
            .iter()
            .filter(|event| event.event_type == "permission.resolved")
            .count();
        assert!(requested >= 3);
        assert_eq!(requested, resolved);
        fixture.finish().await;
    }

    /// Journal bytes of 2,000 3-character thinking tokens as journalled
    /// before (whole `assistantMessageEvent`) and after slimming: unmerged
    /// (tokens more than one coalescing window apart) and at 40 tokens/s,
    /// where Pi's 100 ms merge window holds 4 tokens; with Pi's `partial`
    /// carrying only the envelope or the accumulated text. Run with
    /// `cargo test --bin todex-agentd pi_thinking_journal_bytes -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "measurement"]
    async fn pi_thinking_journal_bytes() {
        use crate::conversation::{ConversationEventHub, ConversationManifest, ConversationStore};
        let root =
            std::env::temp_dir().join(format!("todex-pi-bytes-{}", uuid::Uuid::new_v4().simple()));
        let store = ConversationStore::new(root.join("data")).await.unwrap();
        let zero = json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}});
        for (accumulated, cadence) in [
            (false, None),
            (true, None),
            (false, Some(4)),
            (true, Some(4)),
        ] {
            let mut sizes = Vec::new();
            let mut payload_bytes = 0;
            let mut records = 0;
            for slim in [false, true] {
                let manifest = store
                    .create(ConversationManifest::new(
                        ProviderKind::Pi,
                        root.clone(),
                        None,
                        None,
                    ))
                    .await
                    .unwrap();
                let sink = DriverEventSink::new(
                    store.clone(),
                    ConversationEventHub::default(),
                    super::super::types::PermissionBroker::default(),
                    &manifest.id,
                )
                .with_turn_id("turn-1");
                let mut pending: Option<PendingDelta<()>> = None;
                let mut last = None;
                let mut thinking = String::new();
                for index in 0..2000 {
                    let token = format!("{:03}", index % 1000);
                    thinking.push_str(&token);
                    let shown = if accumulated { thinking.as_str() } else { "" };
                    let event = json!({"type":"thinking_delta","contentIndex":0,"delta":token,
                        "partial":{"role":"assistant","content":[{"type":"thinking","thinking":shown}],
                        "api":"anthropic-messages","provider":"anthropic","model":"claude-opus-4-5",
                        "usage":zero,"stopReason":"stop","timestamp":1_790_000_000_000u64}});
                    let block_id = pi_delta_block_id(&event, "turn-1", "reasoning");
                    let delta = if slim {
                        slim_pi_stream_event(&event)
                    } else {
                        event
                    };
                    let mut payload = json!({"provider":"pi","role":"assistant","delta":delta,
                        "block":{"category":"reasoning","id":block_id,"turnId":"turn-1",
                        "phase":"delta","contentIndex":0}});
                    if let Some(per_window) = cadence {
                        let fragment = pi_delta_fragment(&payload);
                        if index % per_window != 0 {
                            pending
                                .as_mut()
                                .unwrap()
                                .try_append("thought.delta", &fragment, payload)
                                .unwrap();
                            continue;
                        }
                        let next = PendingDelta::new((), "thought.delta", fragment, payload);
                        let Some(previous) = pending.replace(next) else {
                            continue;
                        };
                        payload = previous.into_parts().2;
                    }
                    last = Some(sink.emit("thought.delta", payload).await.unwrap());
                }
                if let Some(open) = pending.take() {
                    last = Some(
                        sink.emit("thought.delta", open.into_parts().2)
                            .await
                            .unwrap(),
                    );
                }
                let last = last.unwrap();
                payload_bytes = serde_json::to_string(&last.payload).unwrap().len();
                records = last.sequence;
                let dir = root.join("data/conversations").join(&manifest.id);
                let mut bytes = 0;
                for entry in std::fs::read_dir(dir).unwrap() {
                    let entry = entry.unwrap();
                    if entry.file_name().to_string_lossy().starts_with("events") {
                        bytes += entry.metadata().unwrap().len();
                    }
                }
                sizes.push(bytes);
            }
            println!(
                "partial text {}, {}: before {} B, after {} B ({records} records, last payload {payload_bytes} B), reduction {:.1}%",
                if accumulated { "accumulated" } else { "empty" },
                cadence.map_or("unmerged".to_owned(), |tokens| format!("{tokens} tokens per window")),
                sizes[0],
                sizes[1],
                100.0 * (1.0 - sizes[1] as f64 / sizes[0] as f64)
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_stream_journal_drops_snapshots_and_throttles_tool_progress() {
        let fixture = Fixture::new().await;
        fixture.run("stream", "stream-turn").await.unwrap();
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        // Clients see the same event types in the same order.
        let mut kinds: Vec<&str> = Vec::new();
        for event in &events {
            let kind = event.event_type.as_str();
            if matches!(
                kind,
                "thought.delta"
                    | "message.delta"
                    | "tool.started"
                    | "tool.updated"
                    | "tool.completed"
                    | "usage.updated"
                    | "message.completed"
            ) && kinds.last() != Some(&kind)
            {
                kinds.push(kind);
            }
        }
        assert_eq!(
            kinds,
            [
                "thought.delta",
                "message.delta",
                "tool.updated",
                "usage.updated",
                "tool.started",
                "tool.updated",
                "tool.completed",
                "usage.updated",
                "message.completed",
            ]
        );
        // No stream frame repeats the message snapshot (or its zero usage);
        // text, `content`, `toolCall` and block identity stay.
        let stream: Vec<_> = events
            .iter()
            .filter(|event| event.payload["delta"].is_object())
            .collect();
        assert!(stream
            .iter()
            .all(|event| event.payload["delta"].get("partial").is_none()));
        let thinking: String = stream
            .iter()
            .filter(|event| event.payload["delta"]["type"] == "thinking_delta")
            .filter_map(|event| event.payload["delta"]["delta"].as_str())
            .collect();
        let expected: String = (0..50).map(|index| format!("t{index:02}")).collect();
        assert_eq!(thinking, expected);
        let ends: Vec<_> = stream
            .iter()
            .filter(|event| event.payload["block"]["phase"] == "completed")
            .map(|event| &event.payload["delta"])
            .collect();
        assert_eq!(ends[0]["content"], json!(expected));
        assert_eq!(ends[1]["content"], "Running it");
        assert_eq!(ends[2]["toolCall"]["arguments"]["command"], "make");
        assert_eq!(ends[2]["contentIndex"], 2);
        assert!(stream.iter().all(|event| event.payload["block"]["id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())));
        // 25 execution updates: the first, at most one per 500 ms, and the
        // newest right before completion, which keeps the arguments.
        let progress: Vec<_> = events
            .iter()
            .filter(|event| {
                event.event_type == "tool.updated" && event.payload["block"]["phase"] == "delta"
            })
            .collect();
        assert!(progress.len() <= 4, "{} tool updates", progress.len());
        let text = |event: &crate::conversation::ConversationEvent| {
            event.payload["partialResult"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .lines()
                .count()
        };
        assert_eq!(text(progress[0]), 1);
        assert_eq!(text(progress[progress.len() - 1]), 25);
        assert_eq!(
            progress[progress.len() - 1].payload["arguments"]["command"],
            "make"
        );
        let completed = events
            .iter()
            .position(|event| event.event_type == "tool.completed")
            .unwrap();
        assert_eq!(
            events[completed - 1].sequence,
            progress[progress.len() - 1].sequence
        );
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn configuration_is_sent_only_when_the_runtime_differs() {
        let fixture = Fixture::new().await;
        // A fresh process got `--model`/`--thinking` on its command line,
        // but the fixture ignores them, as `--session` restoring a saved
        // session's model would: the first turn still compares and applies.
        fixture
            .run_configured("normal", "turn-launch", "fixture/other", "low")
            .await
            .unwrap();
        assert_eq!(fixture.launches().await, 1);
        assert_eq!(fixture.commands("set_model").await, 1);
        assert_eq!(fixture.commands("set_thinking_level").await, 1);
        assert_eq!(fixture.commands("configured-state").await, 1);
        // Now the runtime reports the requested values: nothing is re-sent,
        // and nothing changed needs reading back.
        fixture
            .run_configured("normal", "turn-same", "fixture/other", "low")
            .await
            .unwrap();
        assert_eq!(fixture.commands("set_model").await, 1);
        assert_eq!(fixture.commands("set_thinking_level").await, 1);
        assert_eq!(fixture.commands("configured-state").await, 1);
        assert_eq!(fixture.launches().await, 1);
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_controls_read_back_config_and_queue_consumption() {
        let fixture = Fixture::new().await;
        let running = fixture.start("hold", "active").await;
        fixture.running().await;
        let control = |id: &'static str, command| {
            fixture
                .driver
                .control(&fixture.manifest.id, "active", id, command)
        };
        let config = control(
            "config",
            ProviderControl::Configure {
                model: Some("fixture/other".to_owned()),
                reasoning_effort: Some("max".to_owned()),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            config.pointer("/effective/model"),
            Some(&json!("fixture/other"))
        );
        assert_eq!(
            config.pointer("/effective/reasoningEffort"),
            Some(&json!("high"))
        );
        assert!(fixture
            .driver
            .control(
                &fixture.manifest.id,
                "stale",
                "bad",
                ProviderControl::Steer {
                    text: "must not send".to_owned()
                }
            )
            .await
            .is_err());
        control(
            "queue-1",
            ProviderControl::QueueAdd {
                item_id: "q1".to_owned(),
                text: "next".to_owned(),
            },
        )
        .await
        .unwrap();
        control(
            "queue-2",
            ProviderControl::QueueAdd {
                item_id: "q2".to_owned(),
                text: "later".to_owned(),
            },
        )
        .await
        .unwrap();
        assert!(control(
            "remove",
            ProviderControl::QueueRemove {
                item_id: "q1".to_owned()
            }
        )
        .await
        .is_err());
        control("clear", ProviderControl::QueueClear).await.unwrap();
        control(
            "queue-3",
            ProviderControl::QueueAdd {
                item_id: "q3".to_owned(),
                text: "consume".to_owned(),
            },
        )
        .await
        .unwrap();
        control(
            "finish",
            ProviderControl::Steer {
                text: "finish".to_owned(),
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "message.created"
                && event.payload.get("clientRequestId") == Some(&json!("q3"))));
        assert!(!events
            .iter()
            .any(|event| event.event_type == "message.created"
                && event.payload.get("clientRequestId") == Some(&json!("q1"))));
        assert!(events
            .iter()
            .any(|event| event.event_type == "queue.updated"
                && event.payload.to_string().contains("consumed")));
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_turns_record_fork_points_and_fork_before_the_next_prompt() {
        let fixture = Fixture::new().await;
        fixture.run("normal", "first").await.unwrap();
        fixture.run("normal", "second").await.unwrap();
        let history = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        let points: Vec<(Value, Value)> = history
            .iter()
            .filter(|event| event.payload["providerMethod"] == "fork_point")
            .map(|event| {
                (
                    event.payload["turnId"].clone(),
                    event.payload["nativeTurnId"].clone(),
                )
            })
            .collect();
        assert_eq!(
            points,
            vec![
                (json!("first"), json!("entry-1")),
                (json!("second"), json!("entry-2"))
            ]
        );
        let context = || async {
            DriverContext {
                manifest: fixture.manifest.clone(),
                provider_state: fixture
                    .store
                    .provider_state(&fixture.manifest.id)
                    .await
                    .unwrap(),
                agent_mcp: None,
                instructions: None,
                handles: Default::default(),
            }
        };
        let through_first = super::super::types::ForkPoint {
            through: "entry-1".to_owned(),
            next: Some("entry-2".to_owned()),
        };
        let forked = fixture
            .driver
            .fork_session_at(context().await, &through_first)
            .await
            .unwrap();
        assert_eq!(
            forked.native_session_id.as_deref(),
            Some("forked-before-entry-2")
        );
        // Through the latest reply is all of the branch.
        let latest = super::super::types::ForkPoint {
            through: "entry-2".to_owned(),
            next: None,
        };
        let cloned = fixture
            .driver
            .fork_session_at(context().await, &latest)
            .await
            .unwrap();
        assert_eq!(cloned.native_session_id.as_deref(), Some("cloned-session"));
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_compact_clone_and_missing_resume_use_strict_session() {
        let fixture = Fixture::new().await;
        fixture.run("normal", "original").await.unwrap();
        let context = DriverContext {
            manifest: fixture.manifest.clone(),
            provider_state: fixture
                .store
                .provider_state(&fixture.manifest.id)
                .await
                .unwrap(),
            agent_mcp: None,
            instructions: None,
            handles: Default::default(),
        };
        let (_cancel, cancel) = watch::channel(false);
        fixture
            .driver
            .compact_session(
                context.clone(),
                Some("Keep the API notes".to_owned()),
                cancel,
            )
            .await
            .unwrap();
        let commands = tokio::fs::read_to_string(fixture.root.join("pi-commands"))
            .await
            .unwrap();
        assert!(commands.lines().any(|line| {
            let command: Value = serde_json::from_str(line).unwrap();
            command["type"] == "compact" && command["customInstructions"] == "Keep the API notes"
        }));
        let cloned = fixture.driver.fork_session(context).await.unwrap();
        assert_eq!(cloned.native_session_id.as_deref(), Some("cloned-session"));
        let mut missing = fixture
            .store
            .provider_state(&fixture.manifest.id)
            .await
            .unwrap();
        missing.native_session_id = Some("missing".to_owned());
        fixture
            .store
            .save_provider_state(&fixture.manifest.id, missing)
            .await
            .unwrap();
        assert!(fixture.run("normal", "must-fail").await.is_err());
        let launches = tokio::fs::read_to_string(fixture.root.join("pi-launches"))
            .await
            .unwrap();
        assert!(launches
            .lines()
            .skip(1)
            .all(|line| line.contains("\"--session\"") && !line.contains("--session-id")));
        fixture.finish().await;
    }
    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_queue_consumption_before_add_ack_keeps_the_new_item_identity() {
        let fixture = Fixture::new().await;
        let running = fixture.start("hold", "race").await;
        fixture.running().await;
        for (id, text) in [
            ("old1", "first"),
            ("old2", "second"),
            ("expanded", "/expanded"),
        ] {
            fixture
                .driver
                .control(
                    &fixture.manifest.id,
                    "race",
                    id,
                    ProviderControl::QueueAdd {
                        item_id: id.to_owned(),
                        text: text.to_owned(),
                    },
                )
                .await
                .unwrap();
        }
        fixture
            .driver
            .control(
                &fixture.manifest.id,
                "race",
                "finish",
                ProviderControl::Steer {
                    text: "finish".to_owned(),
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        let delivery = events
            .iter()
            .find(|event| {
                event.event_type == "message.created"
                    && event.payload.get("clientRequestId") == Some(&json!("expanded"))
            })
            .unwrap();
        assert_eq!(
            delivery.payload.get("text"),
            Some(&json!("expanded queued input"))
        );
        fixture.finish().await;
    }
    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_shutdown_marks_pending_native_queue_unknown_and_paused() {
        let fixture = Fixture::new().await;
        let running = fixture.start("hold", "shutdown").await;
        fixture.running().await;
        fixture
            .driver
            .control(
                &fixture.manifest.id,
                "shutdown",
                "queued",
                ProviderControl::QueueAdd {
                    item_id: "pending".to_owned(),
                    text: "do not replay".to_owned(),
                },
            )
            .await
            .unwrap();
        fixture.driver.shutdown_session(&fixture.manifest.id).await;
        assert!(running.await.unwrap().is_err());
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        let snapshot = events
            .iter()
            .rev()
            .find(|event| event.event_type == "queue.updated")
            .unwrap();
        assert_eq!(snapshot.payload.get("paused"), Some(&json!(true)));
        assert_eq!(
            snapshot.payload.pointer("/items/0/status"),
            Some(&json!("unknown"))
        );
        assert!(events
            .iter()
            .any(|event| event.event_type == "queue.paused"));
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_extension_outputs_keep_custom_visibility_and_ui_clear_semantics() {
        let fixture = Fixture::new().await;
        fixture.run("ui", "ui-turn").await.unwrap();
        fixture
            .wait_event(|event| {
                event.event_type == "extension.ui"
                    && event.payload["method"] == "setStatus"
                    && event.payload.get("statusText").is_none()
            })
            .await;
        fixture
            .wait_event(|event| {
                event.event_type == "extension.ui"
                    && event.payload["method"] == "setWidget"
                    && event.payload.get("widgetLines").is_none()
            })
            .await;
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        let ui = events
            .iter()
            .filter(|event| event.event_type == "extension.ui")
            .collect::<Vec<_>>();
        assert!(ui.len() < 57, "rapid widget updates should be coalesced");
        assert_eq!(
            ui.iter()
                .filter(|event| event.payload["method"] == "setStatus"
                    && event.payload["statusText"] == "working")
                .count(),
            1
        );
        assert!(ui
            .iter()
            .all(|event| event.payload.get("scope") == Some(&json!("turn"))
                && event.payload.get("runtimeId").is_some()));
        assert!(ui.iter().any(|event| event.payload.get("method")
            == Some(&json!("set_editor_text"))
            && event.payload.get("text") == Some(&json!("suggested prompt"))));
        assert!(ui.iter().any(
            |event| event.payload.get("method") == Some(&json!("setWidget"))
                && event.payload.get("widgetLines").is_none()
        ));
        assert!(ui.iter().any(
            |event| event.payload.get("method") == Some(&json!("setStatus"))
                && event.payload.get("statusText").is_none()
        ));
        let custom = events
            .iter()
            .filter(|event| event.event_type == "extension.message")
            .collect::<Vec<_>>();
        assert_eq!(custom.len(), 2);
        assert_ne!(
            custom[0].payload.get("messageId"),
            custom[1].payload.get("messageId")
        );
        assert_eq!(
            custom[0].payload.pointer("/message/display"),
            Some(&json!(true))
        );
        assert_eq!(
            custom[1].payload.pointer("/message/display"),
            Some(&json!(false))
        );
        assert!(custom
            .iter()
            .all(|event| event.payload.pointer("/message/role") == Some(&json!("custom"))));
        assert!(!events
            .iter()
            .any(|event| event.event_type == "message.completed"));
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_session_catalog_reuses_idle_and_active_worker_with_installed_package_metadata() {
        let fixture = Fixture::new().await;
        fixture.run("pure", "catalog-start").await.unwrap();
        let idle = fixture
            .driver
            .session_commands(&fixture.manifest.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(idle.commands[0].name, "fixture-report");
        assert_eq!(
            idle.commands[0].package_name.as_deref(),
            Some("fixture-plugin")
        );
        assert_eq!(idle.commands[0].package_version.as_deref(), Some("1.2.3"));
        let running = fixture.start("hold", "catalog-active").await;
        fixture.running().await;
        let active = fixture
            .driver
            .session_commands(&fixture.manifest.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(active.runtime_id, idle.runtime_id);
        fixture
            .driver
            .control(
                &fixture.manifest.id,
                "catalog-active",
                "finish-catalog",
                ProviderControl::Steer {
                    text: "finish".to_owned(),
                },
            )
            .await
            .unwrap();
        running.await.unwrap().unwrap();
        assert_eq!(fixture.launches().await, 1);
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_idle_dialogs_and_messages_survive_turn_boundary_and_close_with_runtime() {
        use super::super::types::PermissionDecision;
        use crate::conversation::ConversationStatus;
        let fixture = Fixture::new().await;
        fixture.run("schedule-idle", "idle-start").await.unwrap();
        fixture.release_idle_events().await;
        let request = fixture
            .wait_event(|event| event.event_type == "permission.requested")
            .await;
        assert_eq!(request.payload.get("scope"), Some(&json!("session")));
        assert_eq!(
            request.payload.pointer("/details/scope"),
            Some(&json!("session"))
        );
        assert!(request.payload.get("turnId").is_none());
        assert_eq!(
            fixture
                .store
                .get(&fixture.manifest.id)
                .await
                .unwrap()
                .status,
            ConversationStatus::Idle
        );
        let runtime = request.payload.get("runtimeId").unwrap().clone();
        fixture
            .run("pure", "while-session-dialog-open")
            .await
            .unwrap();
        let id = request
            .payload
            .get("permissionId")
            .and_then(Value::as_str)
            .unwrap();
        fixture
            .permissions
            .resolve(
                &fixture.manifest.id,
                id,
                "local",
                PermissionDecision {
                    outcome: PermissionOutcome::Answer,
                    option_id: Some("answer".to_owned()),
                    data: Some(json!({"confirmed":true})),
                },
            )
            .await
            .unwrap();
        let answered = fixture
            .wait_event(|event| {
                event.event_type == "extension.ui"
                    && event.payload.get("message") == Some(&json!("idle answer: True"))
            })
            .await;
        assert_eq!(answered.payload.get("runtimeId"), Some(&runtime));
        assert_eq!(
            fixture
                .store
                .get(&fixture.manifest.id)
                .await
                .unwrap()
                .status,
            ConversationStatus::Idle
        );
        let custom = fixture
            .wait_event(|event| event.event_type == "extension.message")
            .await;
        assert_eq!(custom.payload.get("scope"), Some(&json!("session")));

        fixture.run("schedule-idle", "idle-again").await.unwrap();
        fixture.release_idle_events().await;
        let pending = fixture
            .wait_event(|event| {
                event.event_type == "permission.requested" && event.event_id != request.event_id
            })
            .await;
        fixture
            .driver
            .stop_runtime(&fixture.manifest.id)
            .await
            .unwrap();
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "permission.resolved"
                && event.payload.get("permissionId") == pending.payload.get("permissionId")
                && event.payload.get("scope") == Some(&json!("session"))));
        assert!(events
            .iter()
            .any(|event| event.event_type == "provider.runtime"
                && event.payload.get("status") == Some(&json!("stopped"))
                && event.payload.get("reason") == Some(&json!("user_closed"))));
        assert!(fixture
            .driver
            .session_commands(&fixture.manifest.id)
            .await
            .unwrap()
            .is_none());
        fixture.run("pure", "reopen").await.unwrap();
        let reopened = fixture
            .driver
            .session_commands(&fixture.manifest.id)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(json!(reopened.runtime_id), runtime);
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_background_frames_before_next_prompt_keep_session_identity() {
        let fixture = Fixture::new().await;
        fixture
            .run("buffer-idle", "before-background")
            .await
            .unwrap();
        fixture.run("pure", "after-background").await.unwrap();
        let message = fixture
            .wait_event(|event| {
                event.event_type == "message.completed"
                    && event
                        .payload
                        .to_string()
                        .contains("background before next prompt")
            })
            .await;
        assert_eq!(message.payload["scope"], "session");
        assert!(message.payload.get("turnId").is_none());
        assert!(message.payload.pointer("/block/turnId").is_none());
        assert!(message.payload["messageId"]
            .as_str()
            .unwrap()
            .starts_with(message.payload["runtimeId"].as_str().unwrap()));
        let usage = fixture
            .wait_event(|event| event.event_type == "usage.updated")
            .await;
        assert_eq!(usage.payload["scope"], "message");
        assert_eq!(usage.payload["messageId"], message.payload["messageId"]);
        assert!(usage.payload.get("turnId").is_none());
        fixture.finish().await;
    }

    /// What the worker offers the supervisor, recorded instead of opening a
    /// turn, and the background work it reports lost.
    #[cfg(unix)]
    fn recorded_work() -> (
        super::super::types::TurnHandles,
        mpsc::UnboundedReceiver<ProviderWork>,
        mpsc::UnboundedReceiver<LostWork>,
    ) {
        let (offers, offered) = mpsc::unbounded_channel();
        let (losses, lost) = mpsc::unbounded_channel();
        let handle = ProviderWorkHandle::new(move |work| {
            let _ = offers.send(work);
            Box::pin(async { Ok(()) })
        })
        .with_lost(move |work| {
            let _ = losses.send(work);
            Box::pin(async {})
        });
        let handles = super::super::types::TurnHandles {
            provider_work: Some(handle),
            ..Default::default()
        };
        (handles, offered, lost)
    }

    #[cfg(unix)]
    fn adopting(token: &str) -> super::super::types::TurnHandles {
        super::super::types::TurnHandles {
            adopt: Some(token.to_owned()),
            ..Default::default()
        }
    }

    #[cfg(unix)]
    async fn pi_runtime_stopped(
        fixture: &Fixture,
    ) -> Option<crate::conversation::ConversationEvent> {
        fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap()
            .into_iter()
            .find(|event| {
                event.event_type == "provider.runtime" && event.payload["status"] == "stopped"
            })
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn background_subagents_keep_the_runtime_past_its_keepalive_until_reported() {
        let mut fixture = Fixture::new().await;
        Arc::get_mut(&mut fixture.driver).unwrap().idle_timeout = Duration::from_millis(200);
        fixture.run("bg-subagent", "launch").await.unwrap();
        // The turn ends waiting on the run it launched.
        let pending = fixture
            .wait_event(|event| {
                event.event_type == "provider.event"
                    && event.payload["providerMethod"] == "background_tasks_pending"
            })
            .await;
        assert_eq!(pending.payload["turnId"], "launch");
        let task = &pending.payload["metadata"]["tasks"][0];
        assert_eq!(task["taskId"], "bg-1");
        assert_eq!(task["toolUseId"], "bg-call");
        assert_eq!(task["description"], "Scan tests");
        assert_eq!(task["taskType"], "subagent");
        // It settles at 0.8 s, long past the 200 ms keepalive; Pi's own
        // report, with no turn to take it over, is journalled between turns.
        let report = fixture
            .wait_event(|event| {
                event.event_type == "message.completed"
                    && event.payload.to_string().contains("report")
            })
            .await;
        assert!(report.payload.get("turnId").is_none());
        let stopped = pi_runtime_stopped(&fixture).await;
        assert!(
            stopped.is_none_or(|stopped| stopped.sequence > report.sequence),
            "the runtime stopped before the subagent reported"
        );
        let stopped = fixture
            .wait_event(|event| {
                event.event_type == "provider.runtime" && event.payload["status"] == "stopped"
            })
            .await;
        assert_eq!(stopped.payload["reason"], "idle_timeout");
        assert_eq!(fixture.launches().await, 1);
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn pis_own_report_is_offered_and_adopted_as_a_provider_turn() {
        let mut fixture = Fixture::new().await;
        Arc::get_mut(&mut fixture.driver).unwrap().idle_timeout = Duration::from_millis(200);
        let (handles, mut offered, mut lost) = recorded_work();
        fixture
            .run_with("bg-subagent", "launch", handles)
            .await
            .unwrap();
        let work = tokio::time::timeout(Duration::from_secs(5), offered.recv())
            .await
            .expect("no provider turn offered")
            .unwrap();
        assert_eq!(
            work.trigger,
            json!({ "kind": "background_task", "taskIds": ["bg-1"], "taskType": "subagent",
                "summary": "Scan tests" })
        );
        let adopted = fixture
            .run_with("unused", "report-turn", adopting(&work.adoption))
            .await
            .unwrap();
        assert!(!adopted.cancelled);
        assert_ne!(adopted.stop_reason, "no_work");
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        // The notification and the report belong to the adopted turn.
        assert!(events.iter().any(|event| {
            event.event_type == "message.completed"
                && event.payload["turnId"] == "report-turn"
                && event.payload.to_string().contains("report")
        }));
        assert!(events.iter().any(|event| {
            event.event_type == "extension.message" && event.payload["turnId"] == "report-turn"
        }));
        // Nothing was sent for it.
        assert_eq!(fixture.commands("prompt").await, 1);
        // A stale token finds nothing to take over.
        let stale = fixture
            .run_with("unused", "stale-turn", adopting(&work.adoption))
            .await
            .unwrap();
        assert_eq!(stale.stop_reason, "no_work");
        fixture
            .wait_event(|event| {
                event.event_type == "provider.runtime" && event.payload["status"] == "stopped"
            })
            .await;
        // Everything was reported: nothing lost with the process.
        assert!(lost.try_recv().is_err());
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn pis_own_report_starting_before_the_settled_state_keeps_the_runtime() {
        // The background run settles and Pi starts its report before it
        // answers the turn's settled-state query, which then reads streaming:
        // the runtime stays, and the report is journalled between turns.
        let fixture = Fixture::new().await;
        fixture
            .run("bg-subagent-at-settle", "launch")
            .await
            .unwrap();
        fixture
            .wait_event(|event| {
                event.event_type == "message.completed"
                    && event.payload.get("turnId").is_none()
                    && event.payload.to_string().contains("report")
            })
            .await;
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "provider.runtime"
                && event.payload["status"] == "stopped"));
        fixture.run("pure", "next").await.unwrap();
        assert_eq!(fixture.launches().await, 1);
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_prompt_during_pis_own_run_follows_it_instead_of_failing() {
        let fixture = Fixture::new().await;
        tokio::fs::write(fixture.root.join("pi-own-run-wait"), b"")
            .await
            .unwrap();
        tokio::fs::write(fixture.root.join("pi-bg-delay"), b"0.1")
            .await
            .unwrap();
        fixture.run("bg-subagent", "launch").await.unwrap();
        fixture
            .wait_event(|event| {
                event.event_type == "extension.message"
                    && event.payload.pointer("/message/customType")
                        == Some(&json!("subagent-notification"))
            })
            .await;
        let result = fixture.run("later", "later-turn").await.unwrap();
        assert!(!result.cancelled);
        let commands = tokio::fs::read_to_string(fixture.root.join("pi-commands"))
            .await
            .unwrap();
        assert!(commands
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|command| command["type"] == "prompt"
                && command["message"] == "later"
                && command["streamingBehavior"] == "followUp"));
        fixture
            .wait_event(|event| {
                event.event_type == "message.completed"
                    && event.payload["turnId"] == "later-turn"
                    && event.payload.to_string().contains("after later")
            })
            .await;
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn background_work_past_its_hold_or_stopped_is_reported_lost() {
        let mut fixture = Fixture::new().await;
        {
            let driver = Arc::get_mut(&mut fixture.driver).unwrap();
            driver.idle_timeout = Duration::from_millis(200);
            driver.background_hold = Duration::from_millis(1500);
        }
        let (handles, _offered, mut lost) = recorded_work();
        fixture
            .run_with("bg-forever", "launch", handles)
            .await
            .unwrap();
        // Restarting would lose the run: maintenance is refused meanwhile.
        let (context, _) = fixture.turn_parts("unused", "unused").await;
        let (_cancel, receiver) = watch::channel(false);
        assert!(matches!(
            fixture
                .driver
                .compact_session(context, None, receiver)
                .await,
            Err(AppError::Conflict(_))
        ));
        let lost_work = tokio::time::timeout(Duration::from_secs(5), lost.recv())
            .await
            .expect("lost work not reported")
            .unwrap();
        assert_eq!(lost_work.task_ids, ["bg-1"]);
        assert_eq!(lost_work.reason, "expired");
        let stopped = pi_runtime_stopped(&fixture).await.unwrap();
        assert_eq!(stopped.payload["reason"], "idle_timeout");

        // Stopped by the user while the run goes on.
        let (handles, _offered, mut lost) = recorded_work();
        fixture
            .run_with("bg-forever", "again", handles)
            .await
            .unwrap();
        fixture
            .driver
            .shutdown_session_with_reason(&fixture.manifest.id, "user_closed")
            .await;
        let lost_work = tokio::time::timeout(Duration::from_secs(5), lost.recv())
            .await
            .expect("lost work not reported")
            .unwrap();
        assert_eq!(lost_work.reason, "stopped");
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_run_settling_while_the_turn_awaits_its_state_keeps_the_record_before_the_notice() {
        // The record and the notification arrive while the turn waits for its
        // settled-state answer: the record is held until then, and the
        // notification must not overtake it with only its preview.
        let fixture = Fixture::new().await;
        fixture
            .run("subagents-during-state", "settle-turn")
            .await
            .unwrap();
        let background = fixture
            .wait_event(|event| {
                event.event_type == "subagent.completed" && event.payload["subagentId"] == "bg-call"
            })
            .await;
        assert_eq!(background.payload["result"], "All tests found.");
        let enriched = fixture
            .wait_event(|event| {
                event.event_type == "subagent.updated"
                    && event.payload["subagentId"] == "bg-call"
                    && event.payload.pointer("/usage/total_tokens").is_some()
            })
            .await;
        assert!(enriched.payload.get("status").is_none());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_plugin_subagents_surface_as_subagent_runs_across_turn_boundaries() {
        let fixture = Fixture::new().await;
        fixture.run("subagents", "subagent-turn").await.unwrap();
        let background = fixture
            .wait_event(|event| {
                event.event_type == "subagent.completed" && event.payload["subagentId"] == "bg-call"
            })
            .await;
        // The launch's tool call identifies the run that settles between turns.
        assert_eq!(background.payload["agentId"], "bg-agent");
        assert_eq!(background.payload["result"], "All tests found.");
        let enriched = fixture
            .wait_event(|event| {
                event.event_type == "subagent.updated"
                    && event.payload["subagentId"] == "bg-call"
                    && event.payload.pointer("/usage/total_tokens").is_some()
            })
            .await;
        assert!(enriched.payload.get("status").is_none());
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        let runs: Vec<_> = events
            .iter()
            .filter(|event| event.event_type.starts_with("subagent."))
            .map(|event| {
                (
                    event.event_type.as_str(),
                    event.payload["subagentId"].as_str().unwrap_or(""),
                    event.payload["status"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            runs,
            [
                ("subagent.started", "agent-call", "running"),
                ("subagent.updated", "agent-call", "running"),
                ("subagent.completed", "agent-call", "completed"),
                ("subagent.started", "bg-call", "running"),
                ("subagent.updated", "bg-call", "running"),
                ("subagent.completed", "bg-call", "completed"),
                ("subagent.updated", "bg-call", ""),
            ]
        );
        let started = events
            .iter()
            .find(|event| event.event_type == "subagent.started")
            .unwrap();
        assert_eq!(started.payload["turnId"], "subagent-turn");
        assert_eq!(started.payload["title"], "Find auth");
        let launched = events
            .iter()
            .find(|event| {
                event.event_type == "subagent.updated" && event.payload["subagentId"] == "bg-call"
            })
            .unwrap();
        assert_eq!(launched.payload["outputFile"], "/tmp/bg-agent.output");
        // The record became subagent events; the notification stays visible.
        assert!(!events.iter().any(|event| {
            event.event_type == "provider.event"
                && event.payload["providerMethod"] == "entry_appended"
        }));
        assert!(events.iter().any(|event| {
            event.event_type == "extension.message"
                && event.payload.pointer("/message/customType")
                    == Some(&json!("subagent-notification"))
        }));
        // The Agent calls still render as tool cards.
        let agent_cards = events
            .iter()
            .filter(|event| {
                event.event_type == "tool.completed" && event.payload["toolName"] == "Agent"
            })
            .count();
        assert_eq!(agent_cards, 2);
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_task_tools_report_the_plan_and_carry_open_tasks_into_the_next_turn() {
        let fixture = Fixture::new().await;
        fixture.run("tasks", "tasks-turn").await.unwrap();
        fixture.run("normal", "open-turn").await.unwrap();
        fixture.run("tasks-finish", "finish-turn").await.unwrap();
        fixture.run("normal", "done-turn").await.unwrap();
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        let plans: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == "plan.updated")
            .map(|event| {
                let steps: Vec<_> = event.payload["steps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|step| {
                        format!(
                            "{}={}",
                            step["text"].as_str().unwrap(),
                            step["status"].as_str().unwrap()
                        )
                    })
                    .collect();
                (
                    event.payload["turnId"].as_str().unwrap_or("").to_owned(),
                    steps.join(", "),
                )
            })
            .collect();
        let plan = |turn: &str, steps: &str| (turn.to_owned(), steps.to_owned());
        // One snapshot per change (the refused update is none), the open
        // list again when the next turn starts, and nothing once all are done.
        assert_eq!(
            plans,
            [
                plan("tasks-turn", "Start the server=pending"),
                plan(
                    "tasks-turn",
                    "Start the server=pending, Run the matrix=pending"
                ),
                plan(
                    "tasks-turn",
                    "Start the server=in_progress, Run the matrix=pending"
                ),
                plan(
                    "open-turn",
                    "Start the server=in_progress, Run the matrix=pending"
                ),
                plan(
                    "finish-turn",
                    "Start the server=in_progress, Run the matrix=pending"
                ),
                plan(
                    "finish-turn",
                    "Start the server=completed, Run the matrix=pending"
                ),
                plan(
                    "finish-turn",
                    "Start the server=completed, Run the matrix=completed"
                ),
            ]
        );
        let first = events
            .iter()
            .find(|event| event.event_type == "plan.updated")
            .unwrap();
        assert_eq!(first.payload["provider"], "pi");
        assert_eq!(
            first.payload["plan"],
            json!([{ "id": "1", "subject": "Start the server", "status": "pending" }])
        );
        // Each snapshot follows the tool card that caused it.
        let position = |predicate: &dyn Fn(&crate::conversation::ConversationEvent) -> bool| {
            events.iter().position(predicate).unwrap()
        };
        assert!(
            position(&|event| event.event_type == "tool.completed"
                && event.payload["toolName"] == "TaskCreate")
                < position(&|event| event.event_type == "plan.updated")
        );
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_spawn_runs_surface_as_subagents_and_close_with_a_stopped_turn() {
        let fixture = Fixture::new().await;
        let (running, cancel) = fixture.start_cancellable("spawn-hold", "spawn-turn").await;
        fixture
            .wait_event(|event| {
                event.event_type == "subagent.updated"
                    && event.payload["subagentId"] == "spawn-open"
            })
            .await;
        cancel.send_replace(true);
        let result = tokio::time::timeout(Duration::from_secs(3), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(result.cancelled);
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        let runs: Vec<_> = events
            .iter()
            .filter(|event| event.event_type.starts_with("subagent."))
            .map(|event| {
                (
                    event.event_type.as_str(),
                    event.payload["subagentId"].as_str().unwrap_or(""),
                    event.payload["status"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            runs,
            [
                ("subagent.started", "spawn-done", "running"),
                ("subagent.updated", "spawn-done", "running"),
                ("subagent.completed", "spawn-done", "completed"),
                ("subagent.started", "spawn-open", "running"),
                ("subagent.updated", "spawn-open", "running"),
                ("subagent.cancelled", "spawn-open", "cancelled"),
            ]
        );
        let completed = events
            .iter()
            .find(|event| event.event_type == "subagent.completed")
            .unwrap();
        assert_eq!(completed.payload["result"], "child answer");
        assert_eq!(completed.payload["usage"]["total_tokens"], 15);
        let started = events
            .iter()
            .find(|event| event.event_type == "subagent.started")
            .unwrap();
        assert_eq!(started.payload["title"], "Child task spawn-done");
        assert_eq!(started.payload["turnId"], "spawn-turn");
        // The closure is journalled within the stopped turn.
        let cancelled = events
            .iter()
            .find(|event| event.event_type == "subagent.cancelled")
            .unwrap();
        assert_eq!(cancelled.payload["turnId"], "spawn-turn");
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_runtime_close_interrupts_stalled_catalog_with_pending_session_dialog() {
        let fixture = Fixture::new().await;
        fixture.run("stall-catalog", "catalog-stall").await.unwrap();
        let driver = fixture.driver.clone();
        let conversation_id = fixture.manifest.id.clone();
        let query = tokio::spawn(async move { driver.session_commands(&conversation_id).await });
        let dialog = fixture
            .wait_event(|event| event.event_type == "permission.requested")
            .await;
        assert_eq!(dialog.payload["scope"], "session");
        tokio::time::timeout(
            Duration::from_secs(2),
            fixture.driver.stop_runtime(&fixture.manifest.id),
        )
        .await
        .expect(
            "shutdown must interrupt a query even while its dialog pauses ordinary RPC deadlines",
        )
        .unwrap();
        assert!(query.await.unwrap().is_err());
        assert!(fixture
            .driver
            .session_commands(&fixture.manifest.id)
            .await
            .unwrap()
            .is_none());
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "permission.resolved"
                && event.payload["permissionId"] == dialog.payload["permissionId"]));
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_confirmed_abort_rejected_commands_and_invalid_frames_keep_runtime() {
        let fixture = Fixture::new().await;
        let (running, cancel) = fixture.start_cancellable("hold", "abort-me").await;
        fixture.running().await;
        let before = fixture
            .driver
            .session_commands(&fixture.manifest.id)
            .await
            .unwrap()
            .unwrap();
        cancel.send_replace(true);
        let result = tokio::time::timeout(Duration::from_secs(3), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(result.cancelled);
        let after = fixture
            .driver
            .session_commands(&fixture.manifest.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.runtime_id, after.runtime_id);
        assert!(fixture.run("rejected", "reject-me").await.is_err());
        fixture.run("pure", "after-reject").await.unwrap();
        assert_eq!(fixture.launches().await, 1);
        // A stray non-JSON line is reported on the turn instead of failing it.
        let (malformed, cancel) = fixture
            .start_cancellable("malformed", "invalid-frame")
            .await;
        let report = fixture
            .wait_event(|event| {
                event.event_type == "provider.event"
                    && event.payload.get("kind") == Some(&json!("invalid_line"))
            })
            .await;
        assert_eq!(report.payload["preview"], "not-json");
        assert_eq!(report.payload["turnId"], "invalid-frame");
        cancel.send_replace(true);
        let result = tokio::time::timeout(Duration::from_secs(3), malformed)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(result.cancelled);
        fixture.run("pure", "after-invalid-frame").await.unwrap();
        assert_eq!(fixture.launches().await, 1);
        let commands = tokio::fs::read_to_string(fixture.root.join("pi-commands"))
            .await
            .unwrap();
        let requests = commands
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            requests
                .iter()
                .filter(|item| item.get("message") == Some(&json!("malformed")))
                .count(),
            1,
            "uncertain prompts must not be replayed"
        );
        assert!(requests
            .iter()
            .any(|item| item.get("type") == Some(&json!("abort"))));
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn rpc_session_capacity_rejects_new_launch_without_evicting_existing_runtime() {
        use crate::conversation::{ConversationEventHub, ConversationManifest};
        let fixture = Fixture::new().await;
        fixture.run("pure", "protected").await.unwrap();
        let original = fixture
            .driver
            .session_commands(&fixture.manifest.id)
            .await
            .unwrap()
            .unwrap();
        let mut receivers = Vec::new();
        for index in 1..MAX_PI_SESSIONS {
            let (turns, turn_rx) = mpsc::channel(1);
            let (controls, control_rx) = mpsc::channel(1);
            let (requests, request_rx) = mpsc::channel(1);
            let (shutdown, _) = watch::channel(None);
            fixture.driver.sessions.lock().await.insert(
                format!("occupied-{index}"),
                PiSessionHandle {
                    turns,
                    controls,
                    requests,
                    shutdown,
                    stopping: Arc::default(),
                    background: Arc::default(),
                    runtime_id: format!("occupied-{index}"),
                    agent_mcp: None,
                    config_revision: None,
                },
            );
            receivers.push((turn_rx, control_rx, request_rx));
        }
        let manifest = fixture
            .store
            .create(ConversationManifest::new(
                ProviderKind::Pi,
                fixture.root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let context = DriverContext {
            provider_state: fixture.store.provider_state(&manifest.id).await.unwrap(),
            manifest: manifest.clone(),
            agent_mcp: None,
            instructions: None,
            handles: Default::default(),
        };
        let prompt = DriverPrompt {
            turn_id: "over-capacity".to_owned(),
            text: "pure".to_owned(),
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
        };
        let sink = DriverEventSink::new(
            fixture.store.clone(),
            ConversationEventHub::default(),
            fixture.permissions.clone(),
            &manifest.id,
        )
        .with_turn_id("over-capacity");
        let (_cancel, cancel) = watch::channel(false);
        let error = fixture
            .driver
            .run_turn(context, prompt, sink, cancel)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("32 live sessions"));
        assert_eq!(fixture.launches().await, 1);
        let still_running = fixture
            .driver
            .session_commands(&fixture.manifest.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still_running.runtime_id, original.runtime_id);
        fixture
            .driver
            .sessions
            .lock()
            .await
            .retain(|id, _| id == &fixture.manifest.id);
        drop(receivers);
        fixture.run("pure", "still-usable").await.unwrap();
        fixture.finish().await;
    }

    #[cfg(unix)]
    async fn wait_until_stopping(driver: &PiDriver, conversation_id: &str) -> PiSessionHandle {
        for _ in 0..300 {
            if let Some(handle) = driver.sessions.lock().await.get(conversation_id) {
                if handle.stopping.load(Ordering::Acquire) && !handle.turns.is_closed() {
                    return handle.clone();
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("Pi runtime never started stopping");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_turn_during_an_idle_stop_waits_and_reopens_the_session() {
        let mut fixture = Fixture::new().await;
        Arc::get_mut(&mut fixture.driver).unwrap().idle_timeout = Duration::from_millis(200);
        // The process ignores SIGTERM, so the stop holds for the graceful
        // window with the handle still registered.
        tokio::fs::write(fixture.root.join("pi-ignore-term"), b"")
            .await
            .unwrap();
        fixture.run("pure", "one").await.unwrap();
        let stopping = wait_until_stopping(&fixture.driver, &fixture.manifest.id).await;
        // A turn already queued when the worker began stopping is handed back
        // unstarted rather than dropped.
        let (context, prompt) = fixture.turn_parts("pure", "queued").await;
        let (_cancel, cancel) = watch::channel(false);
        let (result, reply) = oneshot::channel();
        stopping
            .turns
            .send(PiTurnRequest {
                context,
                prompt,
                cancel,
                sink: None,
                result,
            })
            .await
            .unwrap();
        // A new turn waits for the stop instead of failing.
        let next = fixture.start("pure", "two").await;
        match tokio::time::timeout(Duration::from_secs(10), reply)
            .await
            .unwrap()
            .unwrap()
        {
            PiTurnReply::NotStarted { turn, retry, .. } => {
                assert!(retry);
                assert_eq!(turn.1.turn_id, "queued");
            }
            PiTurnReply::Finished(result) => panic!("queued turn ran: {result:?}"),
        }
        tokio::time::timeout(Duration::from_secs(15), next)
            .await
            .expect("turn after idle stop hung")
            .unwrap()
            .unwrap();
        assert_eq!(fixture.launches().await, 2);
        tokio::fs::remove_file(fixture.root.join("pi-ignore-term"))
            .await
            .unwrap();
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn closing_a_session_while_its_process_spawns_stops_the_new_runtime() {
        let mut fixture = Fixture::new().await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        Arc::get_mut(&mut fixture.driver).unwrap().spawn_gate = Some(gate.clone());
        let turn = fixture.start("pure", "one").await;
        for _ in 0..300 {
            if fixture
                .driver
                .starting
                .lock()
                .unwrap()
                .contains_key(&fixture.manifest.id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let driver = fixture.driver.clone();
        let conversation_id = fixture.manifest.id.clone();
        let stop = tokio::spawn(async move { driver.stop_runtime(&conversation_id).await });
        for _ in 0..300 {
            let recorded = fixture
                .driver
                .starting
                .lock()
                .unwrap()
                .get(&fixture.manifest.id)
                .is_some_and(|pending| pending.close_reason.is_some());
            if recorded {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!stop.is_finished(), "close returned before the spawn ended");
        gate.add_permits(1);
        let error = tokio::time::timeout(Duration::from_secs(10), turn)
            .await
            .expect("turn hung")
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("closing"), "{error}");
        let stopped = tokio::time::timeout(Duration::from_secs(10), stop)
            .await
            .expect("close hung")
            .unwrap()
            .unwrap();
        assert!(stopped["runtimeId"].is_string(), "{stopped}");
        assert!(fixture.driver.sessions.lock().await.is_empty());
        fixture
            .wait_event(|event| {
                event.event_type == "provider.runtime"
                    && event.payload.get("reason") == Some(&json!("user_closed"))
            })
            .await;
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn prewarm_reopens_runtime_when_agent_mcp_changes() {
        use crate::conversation::ConversationEventHub;
        let fixture = Fixture::new().await;
        let ssh = crate::ssh::tests::fixture("Host web\n").await;
        let agent_mcp = crate::agent_mcp::tests::registry(ssh.service.clone(), &fixture.root).await;
        ssh.service.set_agent_access("web", true).await.unwrap();
        let launch = agent_mcp.launch(&fixture.manifest.id).await.unwrap();
        assert!(launch.pi_extension.is_file());
        let make_sink = |turn_id: &str| {
            DriverEventSink::new(
                fixture.store.clone(),
                ConversationEventHub::default(),
                fixture.permissions.clone(),
                &fixture.manifest.id,
            )
            .with_turn_id(turn_id)
        };

        // Prewarm before MCP is attached to the context.
        let (prewarm_context, prewarm_settings) = fixture.turn_parts("pure", "warm").await;
        let sink = make_sink("warm").muted();
        assert_eq!(
            fixture
                .driver
                .prewarm(prewarm_context, prewarm_settings, sink)
                .await
                .unwrap(),
            ProviderPrewarm::Warmed
        );
        fixture
            .driver
            .session_commands(&fixture.manifest.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fixture.launches().await, 1);

        // A turn whose context now carries `agent_mcp` closes the prewarmed
        // process and respawns `pi` with `-e <todex-pi-mcp.mjs>` and env.
        let (mut turn_context, turn_prompt) = fixture.turn_parts("pure", "turn-1").await;
        turn_context.agent_mcp = Some(launch.clone());
        let spec = fixture.driver.launch(&turn_context, &turn_prompt).unwrap();
        assert!(spec.args.windows(2).any(|pair| {
            pair[0] == "-e" && pair[1] == launch.pi_extension.display().to_string()
        }));
        assert!(spec.env.contains_key(crate::agent_mcp::PI_SERVERS_ENV));

        let (_cancel, cancel) = watch::channel(false);
        fixture
            .driver
            .run_turn(
                turn_context.clone(),
                turn_prompt,
                make_sink("turn-1"),
                cancel,
            )
            .await
            .unwrap();
        assert_eq!(fixture.launches().await, 2);

        // A second turn with the same `agent_mcp` reuses the running process.
        let (mut second_context, second_prompt) = fixture.turn_parts("pure", "turn-2").await;
        second_context.agent_mcp = Some(launch);
        let (_cancel, cancel) = watch::channel(false);
        fixture
            .driver
            .run_turn(second_context, second_prompt, make_sink("turn-2"), cancel)
            .await
            .unwrap();
        assert_eq!(fixture.launches().await, 2);
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn reopens_runtime_when_config_revision_changes() {
        use crate::conversation::ConversationEventHub;
        let fixture = Fixture::new().await;
        let make_sink = |turn_id: &str| {
            DriverEventSink::new(
                fixture.store.clone(),
                ConversationEventHub::default(),
                fixture.permissions.clone(),
                &fixture.manifest.id,
            )
            .with_turn_id(turn_id)
        };
        let (ctx1, prompt1) = fixture.turn_parts("pure", "turn-1").await;
        let (_c1, c1) = watch::channel(false);
        fixture
            .driver
            .run_turn(ctx1, prompt1, make_sink("turn-1"), c1)
            .await
            .unwrap();
        assert_eq!(fixture.launches().await, 1);

        // An unrelated provider's config change must not restart Pi's resident process.
        crate::agent_providers::bump_config_revision_for(ProviderKind::ClaudeCode);
        let (ctx_unrelated, prompt_unrelated) = fixture.turn_parts("pure", "turn-unrelated").await;
        let (_cu, cu) = watch::channel(false);
        fixture
            .driver
            .run_turn(
                ctx_unrelated,
                prompt_unrelated,
                make_sink("turn-unrelated"),
                cu,
            )
            .await
            .unwrap();
        assert_eq!(fixture.launches().await, 1);

        // Pi's own config revision change restarts its idle resident process.
        crate::agent_providers::bump_config_revision_for(ProviderKind::Pi);
        let (ctx2, prompt2) = fixture.turn_parts("pure", "turn-2").await;
        let (_c2, c2) = watch::channel(false);
        fixture
            .driver
            .run_turn(ctx2, prompt2, make_sink("turn-2"), c2)
            .await
            .unwrap();
        assert_eq!(fixture.launches().await, 2);
        fixture.finish().await;
    }

    #[cfg(unix)]
    impl Fixture {
        /// Starts a Plan-mode turn planning with `fixture/planner`; an
        /// approval goes on with `execute`.
        async fn start_plan(
            &self,
            turn: &str,
            execute: Option<&str>,
        ) -> (
            tokio::task::JoinHandle<Result<DriverTurnResult, AppError>>,
            watch::Sender<bool>,
        ) {
            use crate::conversation::ConversationEventHub;
            let (context, mut prompt) = self.turn_parts("plan", turn).await;
            prompt.work_mode = Some("plan".to_owned());
            prompt.model = Some("fixture/planner".to_owned());
            prompt.reasoning_effort = Some("high".to_owned());
            prompt.after_plan = execute.map(|model| AfterPlan {
                model: model.to_owned(),
                reasoning_effort: Some("low".to_owned()),
                permission_mode: "full-access".to_owned(),
            });
            let sink = DriverEventSink::new(
                self.store.clone(),
                ConversationEventHub::default(),
                self.permissions.clone(),
                &self.manifest.id,
            )
            .with_turn_id(turn);
            let (cancel, receiver) = watch::channel(false);
            let driver = self.driver.clone();
            let task =
                tokio::spawn(async move { driver.run_turn(context, prompt, sink, receiver).await });
            (task, cancel)
        }

        /// Answers the review of `plan` once it is asked for.
        async fn review(&self, plan: &str, outcome: PermissionOutcome, data: Option<Value>) {
            let event = self
                .wait_event(|event| {
                    event.event_type == "permission.requested"
                        && event.payload["details"]["plan"] == plan
                })
                .await;
            assert_eq!(event.payload["kind"], "plan");
            assert_eq!(event.payload["options"][0]["id"], "approve");
            self.permissions
                .resolve(
                    &self.manifest.id,
                    event.payload["permissionId"].as_str().unwrap(),
                    "test-device",
                    super::super::types::PermissionDecision {
                        outcome,
                        option_id: None,
                        data,
                    },
                )
                .await
                .unwrap();
        }

        /// What the fixture was sent, in order: gate commands, prompts, model
        /// and level switches, and answers to plan reviews.
        async fn plan_exchange(&self) -> Vec<String> {
            tokio::fs::read_to_string(self.root.join("pi-commands"))
                .await
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter_map(|command| {
                    let text = |key: &str| command[key].as_str().unwrap_or_default().to_owned();
                    match command["type"].as_str()? {
                        "prompt" => Some(text("message")),
                        "set_model" => Some(format!("model {}", text("modelId"))),
                        "set_thinking_level" => Some(format!("level {}", text("level"))),
                        "extension_ui_response" => Some(
                            serde_json::from_str::<Value>(&text("value"))
                                .ok()
                                .and_then(|answer| answer["decision"].as_str().map(str::to_owned))
                                .unwrap_or_else(|| "cancelled".to_owned()),
                        ),
                        _ => None,
                    }
                })
                .collect()
        }

        async fn handoffs(&self) -> Vec<Value> {
            self.store
                .complete_history(&self.manifest.id)
                .await
                .unwrap()
                .into_iter()
                .filter(|event| event.payload["providerMethod"] == "plan_handoff")
                .map(|event| event.payload)
                .collect()
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn an_approved_plan_switches_to_the_execute_model_before_pi_goes_on() {
        let fixture = Fixture::new().await;
        let (turn, _cancel) = fixture
            .start_plan("plan-turn", Some("fixture/executor"))
            .await;
        fixture
            .review(
                "Plan v1",
                PermissionOutcome::RejectOnce,
                Some(json!({ "feedback": "Add tests" })),
            )
            .await;
        fixture
            .review("Plan v2", PermissionOutcome::AllowOnce, None)
            .await;
        turn.await.unwrap().unwrap();
        assert_eq!(
            fixture.plan_exchange().await,
            [
                "model planner",
                "level high",
                "/todex-plan on",
                "plan",
                "reject",
                "model executor",
                "level low",
                "approve",
            ]
        );
        let commands = tokio::fs::read_to_string(fixture.root.join("pi-commands"))
            .await
            .unwrap();
        assert!(commands.contains("Add tests"));
        let handoffs = fixture.handoffs().await;
        assert_eq!(handoffs.len(), 1);
        assert_eq!(handoffs[0]["provider"], "pi");
        assert_eq!(handoffs[0]["turnId"], "plan-turn");
        assert_eq!(handoffs[0]["metadata"]["applied"], "now", "{}", handoffs[0]);
        assert_eq!(handoffs[0]["metadata"]["model"], "fixture/executor");
        // The turn ends on the execute settings.
        let configuration = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap()
            .into_iter()
            .rfind(|event| event.event_type == "turn.configuration")
            .unwrap();
        assert_eq!(
            configuration.payload["requested"]["model"],
            "fixture/executor"
        );
        assert_eq!(
            configuration.payload["effective"]["model"],
            "fixture/executor"
        );
        // The gate is already open, and the process is kept.
        fixture.run("normal", "implement-turn").await.unwrap();
        assert_eq!(fixture.plan_exchange().await.last().unwrap(), "normal");
        assert_eq!(fixture.launches().await, 1);
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_refused_execute_model_leaves_the_implementation_to_the_next_prompt() {
        let fixture = Fixture::new().await;
        let (turn, _cancel) = fixture
            .start_plan("plan-turn", Some("fixture/reject"))
            .await;
        fixture
            .review("Plan v1", PermissionOutcome::AllowOnce, None)
            .await;
        turn.await.unwrap().unwrap();
        let handoffs = fixture.handoffs().await;
        assert_eq!(handoffs.len(), 1);
        assert_eq!(handoffs[0]["metadata"]["applied"], "next_turn");
        assert!(handoffs[0]["metadata"]["reason"]
            .as_str()
            .unwrap()
            .contains("fixture rejected model"));
        assert_eq!(
            fixture.plan_exchange().await.last().unwrap(),
            "approve_later"
        );
        fixture.run("normal", "implement-turn").await.unwrap();
        assert!(fixture
            .plan_exchange()
            .await
            .ends_with(&["/todex-plan off".to_owned(), "normal".to_owned()]));
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_plan_without_after_plan_goes_on_with_its_own_model() {
        let fixture = Fixture::new().await;
        let (turn, _cancel) = fixture.start_plan("plan-turn", None).await;
        fixture
            .review("Plan v1", PermissionOutcome::AllowOnce, None)
            .await;
        turn.await.unwrap().unwrap();
        assert!(fixture.handoffs().await.is_empty());
        assert_eq!(
            fixture.plan_exchange().await,
            [
                "model planner",
                "level high",
                "/todex-plan on",
                "plan",
                "approve"
            ]
        );
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn cancelling_a_turn_withdraws_its_plan_review() {
        let fixture = Fixture::new().await;
        let (turn, cancel) = fixture
            .start_plan("plan-turn", Some("fixture/executor"))
            .await;
        fixture
            .wait_event(|event| event.event_type == "permission.requested")
            .await;
        cancel.send_replace(true);
        let result = tokio::time::timeout(Duration::from_secs(5), turn)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(result.cancelled);
        fixture
            .wait_event(|event| event.event_type == "permission.resolved")
            .await;
        assert!(fixture.handoffs().await.is_empty());
        assert!(fixture
            .plan_exchange()
            .await
            .contains(&"cancelled".to_owned()));
        // The next plan turn finds the gate still closed.
        let (turn, _cancel) = fixture.start_plan("second-plan", None).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        fixture
            .wait_event(|event| {
                event.event_type == "permission.requested"
                    && event.payload["turnId"] == "second-plan"
            })
            .await;
        turn.abort();
        let gates = fixture.plan_exchange().await;
        assert_eq!(
            gates
                .iter()
                .filter(|line| line.starts_with("/todex-plan"))
                .count(),
            1
        );
        fixture.finish().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_plan_prompt_is_not_sent_without_the_plan_extension() {
        let fixture = Fixture::new().await;
        tokio::fs::write(fixture.root.join("pi-no-plan-extension"), b"")
            .await
            .unwrap();
        let (turn, _cancel) = fixture.start_plan("plan-turn", None).await;
        let error = turn.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("plan extension"), "{error}");
        assert_eq!(
            fixture.plan_exchange().await,
            ["model planner", "level high"]
        );
        fixture.finish().await;
    }

    #[tokio::test]
    async fn the_plan_command_stays_out_of_the_catalog() {
        let commands = pi_commands(&json!({"data":{"commands":[
            {"name":"todex-plan","source":"extension"},
            {"name":"review","source":"extension"},
        ]}}))
        .await
        .unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].name, "review");
    }
}
