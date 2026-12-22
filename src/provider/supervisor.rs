use crate::time::TimestampExt;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use jiff::Timestamp;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::{watch, RwLock};
use tokio::time::{sleep, Duration, Instant};
use uuid::Uuid;

use crate::agent_mcp::{AgentMcp, AgentMcpLaunch};
use crate::catalog::CatalogService;
use crate::config::Config;
use crate::conversation::{
    control_mac, encrypted_content, seal_request_snapshot, ControlOutcome, ConversationEventHub,
    ConversationManifest, ConversationReplay, ConversationStatus, ConversationStore, ProviderKind,
    ProviderState, ReplayDetail, UserMessagePage, CONVERSATION_TERMINAL_EVENTS,
    TURN_TERMINAL_EVENTS,
};
use crate::error::AppError;
use crate::history_keys::FingerprintKey;
use crate::mcp;
use crate::workspace_paths::validate_workspace_directory_text;
use crate::workspace_store::stable_workspace_id;

use super::acp::AcpDriver;
use super::claude::ClaudeDriver;
use super::cli_manager::{CliLocks, CliPermits, ManagedCli};
use super::codex::CodexDriver;
use super::grok::GrokBuildDriver;
use super::pi::PiDriver;
use super::process::same_executable;
use super::profile::{profile, McpInjection, SkillInjection};
#[cfg(all(test, unix))]
use super::types::ProviderDescriptor;
use super::types::{
    DriverContext, DriverEventSink, DriverPrompt, DriverPromptContent, DriverSkill,
    DriverTurnResult, ForkPoint, GoalRequest, ImageInputMode, PermissionBroker, PermissionDecision,
    PermissionOutcome, ProviderActivity, ProviderCommandDescriptor, ProviderControl,
    ProviderDriver, ProviderImageInputCapability, ProviderModelDescriptor, ProviderSnapshot,
    ProviderWork, ProviderWorkHandle, TurnHandles, TurnModeHandle,
};

mod checkpoints;
mod controls;
mod follow_ups;
mod history_cleanup;
mod lifecycle;
mod prewarm;
mod recovery;

pub use checkpoints::RollbackMode;
pub use follow_ups::FollowUpAddOutcome;
pub(crate) use history_cleanup::{
    plan_policy_deletions, CleanupSkip, NativeSessionRef, PolicyCandidate, PolicyRule,
};
pub use history_cleanup::{CleanupReport, CleanupThresholds};
#[cfg(all(test, unix))]
use lifecycle::{compose_prompt_with_skills, provider_prompt_text};
use lifecycle::{
    fingerprint_file, prepare_prompt_content, turn_runs_cli, validate_owner_id,
    RequestFileFingerprint,
};

fn prompt_fingerprint(prompt: &ConversationPrompt) -> Result<String, AppError> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(prompt)?)))
}

/// Whether a recorded `requestFingerprint` is `fingerprint`: the plain
/// SHA-256 written while history encryption was off, or its MAC written
/// while it was on (`docs/history-encryption.md` §5.2).
fn fingerprint_matches(recorded: &str, fingerprint: &str, key: Option<&FingerprintKey>) -> bool {
    recorded == fingerprint || key.is_some_and(|key| key.mac(fingerprint) == recorded)
}

/// The `request` of `last-request.json`: the prompt, sealed with
/// [`seal_request_snapshot`] while history encryption is on (`key`) so the
/// file holds no plaintext prompt (§7).
fn saved_request(
    prompt: &ConversationPrompt,
    key: Option<&FingerprintKey>,
) -> Result<Value, AppError> {
    let mut snapshot = serde_json::to_value(prompt)?;
    if let Some(key) = key {
        seal_request_snapshot(&mut snapshot, key);
    }
    Ok(snapshot)
}

/// The user `message.created` payload. While the request snapshot is sealed
/// the backend cannot read the request back, so the encrypted payload also
/// carries it as `retryRequest` — the trimmed `text` and the original
/// `content` items — for a client to decrypt and return with
/// `conversation.retry` (`docs/history-encryption.md` §7). Summaries drop it.
fn user_message_payload(
    turn_id: &str,
    client_request_id: Option<&str>,
    request_fingerprint: &str,
    user_text: &str,
    sealed_request: Option<&ConversationPrompt>,
) -> Value {
    let mut payload = json!({
        "turnId": turn_id,
        "clientRequestId": client_request_id,
        "requestFingerprint": request_fingerprint,
        "role": "user",
        "content": user_text,
    });
    if let Some(request) = sealed_request {
        payload[crate::conversation::RETRY_REQUEST_KEY] = json!({
            "text": request.text.trim(),
            "content": request.content,
        });
    }
    payload
}

/// The content a retry of a sealed request runs with. The snapshot keeps
/// only the file references plus a `contentMac` over the inline items
/// (`text` / `image`, see [`seal_request_snapshot`]), so the client returns
/// the original items from the decrypted `retryRequest`: their inline part
/// must match `contentMac` and their file part the kept references.
/// Without them only a request that had no inline items can be retried.
fn retry_content_checked(
    saved: &Value,
    supplied: Option<Vec<PromptContentRef>>,
    key: &FingerprintKey,
) -> Result<Vec<PromptContentRef>, AppError> {
    let kept = saved.get("content").cloned().unwrap_or_else(|| json!([]));
    let content_mac = saved.get("contentMac").and_then(Value::as_str);
    let Some(content) = supplied else {
        if content_mac.is_some() {
            return Err(AppError::Conflict(
                "This request had inline text or images; retry needs the original content items from the decrypted message."
                    .to_owned(),
            ));
        }
        return Ok(serde_json::from_value(kept)?);
    };
    let items = match serde_json::to_value(&content)? {
        Value::Array(items) => items,
        _ => Vec::new(),
    };
    let (inline, files): (Vec<Value>, Vec<Value>) = items.into_iter().partition(|item| {
        matches!(
            item.get("type").and_then(Value::as_str),
            Some("text" | "image")
        )
    });
    let inline_matches = match content_mac {
        Some(mac) => key.mac(&Value::Array(inline).to_string()) == mac,
        None => inline.is_empty(),
    };
    if !inline_matches || Value::Array(files) != kept {
        return Err(AppError::Conflict(
            "content is not the content of the request being retried".to_owned(),
        ));
    }
    Ok(content)
}

fn retry_prompt_required() -> AppError {
    AppError::InvalidRequest(
        "conversation.retry needs `prompt` (the decrypted text of the request) while history is end-to-end encrypted".to_owned(),
    )
}

fn control_failure_event(error: &AppError) -> &'static str {
    match error {
        AppError::InvalidRequest(_) | AppError::Unsupported(_) => "control.rejected",
        AppError::Conflict(message)
            if ![
                "timeout",
                "timed out",
                "unknown",
                "not confirmed",
                "could not be confirmed",
            ]
            .iter()
            .any(|fragment| message.to_ascii_lowercase().contains(fragment)) =>
        {
            "control.rejected"
        }
        _ => "control.unknown",
    }
}

const MAX_PROMPT_BYTES: usize = 512 * 1024;
const MAX_PROMPT_CONTENT_ITEMS: usize = 16;
const MAX_PROMPT_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// How long after its last event a conversation may still hold background
/// work in a provider process: Claude Code keeps it up to 6 h past a turn.
const BACKGROUND_WORK_HORIZON_HOURS: i64 = 7;
/// How often an idle turn with a pending permission dialog is rechecked.
const IDLE_WATCHDOG_RECHECK: Duration = Duration::from_secs(5);
/// How long an idle-stopped driver may take to honor cancellation.
const IDLE_TURN_STOP_GRACE: Duration = Duration::from_secs(30);
/// Backoff between attempts to journal a turn's terminal event.
const TERMINAL_EVENT_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(500),
    Duration::from_secs(2),
];

/// Runs `attempt(0)`, then one retry per delay while it fails, and returns
/// the last error once the delays are exhausted.
async fn retry_with_backoff<F, Fut>(delays: &[Duration], mut attempt: F) -> Result<(), AppError>
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = Result<(), AppError>>,
{
    let mut index = 0;
    loop {
        let error = match attempt(index).await {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        let Some(delay) = delays.get(index) else {
            return Err(error);
        };
        tracing::warn!(error = %error, attempt = index + 1, retry_in_ms = delay.as_millis() as u64, "retrying terminal turn event");
        sleep(*delay).await;
        index += 1;
    }
}

fn idle_timeout_message(limit: Duration) -> String {
    let seconds = limit.as_secs();
    let span = if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{} minutes", seconds / 60)
    } else {
        format!("{:.1} seconds", limit.as_secs_f64())
    };
    format!("The provider produced no output for {span}; the turn was stopped.")
}

/// The failure code and message for a driver task that did not return.
fn driver_task_failure(error: tokio::task::JoinError) -> (&'static str, String) {
    if !error.is_panic() {
        return (
            "PROVIDER_TASK_CANCELLED",
            "The provider driver task was cancelled before it finished.".to_owned(),
        );
    }
    let panic = error.into_panic();
    let detail = panic
        .downcast_ref::<&str>()
        .map(|detail| (*detail).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no panic message".to_owned());
    (
        "PROVIDER_PANIC",
        format!("The provider driver crashed: {detail}")
            .chars()
            .take(1000)
            .collect(),
    )
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptSkillRef {
    pub resource_id: String,
    pub name: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationPrompt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_mode: Option<String>,
    #[serde(default)]
    pub client_request_id: Option<String>,
    pub text: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub skills: Vec<PromptSkillRef>,
    pub content: Vec<PromptContentRef>,
    pub permission_profile: Option<String>,
    pub sandbox_mode: Option<String>,
    pub approval_policy: Option<String>,
    /// Plan-mode Claude and Pi prompts: what to switch to once the plan is approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_plan: Option<super::types::AfterPlan>,
    /// Implement-mode Claude prompts: the plan settings Claude switches to if
    /// it enters Plan mode on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replan: Option<super::types::Replan>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum PromptContentRef {
    Text {
        text: String,
    },
    LocalImage {
        path: PathBuf,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType", alias = "mime_type")]
        mime_type: String,
    },
    File {
        path: PathBuf,
        #[serde(default)]
        name: Option<String>,
    },
}

#[derive(Clone)]
pub struct DriverRegistry {
    drivers: Arc<BTreeMap<ProviderKind, Arc<dyn ProviderDriver>>>,
}

impl DriverRegistry {
    pub fn new(config: &Config) -> Self {
        let drivers: BTreeMap<ProviderKind, Arc<dyn ProviderDriver>> = BTreeMap::from([
            (
                ProviderKind::Acp,
                Arc::new(AcpDriver::new(&config.agent)) as Arc<dyn ProviderDriver>,
            ),
            (
                ProviderKind::Codex,
                Arc::new(CodexDriver::new(&config.agent)) as Arc<dyn ProviderDriver>,
            ),
            (
                ProviderKind::Pi,
                Arc::new(PiDriver::new(&config.agent, &config.data_dir)) as Arc<dyn ProviderDriver>,
            ),
            (
                ProviderKind::ClaudeCode,
                Arc::new(ClaudeDriver::new(&config.agent)) as Arc<dyn ProviderDriver>,
            ),
            (
                ProviderKind::GrokBuild,
                Arc::new(GrokBuildDriver::new(&config.agent)) as Arc<dyn ProviderDriver>,
            ),
            (
                ProviderKind::Devin,
                Arc::new(super::devin::DevinDriver::new(&config.agent)) as Arc<dyn ProviderDriver>,
            ),
            (
                ProviderKind::Opencode,
                Arc::new(super::opencode::OpencodeDriver::new(&config.agent))
                    as Arc<dyn ProviderDriver>,
            ),
            (
                ProviderKind::Antigravity,
                Arc::new(super::antigravity::AntigravityDriver::new(&config.agent))
                    as Arc<dyn ProviderDriver>,
            ),
            (
                ProviderKind::DeepseekHarness,
                Arc::new(super::deepseek_harness::DeepseekHarnessDriver::new(
                    &config.agent,
                    &config.data_dir,
                )) as Arc<dyn ProviderDriver>,
            ),
            (
                ProviderKind::Omp,
                Arc::new(super::omp::OmpDriver::new(&config.agent, &config.data_dir))
                    as Arc<dyn ProviderDriver>,
            ),
        ]);
        Self {
            drivers: Arc::new(drivers),
        }
    }

    #[cfg(all(test, unix))]
    pub fn descriptors(&self) -> Vec<ProviderDescriptor> {
        self.drivers().map(|driver| driver.descriptor()).collect()
    }

    /// Registered drivers in `ProviderKind` order.
    fn drivers(&self) -> impl Iterator<Item = &Arc<dyn ProviderDriver>> {
        ProviderKind::ALL
            .iter()
            .filter_map(|provider| self.drivers.get(provider))
    }

    pub fn driver(&self, provider: ProviderKind) -> Result<Arc<dyn ProviderDriver>, AppError> {
        self.drivers
            .get(&provider)
            .cloned()
            .ok_or_else(|| AppError::Unsupported(format!("provider {}", provider.as_str())))
    }
}

#[derive(Clone)]
pub struct ConversationSupervisor {
    config: Arc<Config>,
    store: ConversationStore,
    hub: ConversationEventHub,
    catalog: CatalogService,
    registry: DriverRegistry,
    permissions: PermissionBroker,
    active: Arc<DashMap<String, ActiveTurn>>,
    request_gates: Arc<DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    cli_execution_gate: Arc<RwLock<()>>,
    /// Per-CLI locks an install or upgrade holds; starts of a CLI take its
    /// lock shared before `cli_execution_gate`, so a start waiting on an
    /// upgrade holds nothing every other Agent needs.
    cli_locks: CliLocks,
    /// `[agent].provider_idle_timeout_minutes`; `None` disables the watchdog.
    provider_idle_timeout: Option<Duration>,
    /// SSH tools injected into provider sessions; `None` in bare test setups.
    agent_mcp: Option<AgentMcp>,
    /// Account-level quota snapshots mirrored from `quota.updated` events.
    quota: crate::quota_store::QuotaStore,
    /// Results of recently completed controls, by `(conversation, request
    /// id)`, so a retried control gets the original result while history is
    /// encrypted and the journal only holds it as ciphertext. In memory
    /// only: control results may carry prompt text.
    control_results: Arc<std::sync::Mutex<lru::LruCache<(String, String), Value>>>,
    /// Set once [`Self::shutdown_all`] starts: the follow-up queue no longer
    /// starts items, so nothing new runs while turns are being stopped.
    shutting_down: Arc<std::sync::atomic::AtomicBool>,
    /// Backend follow-up queues by conversation. In memory only: queued
    /// prompts are never written to disk, so a restart loses them and the
    /// updater waits while any queue holds an item.
    follow_up_queues: Arc<dashmap::DashMap<String, follow_ups::FollowUpQueue>>,
    /// Shortest wait before a rate-limit continuation runs (doubled per
    /// consecutive failed continuation). Tests shorten it.
    rate_limit_retry_floor: Duration,
    /// Prewarms in flight across conversations; see [`MAX_PREWARMS`].
    prewarms: Arc<tokio::sync::Semaphore>,
    /// The muted sink of each conversation's latest prewarm, registered
    /// before the provider is awaited. Its next turn takes it over (see
    /// [`DriverEventSink::hand_over`]): the events the provider sent while no
    /// turn ran are journalled with that turn, and later ones go to it.
    prewarm_sinks: Arc<dashmap::DashMap<String, DriverEventSink>>,
    /// Observer of turn ends and conversation removals; see
    /// [`ConversationHooks`].
    hooks: Arc<std::sync::RwLock<Option<Arc<dyn ConversationHooks>>>>,
    /// Per-turn workspace snapshots; see [`crate::checkpoints`].
    checkpoints: crate::checkpoints::Checkpoints,
    /// Conversations whose files were rolled back in place since their last
    /// turn: the next prompt tells the agent to re-read what it edits.
    restore_notes: Arc<DashMap<String, ()>>,
}

/// Told about conversation lifecycle events the supervisor itself does not
/// act on (agent calls cancel and delete a parent's children). Called
/// inline: implementations spawn anything that waits.
pub(crate) trait ConversationHooks: Send + Sync {
    /// A turn or operation of `conversation_id` ended with `terminal` (the
    /// terminal event type, e.g. `turn.cancelled`) and released it.
    fn turn_ended(&self, conversation_id: &str, terminal: &str);
    /// `manifest`'s conversation was removed (deleted, expired, cleaned up).
    fn conversation_removed(&self, manifest: &ConversationManifest);
}

/// Completed control results kept for retried requests.
const CONTROL_RESULT_CACHE: usize = 256;
/// Prewarms that may run at once; another is skipped as `busy`.
const MAX_PREWARMS: usize = 4;
/// How long a prewarm may take before its caller gets `timeout`; the
/// provider keeps preparing in the background.
const PREWARM_TIMEOUT: Duration = Duration::from_secs(30);

/// Result of [`ConversationSupervisor::cancel_owned`].
#[derive(Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The active turn was told to stop, or nothing was running and the
    /// request named no turn.
    Signalled,
    /// The request named a turn that is not the active one; nothing was
    /// signalled. Carries the turn that is running, if any.
    NotActive { active_turn_id: Option<String> },
}

/// A turn that is registered and journalled, ready to run its driver.
struct SpawnTurn {
    owner_id: String,
    turn_id: String,
    client_request_id: Option<String>,
    manifest: ConversationManifest,
    provider_state: ProviderState,
    agent_mcp: Option<AgentMcpLaunch>,
    effective_permissions: super::types::EffectivePermissionConfig,
    driver: Arc<dyn ProviderDriver>,
    prompt: DriverPrompt,
    cancel: watch::Receiver<bool>,
    /// See [`TurnHandles::adopt`].
    adopt: Option<String>,
    queued: Option<follow_ups::FollowUpItem>,
}

struct ActiveTurn {
    turn_id: String,
    cancel: watch::Sender<bool>,
    provider: ProviderKind,
    provider_profile: Option<String>,
}

struct ActiveTurnCleanup {
    active: Arc<DashMap<String, ActiveTurn>>,
    conversation_id: String,
    /// Set for prompt turns: their tool mode ends with them.
    agent_mcp: Option<AgentMcp>,
}

impl Drop for ActiveTurnCleanup {
    fn drop(&mut self) {
        // Before the turn stops being active, so the next turn's mode is
        // never cleared by this one.
        if let Some(agent_mcp) = &self.agent_mcp {
            agent_mcp.end_turn_mode(&self.conversation_id);
        }
        self.active.remove(&self.conversation_id);
    }
}

impl ConversationSupervisor {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(config: Arc<Config>, store: ConversationStore, hub: ConversationEventHub) -> Self {
        Self::new_with_execution_gate(config, store, hub, Arc::new(RwLock::new(())))
    }

    pub fn new_with_execution_gate(
        config: Arc<Config>,
        store: ConversationStore,
        hub: ConversationEventHub,
        cli_execution_gate: Arc<RwLock<()>>,
    ) -> Self {
        let catalog = CatalogService::new(config.clone());
        Self::new_with_catalog_and_gate(config, store, hub, catalog, cli_execution_gate)
    }

    fn new_with_catalog_and_gate(
        config: Arc<Config>,
        store: ConversationStore,
        hub: ConversationEventHub,
        catalog: CatalogService,
        cli_execution_gate: Arc<RwLock<()>>,
    ) -> Self {
        let provider_idle_timeout = match config.agent.provider_idle_timeout_minutes {
            0 => None,
            minutes => Some(Duration::from_secs(minutes.saturating_mul(60))),
        };
        let checkpoints = crate::checkpoints::Checkpoints::new(&config);
        Self {
            registry: DriverRegistry::new(&config),
            provider_idle_timeout,
            config,
            store,
            hub,
            catalog,
            permissions: PermissionBroker::default(),
            active: Arc::new(DashMap::new()),
            request_gates: Arc::new(DashMap::new()),
            cli_execution_gate,
            cli_locks: CliLocks::default(),
            agent_mcp: None,
            quota: crate::quota_store::QuotaStore::default(),
            control_results: Arc::new(std::sync::Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(CONTROL_RESULT_CACHE)
                    .expect("the control result cache is not empty"),
            ))),
            shutting_down: Arc::default(),
            follow_up_queues: Arc::default(),
            rate_limit_retry_floor: follow_ups::RATE_LIMIT_RETRY_FLOOR,
            prewarms: Arc::new(tokio::sync::Semaphore::new(MAX_PREWARMS)),
            prewarm_sinks: Arc::default(),
            hooks: Arc::default(),
            checkpoints,
            restore_notes: Arc::default(),
        }
    }

    fn control_results(&self) -> std::sync::MutexGuard<'_, lru::LruCache<(String, String), Value>> {
        self.control_results
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn remember_control_result(&self, conversation_id: &str, request_id: &str, result: &Value) {
        self.control_results().put(
            (conversation_id.to_owned(), request_id.to_owned()),
            result.clone(),
        );
    }

    fn control_result(&self, conversation_id: &str, request_id: &str) -> Option<Value> {
        self.control_results()
            .get(&(conversation_id.to_owned(), request_id.to_owned()))
            .cloned()
    }

    pub fn with_agent_mcp(mut self, agent_mcp: AgentMcp) -> Self {
        self.agent_mcp = Some(agent_mcp);
        self
    }

    /// Standing answers for permission requests (API key approval policies).
    pub fn set_permission_policy(&self, policy: Arc<dyn super::types::PermissionPolicy>) {
        self.permissions.set_policy(policy);
    }

    pub fn with_cli_locks(mut self, cli_locks: CliLocks) -> Self {
        self.cli_locks = cli_locks;
        self
    }

    /// The managed CLIs a `provider` (with ACP `profile`) runs.
    fn clis_for(&self, provider: ProviderKind, profile: Option<&str>) -> Vec<ManagedCli> {
        ManagedCli::ALL
            .into_iter()
            .filter(|cli| {
                turn_runs_cli(
                    &self.config.agent,
                    provider,
                    profile,
                    cli.provider_kind(),
                    cli.binary(&self.config),
                )
            })
            .collect()
    }

    /// Discovery runs the CLI; it is refused, not queued, while an install
    /// or upgrade replaces it.
    fn try_discovery_permits(
        &self,
        provider: ProviderKind,
        profile: Option<&str>,
    ) -> Result<(CliPermits, tokio::sync::RwLockReadGuard<'_, ()>), AppError> {
        let busy =
            || AppError::Conflict("CLI discovery is unavailable during an upgrade".to_owned());
        let clis = self
            .cli_locks
            .try_read(&self.clis_for(provider, profile))
            .ok_or_else(busy)?;
        let gate = self.cli_execution_gate.try_read().map_err(|_| busy())?;
        Ok((clis, gate))
    }

    /// Waits while the CLI is installed or upgraded, then for the shared gate.
    async fn start_permits(
        &self,
        provider: ProviderKind,
        profile: Option<&str>,
    ) -> (CliPermits, tokio::sync::RwLockReadGuard<'_, ()>) {
        let clis = self.cli_locks.read(&self.clis_for(provider, profile)).await;
        (clis, self.cli_execution_gate.read().await)
    }

    pub fn with_quota(mut self, quota: crate::quota_store::QuotaStore) -> Self {
        self.quota = quota;
        self
    }

    /// TodeX's MCP servers for a turn, when any is enabled and the provider
    /// can load MCP servers TodeX supplies. `child`: the conversation is an
    /// agent-call child, which gets no `todex_agents` (agents call agents
    /// one level deep).
    async fn agent_mcp_for(
        &self,
        provider: ProviderKind,
        conversation_id: &str,
        child: bool,
    ) -> Option<AgentMcpLaunch> {
        let agent_mcp = self.agent_mcp.as_ref()?;
        match profile(provider).mcp_injection {
            McpInjection::None => None,
            _ => agent_mcp.launch_for(conversation_id, child).await,
        }
    }

    /// The system prompt of an agent-call child started from an agent
    /// preset, for an agent that takes one at launch; read from the preset
    /// store on every launch, so it survives restarts and compaction. A
    /// preset deleted since, or one without a prompt, leaves the session
    /// without it.
    async fn session_instructions(
        &self,
        manifest: &ConversationManifest,
    ) -> Option<crate::agent_presets::SessionInstructions> {
        let preset = manifest.agent_preset.as_ref()?;
        if !crate::agent_presets::native_instructions(manifest.provider) {
            return None;
        }
        let store = crate::agent_presets::AgentPresetStore::new(&self.config.data_dir);
        let id = preset.id.clone();
        let found = tokio::task::spawn_blocking(move || {
            crate::agent_presets::get(&store, &id).map(|preset| (store, preset))
        })
        .await;
        match found {
            // An empty prompt launches the child without one, as if the
            // preset set none.
            Ok(Ok((store, Some(preset)))) if crate::agent_presets::has_system_prompt(&preset) => {
                Some(crate::agent_presets::SessionInstructions::of(
                    &store, &preset,
                ))
            }
            Ok(Ok((_, Some(_)))) => None,
            Ok(Ok((_, None))) => {
                tracing::info!(conversation = %manifest.id, preset = %preset.id, "the agent preset of this agent call was deleted; running without its system prompt");
                None
            }
            Ok(Err(error)) => {
                tracing::warn!(conversation = %manifest.id, %error, "cannot read the agent preset of this agent call");
                None
            }
            Err(error) => {
                tracing::warn!(conversation = %manifest.id, %error, "cannot read the agent preset of this agent call");
                None
            }
        }
    }

    /// TodeX's MCP servers for a turn of `manifest`. API key conversations
    /// get the provider's own tools only: TodeX's SSH, desktop and browser
    /// tools reach past the key's scope. Agent-call children get every
    /// server but `todex_agents`.
    async fn turn_agent_mcp(&self, manifest: &ConversationManifest) -> Option<AgentMcpLaunch> {
        if manifest.owner_id.starts_with(crate::api_keys::OWNER_PREFIX) {
            None
        } else {
            self.agent_mcp_for(
                manifest.provider,
                &manifest.id,
                manifest.parent_conversation_id.is_some(),
            )
            .await
        }
    }

    /// Taps `conversation_id`'s committed events in plaintext, in memory
    /// only; see [`crate::conversation::LiveTap`]. `CONFLICT` while another
    /// tap of it is live.
    pub(crate) fn live_tap(
        &self,
        conversation_id: &str,
        project: crate::conversation::TapProjection,
    ) -> Result<crate::conversation::LiveTap, AppError> {
        self.store.live_tap(conversation_id, project)
    }

    /// The terminal event `turn_id` of `conversation_id` journalled
    /// (`turn.completed`, ...), if any, from the journal digest.
    pub(crate) async fn turn_terminal(
        &self,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<Option<&'static str>, AppError> {
        self.store
            .digest(conversation_id, |digest| {
                crate::conversation::TURN_TERMINAL_EVENTS
                    .iter()
                    .copied()
                    .find(|terminal| digest.has_turn_terminal(turn_id, terminal) == Some(true))
            })
            .await
    }

    /// What a client whose window starts above them needs to show dialogs
    /// still waiting and the current goal: each permission the journal
    /// requested and never resolved, with its request's sequence and whether
    /// it can still be answered here, and the newest `goal.updated`'s
    /// sequence (`conversation.subscribe`'s `pendingPermissions` and
    /// `goalSequence`; docs/API.md).
    pub(crate) async fn subscribe_control_state(
        &self,
        conversation_id: &str,
    ) -> Result<(Vec<Value>, Option<u64>), AppError> {
        let (pending, goal) = self
            .store
            .digest(conversation_id, |digest| {
                (digest.pending_permissions(), digest.goal_updated())
            })
            .await?;
        let pending = pending
            .into_iter()
            .map(|(permission_id, context)| {
                let answerable = self.permissions.is_waiting(conversation_id, &permission_id);
                let mut entry = json!({ "permissionId": permission_id, "answerable": answerable });
                if let Some(sequence) = context.sequence {
                    entry["sequence"] = json!(sequence);
                }
                if let Some(scope) = context.scope.filter(|scope| !scope.is_null()) {
                    entry["scope"] = scope;
                }
                entry
            })
            .collect();
        Ok((pending, goal))
    }

    /// The conversation's running turn, if any.
    pub(crate) fn active_turn_id(&self, conversation_id: &str) -> Option<String> {
        self.active
            .get(conversation_id)
            .map(|turn| turn.turn_id.clone())
    }

    /// Installs the observer of turn ends and removals (agent calls).
    pub(crate) fn set_hooks(&self, hooks: Arc<dyn ConversationHooks>) {
        *self
            .hooks
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hooks);
    }

    fn hooks(&self) -> Option<Arc<dyn ConversationHooks>> {
        self.hooks
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    async fn revoke_agent_mcp(&self, conversation_id: &str) {
        if let Some(agent_mcp) = &self.agent_mcp {
            agent_mcp.revoke(conversation_id).await;
        }
    }

    /// Journals an event raised outside a provider stream (agent SSH tools),
    /// tagged with the running turn when there is one.
    pub(crate) async fn append_agent_event(
        &self,
        conversation_id: &str,
        event_type: &str,
        mut payload: Value,
    ) -> Result<(), AppError> {
        let turn_id = self
            .active
            .get(conversation_id)
            .map(|turn| turn.turn_id.clone());
        if let (Some(turn_id), Some(object)) = (turn_id, payload.as_object_mut()) {
            object.insert("turnId".to_owned(), Value::String(turn_id));
        }
        self.emit(conversation_id, event_type, payload).await
    }

    /// Journals that background work clients wait on (the tasks of a
    /// `background_tasks_pending` notice) is gone with its provider process.
    async fn journal_lost_work(
        &self,
        conversation_id: &str,
        provider: ProviderKind,
        task_ids: &[String],
        reason: &str,
    ) {
        let payload = json!({
            "provider": provider,
            "providerMethod": "background_tasks_ended",
            "metadata": { "taskIds": task_ids, "reason": reason },
        });
        if let Err(error) = self
            .append_agent_event(conversation_id, "provider.event", payload)
            .await
        {
            tracing::warn!(%conversation_id, %error, "could not journal lost background work");
        }
    }

    /// Asks the user from inside an agent tool call (outside any provider
    /// stream), tagged with the running turn. `allowed_devices` restricts who
    /// may answer. The turn's cancellation, or `cancel`, ends the request.
    /// Returns the decision and the device that answered.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn request_agent_permission(
        &self,
        conversation_id: &str,
        request_id: String,
        kind: &str,
        title: String,
        details: Value,
        options: Value,
        allowed_devices: Option<Vec<String>>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(PermissionDecision, String), AppError> {
        let turn = self
            .active
            .get(conversation_id)
            .map(|turn| (turn.turn_id.clone(), turn.cancel.subscribe()));
        let mut sink = DriverEventSink::new(
            self.store.clone(),
            self.hub.clone(),
            self.permissions.clone(),
            conversation_id,
        )
        .for_agent_call();
        // Either the turn or the caller cancelling ends the request.
        let (merged_tx, mut merged_rx) = watch::channel(false);
        let forward = tokio::spawn({
            let turn_cancel = turn.as_ref().map(|(_, cancel)| cancel.clone());
            async move {
                let turn_cancelled = async {
                    match turn_cancel {
                        Some(mut cancel) => {
                            while !*cancel.borrow_and_update() {
                                if cancel.changed().await.is_err() {
                                    std::future::pending::<()>().await;
                                }
                            }
                        }
                        None => std::future::pending().await,
                    }
                };
                let caller_cancelled = async {
                    while !*cancel.borrow_and_update() {
                        if cancel.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                };
                tokio::select! {
                    _ = turn_cancelled => {}
                    _ = caller_cancelled => {}
                }
                let _ = merged_tx.send(true);
            }
        });
        if let Some((turn_id, _)) = turn {
            sink = sink.with_turn_id(turn_id);
        }
        let result = match allowed_devices {
            Some(devices) => {
                sink.request_permission_on_devices(
                    request_id,
                    kind,
                    title,
                    details,
                    options,
                    devices,
                    &mut merged_rx,
                )
                .await
            }
            None => {
                sink.request_permission_answered(
                    request_id,
                    kind,
                    title,
                    details,
                    options,
                    &mut merged_rx,
                )
                .await
            }
        };
        forward.abort();
        result
    }

    /// Creates a conversation without the provider availability check.
    #[cfg(test)]
    pub(crate) async fn create_for_tests(
        &self,
        provider: ProviderKind,
        workspace: PathBuf,
    ) -> Result<ConversationManifest, AppError> {
        self.store
            .create(ConversationManifest::new(provider, workspace, None, None))
            .await
    }

    #[cfg(test)]
    pub(crate) async fn history_for_tests(
        &self,
        conversation_id: &str,
    ) -> Vec<crate::conversation::ConversationEvent> {
        self.store.plain_history_for_tests(conversation_id).await
    }
}

/// `INVALID_REQUEST` for an operation private conversations do not allow
/// (`what`: "forked", "compacted", "scheduled", …).
pub(crate) fn refuse_private(manifest: &ConversationManifest, what: &str) -> Result<(), AppError> {
    if manifest.ephemeral {
        return Err(AppError::InvalidRequest(format!(
            "private conversations cannot be {what}"
        )));
    }
    Ok(())
}

fn ensure_owner(manifest: &ConversationManifest, owner_id: &str) -> Result<(), AppError> {
    validate_owner_id(owner_id)?;
    if manifest.owner_id != owner_id {
        return Err(AppError::NotFound("conversation".to_owned()));
    }
    Ok(())
}

fn normalize_profile(
    provider: ProviderKind,
    requested: Option<String>,
    profiles: &[String],
) -> Result<Option<String>, AppError> {
    if !profile(provider).profile_required {
        if requested.is_some() {
            return Err(AppError::InvalidRequest(
                "providerProfile is only valid for ACP conversations".to_owned(),
            ));
        }
        return Ok(None);
    }

    let requested = requested
        .map(|profile| profile.trim().to_owned())
        .filter(|profile| !profile.is_empty())
        .or_else(|| (profiles.len() == 1).then(|| profiles[0].clone()))
        .ok_or_else(|| AppError::InvalidRequest("ACP providerProfile is required".to_owned()))?;
    if !profiles.contains(&requested) {
        return Err(AppError::InvalidRequest(format!(
            "ACP profile '{requested}' is not configured"
        )));
    }
    Ok(Some(requested))
}

#[cfg(all(test, unix))]
mod tests;
