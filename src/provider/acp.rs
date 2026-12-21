use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::{
    v1::{
        CancelNotification, ClientCapabilities, ClientSessionCapabilities, ContentBlock,
        ElicitationCapabilities, ElicitationFormCapabilities, ImageContent, Implementation,
        InitializeRequest, InitializeResponse, LoadSessionRequest, NewSessionRequest,
        NewSessionResponse, PermissionOption, PermissionOptionKind, PromptRequest, PromptResponse,
        RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
        SelectedPermissionOutcome, SessionConfigOption, SessionConfigOptionsCapabilities,
        SessionNotification, SetSessionConfigOptionResponse, TextContent,
    },
    ProtocolVersion,
};
use async_trait::async_trait;
use futures_util::FutureExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use crate::config::{AcpProfileConfig, AgentConfig};
use crate::conversation::ProviderKind;
use crate::error::AppError;

mod permission_details;

use self::permission_details::permission_details;
use super::antigravity::questions::QuestionForm;
use super::discovery::DiscoveryCache;
use super::process::{executable_available, provider_exit_error, CommandSpec, JsonLineProcess};
use super::profile::{
    CatalogProfile, ConfigHome, McpInjection, ProcessModel, ProviderProfile, SkillInjection,
};
use super::resident::{ResidentLaunch, ResidentSessions};
use super::rpc::{safe_error_text, FailureWording, RpcClient, RpcPeer};
use super::types::{
    DriverContext, DriverEventSink, DriverPrompt, DriverPromptContent, DriverTurnResult,
    ImageInputMode, PendingProviderControl, PermissionConfigCapabilities, PermissionOutcome,
    ProviderCapabilities, ProviderCommandDescriptor, ProviderControl, ProviderDescriptor,
    ProviderDriver, ProviderPrewarm,
};

/// Interactive authentication methods (for example browser PKCE) need enough
/// time for the user to approve the flow; key-based checks answer instantly.
pub(super) const INTERACTIVE_AUTH_TIMEOUT: Duration = Duration::from_secs(300);
/// Re-probe each ACP profile's `sessionCapabilities.fork` at most this often;
/// an upgraded agent picks up the capability without a daemon restart.
pub(super) const FORK_PROBE_TTL: Duration = Duration::from_secs(300);
/// Capability probes run on `/v2/providers` reads, so a stuck agent must not
/// stall the endpoint the way a normal control request may.
const FORK_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// What ACP supports and how TodeX adapts to it.
pub(super) const PROFILE: ProviderProfile = ProviderProfile {
    kind: ProviderKind::Acp,
    display_name: "ACP",
    permission_config: PermissionConfigCapabilities::unsupported(&["ask"]),
    native_fork: false,
    native_compact: false,
    native_resume: true,
    cancel: true,
    permissions: true,
    tool_events: true,
    native_skills: true,
    native_mcp: true,
    model_selection: false,
    image_input: false,
    image_input_mode: ImageInputMode::Profile,
    mcp_injection: McpInjection::AcpServers,
    skill_injection: SkillInjection::PromptText,
    profile_required: true,
    recovery_full_scan: false,
    // Profiles with `resident = false` start a process per turn instead.
    process_model: ProcessModel::Resident {
        idle: Some(Duration::from_secs(300)),
        max_sessions: 32,
    },
    discovery_cache_ttl: None,
    catalog: CatalogProfile::skills_only(
        ConfigHome {
            env: None,
            home_relative: ".agents",
        },
        ".agents/skills",
    ),
};

pub struct AcpDriver {
    profiles: BTreeMap<String, AcpProfileConfig>,
    /// Per-profile capability probe results (fork support and image
    /// prompts from one `initialize`), keyed by profile name. Populated by
    /// `refresh_control_capabilities`, `discover_image_input` and
    /// `fork_session`.
    probes: DiscoveryCache<String, ProfileProbe>,
    /// Conversations of `resident` profiles keep their agent process
    /// between turns.
    sessions: ResidentSessions,
}

/// What one profile's `initialize` response declares.
#[derive(Clone, Copy, Debug)]
struct ProfileProbe {
    fork: bool,
    /// `None` when the probe failed; image capability is then asked again
    /// so the caller sees the failure.
    image: Option<bool>,
}

impl ProfileProbe {
    const FAILED: Self = Self {
        fork: false,
        image: None,
    };

    fn from_initialize(initialize: &Value) -> Result<Self, AppError> {
        let response: InitializeResponse =
            serde_json::from_value(initialize.clone()).map_err(|error| {
                AppError::InvalidRequest(format!("invalid ACP initialize response: {error}"))
            })?;
        Ok(Self {
            fork: declares_session_fork(initialize),
            image: Some(response.agent_capabilities.prompt_capabilities.image),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct AcpRuntimeOptions {
    pub authenticate: bool,
    pub auth_method: Option<String>,
    pub auth_meta: Option<Value>,
    /// Overrides the control timeout while waiting for `authenticate`.
    pub auth_timeout: Option<Duration>,
    pub suppress_load_replay: bool,
    pub allow_cli_config_fallback: bool,
    pub request_ask_mode: bool,
    pub legacy_model_state: bool,
    pub snake_case_image_mime: bool,
    /// AGY resolves `session/prompt` before its background work is idle.
    pub native_idle: Option<Arc<super::antigravity::native_idle::NativeIdle>>,
}

impl AcpRuntimeOptions {
    /// Whether `authenticate` may wait for the user (a browser sign-in):
    /// exactly the launches given the extended [`INTERACTIVE_AUTH_TIMEOUT`],
    /// those without a headless credential.
    pub fn interactive_auth(&self) -> bool {
        self.authenticate && self.auth_timeout.is_some()
    }
}

/// How one ACP agent deviates from plain ACP. Each ACP-based driver declares
/// its own (`ACP_QUIRKS`); configured ACP profiles use [`GENERIC_ACP`].
#[derive(Clone, Copy)]
pub(super) struct AcpQuirks {
    /// Opts into `cognition.ai/subagent_*` markers on initialize and maps
    /// them to subagent events and tool ownership.
    pub subagents: bool,
    /// `auto`/`full-access` are approved client side instead of asking.
    pub client_side_approval: bool,
    /// Only `full-access` is approved client side; `auto` is a session mode
    /// the agent reviews itself, and what it asks goes to the user.
    pub full_access_approval: bool,
    /// Permission requests (their params) approved client side in every
    /// mode: TodeX's own MCP tools, which TodeX gates by mode itself.
    pub trusted_permission: Option<fn(&Value) -> bool>,
    /// The `mode` used when the requested `auto` is not offered by the
    /// session; the turn then runs as `ask` and says so.
    pub auto_mode_fallback: Option<&'static str>,
    /// A prompt response the agent reports as a normal end of turn although
    /// the turn failed (its error streamed as message text): the error, from
    /// the response and the end of the turn's message text.
    pub turn_error: Option<fn(&Value, &str) -> Option<String>>,
    /// Reattach with `session/resume` (no history replay) when advertised.
    pub prefer_resume: bool,
    /// A stored session the agent cannot load (held by another process or
    /// deleted) is replaced by a fresh one instead of failing the turn.
    pub recreate_unloadable_session: bool,
    /// Native requests for a live control; `None` when the agent has none.
    pub control_commands: Option<ControlCommands>,
    /// Where the prompt response reports turn usage.
    pub prompt_usage: PromptUsage,
    /// Extension notifications handled ahead of `session/update`.
    pub extension_updates: Option<ExtensionUpdates>,
    /// Malformed `session/update`s are journalled as provider events instead
    /// of failing the turn.
    pub lenient_updates: bool,
    /// `available_commands_update` announces the command catalog.
    pub command_updates: bool,
    /// `usage_update` reports usage while the turn runs.
    pub usage_updates: bool,
    /// `current_mode_update` confirms the session mode.
    pub mode_updates: bool,
    /// Agent-internal updates and notifications with this prefix are dropped.
    pub private_prefix: Option<&'static str>,
    /// Restricts authentication to methods that run without interaction;
    /// the hint tells the user how to sign in instead.
    pub headless_auth: Option<HeadlessAuth>,
    /// Config option id of the reasoning effort.
    pub effort_config: &'static str,
    /// The `mode` config option requested for a prompt.
    pub session_mode: Option<fn(&DriverPrompt) -> Option<&'static str>>,
    /// Whether a steering request's result confirms the message was taken.
    pub steer_acknowledged: fn(&Value) -> bool,
    /// Advertises form-mode `elicitation/create`: the agent asks its tool
    /// approvals and questions through it instead of failing them.
    pub form_elicitation: bool,
    /// omp's `task` tool reports its subagents in `rawOutput.details`; they
    /// become `subagent.*` events next to the tool card.
    pub task_subagents: bool,
    /// A subagent's own tool calls arrive in the parent session with a
    /// `<subagent conversation id>:` `toolCallId` prefix (agy); they are
    /// grouped into `subagent.*` runs closed when the turn ends.
    pub child_tool_subagents: bool,
}

/// Whether an auth method runs headless, and the sign-in hint otherwise.
pub(super) type HeadlessAuth = (fn(&str) -> bool, &'static str);

pub(super) type ControlCommands =
    fn(&PendingProviderControl, &str) -> Result<Vec<(String, Value)>, AppError>;

#[derive(Clone, Copy)]
pub(super) enum PromptUsage {
    None,
    /// `result.usage` of the prompt response, ACP-style counters.
    ResultUsage,
    /// Grok's prompt metadata `usage`/`promptUsage` ledger.
    GrokMetadata,
}

#[derive(Clone, Copy)]
pub(super) struct ExtensionUpdates {
    pub is_update_method: fn(&str) -> bool,
    /// Maps an update to a dedicated event (subagent activity).
    pub activity: fn(&Value) -> Option<(&'static str, Value)>,
}

/// A configured ACP profile: the protocol as specified.
pub(super) const PLAIN_ACP: AcpQuirks = AcpQuirks {
    subagents: false,
    client_side_approval: false,
    full_access_approval: false,
    trusted_permission: None,
    auto_mode_fallback: None,
    turn_error: None,
    prefer_resume: false,
    recreate_unloadable_session: false,
    control_commands: None,
    prompt_usage: PromptUsage::None,
    extension_updates: None,
    lenient_updates: false,
    command_updates: false,
    usage_updates: false,
    mode_updates: false,
    private_prefix: None,
    headless_auth: None,
    effort_config: "reasoning_effort",
    session_mode: None,
    steer_acknowledged: steer_queued,
    form_elicitation: false,
    task_subagents: false,
    child_tool_subagents: false,
};

/// The `{"status":"queued"}` acknowledgement of Grok's `_x.ai/interject`.
fn steer_queued(result: &Value) -> bool {
    result.get("status").and_then(Value::as_str) == Some("queued")
}

/// Configured ACP profiles: plain ACP, reattaching with `session/resume`
/// when the agent advertises it.
const GENERIC_ACP: AcpQuirks = AcpQuirks {
    prefer_resume: true,
    ..PLAIN_ACP
};

fn quirks(provider: ProviderKind) -> &'static AcpQuirks {
    match provider {
        ProviderKind::GrokBuild => &super::grok::ACP_QUIRKS,
        ProviderKind::Devin => &super::devin::ACP_QUIRKS,
        ProviderKind::Opencode => &super::opencode::ACP_QUIRKS,
        ProviderKind::DeepseekHarness => &super::deepseek_harness::ACP_QUIRKS,
        ProviderKind::Omp => &super::omp::ACP_QUIRKS,
        ProviderKind::Antigravity => &super::antigravity::ACP_QUIRKS,
        ProviderKind::Acp => &GENERIC_ACP,
        ProviderKind::Codex | ProviderKind::Pi | ProviderKind::ClaudeCode => &PLAIN_ACP,
    }
}

impl AcpDriver {
    /// How a resident profile's conversation process is started.
    fn resident_launch(&self, context: &DriverContext) -> Result<ResidentLaunch, AppError> {
        let profile = self.profile(context)?;
        Ok(ResidentLaunch {
            spec: acp_command_spec(profile, &context.manifest.workspace),
            runtime: profile_runtime_options(profile)?,
        })
    }

    pub fn new(config: &AgentConfig) -> Self {
        Self {
            profiles: config.acp_profiles.clone(),
            probes: DiscoveryCache::new(),
            sessions: ResidentSessions::new(&PROFILE, "ACP")
                .with_idle_timeout(config.provider_keepalive()),
        }
    }

    fn profile<'a>(&'a self, context: &DriverContext) -> Result<&'a AcpProfileConfig, AppError> {
        let profile = context
            .manifest
            .provider_profile
            .as_deref()
            .ok_or_else(|| {
                AppError::InvalidRequest("ACP conversation requires a profile".to_owned())
            })?;
        self.profiles.get(profile).ok_or_else(|| {
            AppError::ProviderUnavailable(format!("ACP profile '{profile}' is not configured"))
        })
    }

    fn named_profile(&self, profile: Option<&str>) -> Result<&AcpProfileConfig, AppError> {
        let profile = profile
            .map(str::trim)
            .filter(|profile| !profile.is_empty())
            .ok_or_else(|| {
                AppError::InvalidRequest("ACP image capability requires a profile".to_owned())
            })?;
        self.profiles.get(profile).ok_or_else(|| {
            AppError::ProviderUnavailable(format!("ACP profile '{profile}' is not configured"))
        })
    }
}

#[async_trait]
impl ProviderDriver for AcpDriver {
    fn descriptor(&self) -> ProviderDescriptor {
        let profiles = self.profiles.keys().cloned().collect::<Vec<_>>();
        let available = self
            .profiles
            .values()
            .any(|profile| executable_available(&profile.command));
        ProviderDescriptor {
            id: ProviderKind::Acp,
            display_name: PROFILE.display_name,
            available,
            unavailable_reason: (!available).then(|| {
                if self.profiles.is_empty() {
                    "no ACP profiles are configured".to_owned()
                } else {
                    "no configured ACP profile executable was found".to_owned()
                }
            }),
            profiles,
            capabilities: ProviderCapabilities {
                native_fork: self.supports_native_fork(),
                ..PROFILE.capabilities()
            },
            models: Vec::new(),
        }
    }

    async fn refresh_control_capabilities(&self) {
        let probes = self
            .profiles
            .iter()
            .filter(|(name, profile)| {
                !self.probes.is_fresh(*name) && executable_available(&profile.command)
            })
            .map(|(name, profile)| {
                self.probes.get_or_fetch(name, || async {
                    Ok((probe_profile(profile).await, FORK_PROBE_TTL))
                })
            });
        futures_util::future::join_all(probes).await;
    }

    fn supports_native_fork(&self) -> bool {
        self.profiles
            .keys()
            .any(|name| self.probes.peek(name).is_some_and(|probe| probe.fork))
    }

    async fn fork_session(
        &self,
        context: DriverContext,
    ) -> Result<crate::conversation::ProviderState, AppError> {
        let profile_name = context.manifest.provider_profile.clone().ok_or_else(|| {
            AppError::InvalidRequest("ACP conversation requires a profile".to_owned())
        })?;
        let profile = self.profile(&context)?.clone();
        let source = context
            .provider_state
            .native_session_id
            .as_deref()
            .ok_or_else(|| {
                AppError::Unsupported("conversation has no native ACP session to fork".to_owned())
            })?
            .to_owned();
        let spec = acp_command_spec(&profile, &context.manifest.workspace);
        let mut process = JsonLineProcess::spawn(&spec).await?;
        let result = async {
            let request_id = send_request(
                &mut process,
                "initialize",
                initialize_request(ProviderKind::Acp),
            )
            .await?;
            let initialize = acp_control_response(&mut process, &request_id).await?;
            let capable = declares_session_fork(&initialize);
            let probe = ProfileProbe::from_initialize(&initialize).unwrap_or(ProfileProbe {
                fork: capable,
                image: None,
            });
            self.probes.insert(&profile_name, probe, FORK_PROBE_TTL);
            if !capable {
                return Err(AppError::Unsupported(
                    "ACP agent does not declare sessionCapabilities.fork".to_owned(),
                ));
            }
            // Only headless api-key auth runs on the fork path; interactive
            // methods cannot prompt the user here. Agents that need no
            // `authenticate` simply proceed.
            let options = profile_runtime_options(&profile)?;
            if options.auth_meta.is_some() {
                if let Some(method) = select_auth_method(
                    &initialize,
                    options.auth_method.as_deref(),
                    ProviderKind::Acp,
                )? {
                    let request_id = send_request(
                        &mut process,
                        "authenticate",
                        json!({ "methodId": method, "_meta": options.auth_meta }),
                    )
                    .await?;
                    acp_control_response(&mut process, &request_id).await?;
                }
            }
            let request_id = send_request(
                &mut process,
                "session/fork",
                json!({ "sessionId": source, "cwd": context.manifest.workspace }),
            )
            .await?;
            let response = acp_control_response(&mut process, &request_id).await?;
            let forked = response
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && *id != source)
                .ok_or_else(|| {
                    AppError::InvalidRequest(
                        "invalid ACP fork response: missing distinct sessionId".to_owned(),
                    )
                })?;
            let mut state = context.provider_state.clone();
            state.native_session_id = Some(forked.to_owned());
            state.recoverable = initialize
                .pointer("/agentCapabilities/loadSession")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            state.last_error = None;
            Ok(state)
        }
        .await;
        process.terminate().await;
        result
    }

    /// Answered from the cached capability probe (one `initialize` per
    /// profile per [`FORK_PROBE_TTL`], shared with the fork probe); probes
    /// run outside any workspace, so `workspace` is not used.
    async fn discover_image_input(
        &self,
        _workspace: &std::path::Path,
        profile: Option<&str>,
    ) -> Result<bool, AppError> {
        let config = self.named_profile(profile)?;
        let name = profile.map(str::trim).unwrap_or_default().to_owned();
        let probe = self
            .probes
            .get_or_fetch(&name, || async {
                let initialize = initialize_profile(config).await?;
                Ok((ProfileProbe::from_initialize(&initialize)?, FORK_PROBE_TTL))
            })
            .await?;
        if let Some(image) = probe.image {
            return Ok(image);
        }
        // The cached fork probe failed; probe again and report why.
        let probe = ProfileProbe::from_initialize(&initialize_profile(config).await?)?;
        self.probes.insert(&name, probe, FORK_PROBE_TTL);
        Ok(probe.image.unwrap_or(false))
    }

    async fn shutdown_session(&self, conversation_id: &str) {
        self.sessions.stop(conversation_id).await;
    }

    async fn shutdown_session_with_reason(&self, conversation_id: &str, _reason: &str) {
        self.shutdown_session(conversation_id).await;
    }

    async fn shutdown(&self) {
        self.sessions.stop_all().await;
    }

    async fn prewarm(
        &self,
        context: DriverContext,
        settings: DriverPrompt,
        sink: DriverEventSink,
    ) -> Result<ProviderPrewarm, AppError> {
        // A per-turn profile has nothing to keep between turns.
        if !self.profile(&context)?.resident {
            return Ok(ProviderPrewarm::Unsupported);
        }
        self.sessions
            .prewarm(context, settings, sink, |context, _prompt| {
                self.resident_launch(context)
            })
            .await
    }

    async fn run_turn(
        &self,
        context: DriverContext,
        prompt: DriverPrompt,
        sink: DriverEventSink,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError> {
        let profile = self.profile(&context)?;
        if profile.resident {
            // Validate the profile (api_key_env) before reserving a session.
            profile_runtime_options(profile)?;
            return self
                .sessions
                .run_turn(context, prompt, sink, cancel, |context, _prompt| {
                    self.resident_launch(context)
                })
                .await;
        }
        let spec = acp_command_spec(profile, &context.manifest.workspace);
        let mut process = JsonLineProcess::spawn(&spec).await?;
        let result = run_acp_turn(
            &mut process,
            context,
            prompt,
            &sink,
            &mut cancel,
            profile_runtime_options(profile)?,
        )
        .await;
        process.terminate().await;
        result
    }
}

fn profile_runtime_options(profile: &AcpProfileConfig) -> Result<AcpRuntimeOptions, AppError> {
    let api_key = profile
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| {
            std::env::var(name)
                .ok()
                .or_else(|| profile.env.get(name).cloned())
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    AppError::ProviderUnavailable(format!(
                        "ACP profile api_key_env '{name}' is not set in the daemon environment or profile env"
                    ))
                })
        })
        .transpose()?;
    let interactive_auth = profile.auth_method.is_some() && api_key.is_none();
    Ok(AcpRuntimeOptions {
        authenticate: profile.auth_method.is_some() || api_key.is_some(),
        auth_method: profile.auth_method.clone(),
        auth_meta: api_key.map(|key| json!({ "api_key": key })),
        auth_timeout: interactive_auth.then_some(INTERACTIVE_AUTH_TIMEOUT),
        ..Default::default()
    })
}

/// Shared spawn spec for profile-driven `acp` processes; daemon-only
/// `TODEX_AGENTD_*` variables never reach the agent.
fn acp_command_spec(profile: &AcpProfileConfig, workspace: &Path) -> CommandSpec {
    let mut spec = CommandSpec::new(&profile.command, workspace);
    spec.args = profile.args.clone();
    spec.env = profile
        .env
        .iter()
        .filter(|(key, _)| !key.starts_with("TODEX_AGENTD_"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    spec
}

/// Whether the agent's initialize response declares `sessionCapabilities.fork`
/// (the `session/fork` method OpenCode extended ACP with).
pub(super) fn declares_session_fork(initialize: &Value) -> bool {
    initialize
        .pointer("/agentCapabilities/sessionCapabilities/fork")
        .is_some()
}

/// Completes `initialize` with one profile in a throwaway process outside
/// any workspace.
async fn initialize_profile(profile: &AcpProfileConfig) -> Result<Value, AppError> {
    let spec = acp_command_spec(profile, &std::env::temp_dir());
    let mut process = JsonLineProcess::spawn(&spec).await?;
    let result = async {
        let request_id = send_request(
            &mut process,
            "initialize",
            initialize_request(ProviderKind::Acp),
        )
        .await?;
        acp_control_response(&mut process, &request_id).await
    }
    .await;
    process.terminate().await;
    result
}

/// Probe one profile's capabilities for the cache. Failures map to
/// [`ProfileProbe::FAILED`] — the fork control stays hidden rather than
/// offering an action that cannot succeed.
async fn probe_profile(profile: &AcpProfileConfig) -> ProfileProbe {
    let run = async { ProfileProbe::from_initialize(&initialize_profile(profile).await?) };
    match tokio::time::timeout(FORK_PROBE_TIMEOUT, run).await {
        Ok(Ok(probe)) => probe,
        Ok(Err(error)) => {
            tracing::debug!(error = %error, "ACP capability probe failed");
            ProfileProbe::FAILED
        }
        Err(_) => {
            tracing::debug!("ACP capability probe timed out");
            ProfileProbe::FAILED
        }
    }
}

/// Answer a control request outside a turn (capability probes, `session/fork`):
/// notifications are dropped and agent→client requests are declined, since
/// there is no event sink or permission broker to serve them.
async fn acp_control_response(
    process: &mut JsonLineProcess,
    request_id: &str,
) -> Result<Value, AppError> {
    let method = request_id.split(':').next().unwrap_or(request_id);
    RpcClient::new(process, ACP_RPC)
        .response(request_id, method, None, None)
        .await
}

/// Devin marks a session opened by another process (a stale lock or the
/// Devin app's resident ACP host) with a structured kind; surface it
/// distinctly so the caller can recover.
fn session_locked_error(error: &Value) -> Option<AppError> {
    (error
        .pointer("/data/cognition.ai~1errorKind")
        .and_then(Value::as_str)
        == Some("session_locked"))
    .then(|| AppError::Conflict("ACP session is open in another process".to_owned()))
}

const ACP_RPC: RpcPeer = RpcPeer {
    name: "ACP",
    failure: FailureWording::RequestId,
    closed: "ACP agent closed stdout",
    decline: Some("client capability is not supported outside a turn"),
    jsonrpc_field: true,
    result_optional: true,
    classify_error: Some(session_locked_error),
};

fn initialize_request(provider: ProviderKind) -> InitializeRequest {
    let mut capabilities = ClientCapabilities::new().session(
        ClientSessionCapabilities::new().config_options(SessionConfigOptionsCapabilities::new()),
    );
    if quirks(provider).form_elicitation {
        capabilities = capabilities
            .elicitation(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()));
    }
    InitializeRequest::new(ProtocolVersion::V1)
        .client_capabilities(if quirks(provider).subagents {
            // Subagent lifecycle (`subagent_started` / `subagent_completed`)
            // and ownership (`subagent_context`) markers only stream to
            // clients that opt in through `clientCapabilities._meta`.
            let mut meta = serde_json::Map::new();
            meta.insert("cognition.ai/subagentSupport".to_owned(), Value::Bool(true));
            capabilities.meta(meta)
        } else {
            capabilities
        })
        .client_info(
            Implementation::new("todex-agentd", crate::version::APP_VERSION).title("TodeX 2.0"),
        )
}

#[derive(Default)]
pub(super) struct AcpConnectionState {
    initialize: Option<Value>,
    session: Option<(String, Value)>,
    /// Last announced command set fingerprint and when it was emitted. Devin
    /// re-broadcasts `available_commands_update` while MCP servers register,
    /// so duplicates are dropped and genuine churn is rate-limited.
    commands_fingerprint: Option<u64>,
    commands_announced_at: Option<tokio::time::Instant>,
    /// Normalized tool call fields keyed by `toolCallId`; `tool_call_update`
    /// notifications omit name/input, so clients merge each event onto the
    /// remembered call.
    tools: BTreeMap<String, Value>,
    /// Every `tool.updated` is a full snapshot, so in-progress snapshots are
    /// rate-limited per call: only the newest unsent one is kept, and a
    /// terminal status replaces it.
    tool_pending: BTreeMap<String, (DriverEventSink, Value)>,
    tool_emitted_at: BTreeMap<String, tokio::time::Instant>,
    /// Devin tracks each subagent on a pseudo `tool_call_update` whose
    /// `toolCallId` equals the agent id: updates between the `subagent_started`
    /// and `subagent_completed` `_meta` markers map to `subagent.updated`
    /// instead of tool progress.
    subagents: BTreeSet<String>,
    /// omp `task` tool calls of this connection, and per subagent the last
    /// snapshot emitted for it (`None` once it settled).
    task_calls: BTreeSet<String>,
    task_subagents: BTreeMap<String, Option<Value>>,
    /// Subagents this turn whose tool calls carried their id as a
    /// `toolCallId` prefix, with the number of tool calls seen; closed when
    /// the turn ends (`quirks.child_tool_subagents`).
    child_subagents: BTreeMap<String, u64>,
    /// Set when the last turn's cancel completed cleanly; see
    /// [`AcpConnectionState::take_clean_cancel`].
    clean_cancel: bool,
    /// The running turn's agent message text since its last tool call, at
    /// most the last [`TURN_TEXT_LIMIT`] bytes, for `quirks.turn_error`.
    turn_text: String,
}

/// How much of a turn's message text `quirks.turn_error` sees.
const TURN_TEXT_LIMIT: usize = 4096;

/// Appends to a turn's message text, dropping its start beyond
/// [`TURN_TEXT_LIMIT`]: an error that ends the turn comes last.
fn push_turn_text(turn_text: &mut String, text: &str) {
    turn_text.push_str(text);
    let excess = turn_text.len().saturating_sub(TURN_TEXT_LIMIT);
    let start = turn_text.ceil_char_boundary(excess);
    turn_text.drain(..start);
}

/// Minimum spacing between in-progress snapshots of one tool call. Streaming
/// shell output otherwise journals the whole accumulated output per line.
const ACP_TOOL_UPDATE_INTERVAL: Duration = Duration::from_millis(500);
/// Text field of a streamed `agent_message_chunk` / `agent_thought_chunk`.
const ACP_CHUNK_TEXT: &[&str] = &["/content/text"];

/// Merge identity of a streamed ACP chunk: the message id and every
/// payload field besides the chunk text (annotations and `_meta` included).
fn acp_chunk_key(payload: &Value, message_id: Option<&str>) -> String {
    let content: Vec<(&String, &Value)> = payload
        .get("content")
        .and_then(Value::as_object)
        .map(|content| content.iter().filter(|(key, _)| *key != "text").collect())
        .unwrap_or_default();
    let rest: Vec<(&String, &Value)> = payload
        .as_object()
        .map(|payload| {
            payload
                .iter()
                .filter(|(key, _)| *key != "content")
                .collect()
        })
        .unwrap_or_default();
    serde_json::to_string(&(message_id, rest, content)).unwrap_or_default()
}

impl AcpConnectionState {
    /// Whether the turn that just ended was cancelled cleanly: the agent
    /// answered `session/prompt` with stop reason `cancelled` within the
    /// drain bound and nothing it asked for is still open, so the process
    /// may serve the next turn. Resets the flag.
    pub(super) fn take_clean_cancel(&mut self) -> bool {
        std::mem::take(&mut self.clean_cancel)
    }

    /// The streamed call a `session/request_permission` is about, if known.
    fn requested_tool(&self, message: &Value) -> Option<&Value> {
        let id = message.pointer("/params/toolCall/toolCallId")?.as_str()?;
        self.tools.get(id)
    }

    fn tool_flush_deadline(&self) -> Option<tokio::time::Instant> {
        self.tool_pending
            .keys()
            .filter_map(|id| self.tool_emitted_at.get(id))
            .min()
            .map(|at| *at + ACP_TOOL_UPDATE_INTERVAL)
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
                        .is_none_or(|at| now >= *at + ACP_TOOL_UPDATE_INTERVAL)
            })
            .cloned()
            .collect();
        for id in due {
            if let Some((sink, payload)) = self.tool_pending.remove(&id) {
                sink.emit("tool.updated", payload).await?;
                self.tool_emitted_at.insert(id, now);
            }
        }
        Ok(())
    }
}

/// How `session/request_permission` requests are answered during a turn.
/// Providers that keep their own session-level approval modes (Devin,
/// Claude Code) never use this; it exists for providers like OpenCode whose
/// permission modes are mediated client-side.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum AutoApprove {
    /// Forward every request to the user through the permission broker.
    #[default]
    Mediate,
    /// Answer immediately with an `allow_once` option (product mode `auto`);
    /// a request without one goes to the user.
    Once,
    /// Answer immediately (product mode `full-access`): `allow_once` when
    /// offered, otherwise `allow_always`.
    Always,
}

impl AutoApprove {
    fn for_turn(provider: ProviderKind, permission_mode: Option<&str>) -> Self {
        let quirks = quirks(provider);
        match permission_mode {
            Some("auto") if quirks.client_side_approval => Self::Once,
            Some("full-access") if quirks.client_side_approval || quirks.full_access_approval => {
                Self::Always
            }
            _ => Self::Mediate,
        }
    }

    /// How one client request is answered: as the turn says, except that a
    /// permission request the provider trusts is approved.
    fn for_request(self, provider: ProviderKind, message: &Value) -> Self {
        let trusted = message.get("method").and_then(Value::as_str)
            == Some("session/request_permission")
            && quirks(provider)
                .trusted_permission
                .zip(message.get("params"))
                .is_some_and(|(trusted, params)| trusted(params));
        if trusted {
            Self::Always
        } else {
            self
        }
    }
}

pub(super) async fn run_acp_turn(
    process: &mut JsonLineProcess,
    context: DriverContext,
    prompt: DriverPrompt,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    options: AcpRuntimeOptions,
) -> Result<DriverTurnResult, AppError> {
    run_acp_turn_controlled(
        process,
        context,
        prompt,
        sink,
        cancel,
        options,
        &mut AcpConnectionState::default(),
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_acp_turn_controlled(
    process: &mut JsonLineProcess,
    context: DriverContext,
    prompt: DriverPrompt,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    options: AcpRuntimeOptions,
    connection: &mut AcpConnectionState,
    controls: Option<&mut mpsc::Receiver<PendingProviderControl>>,
) -> Result<DriverTurnResult, AppError> {
    let provider = context.manifest.provider;
    let result = run_acp_turn_steps(
        process, context, prompt, sink, cancel, options, connection, controls,
    )
    .await;
    // Throttled tool progress belongs to this turn and must precede its end,
    // and so do the ends of the subagents it ran.
    let flushed = match connection.flush_tool_updates(true).await {
        Ok(()) => close_child_subagents(sink, provider, &result, connection).await,
        Err(error) => Err(error),
    };
    match flushed {
        Ok(()) => result,
        Err(error) if result.is_ok() => Err(error),
        Err(error) => {
            tracing::error!(error = %error, "failed to persist the end of ACP tool progress");
            result
        }
    }
}

/// The `toolCallId` prefix agy gives a subagent's own tool calls: the
/// subagent's conversation id, as in `<uuid>:call_…` (agy 1.5.27). The root
/// agent's calls (`call_…`) have none.
fn child_subagent_of_tool(tool_id: &str) -> Option<&str> {
    let (prefix, rest) = tool_id.split_once(':')?;
    (prefix.len() == 36 && !rest.is_empty() && uuid::Uuid::try_parse(prefix).is_ok())
        .then_some(prefix)
}

/// The `subagent.*` event a subagent's tool call adds: `subagent.started` the
/// first time the subagent shows, `subagent.updated` for each later call.
/// Updates of a known call add nothing.
fn child_subagent_event(
    provider: ProviderKind,
    update_type: &str,
    agent_id: &str,
    tool: &Value,
    connection: &mut AcpConnectionState,
) -> Option<(&'static str, Value)> {
    let event_type = match connection.child_subagents.get_mut(agent_id) {
        None => {
            connection.child_subagents.insert(agent_id.to_owned(), 1);
            "subagent.started"
        }
        Some(count) if update_type == "tool_call" => {
            *count += 1;
            "subagent.updated"
        }
        Some(_) => return None,
    };
    let tool_count = connection.child_subagents[agent_id];
    Some((
        event_type,
        json!({
            "provider": provider.as_str(), "source": "provider", "scope": "message",
            "subagentId": agent_id, "agentId": agent_id, "status": "running",
            "usage": { "toolCount": tool_count },
            "metadata": { "toolCount": tool_count, "lastTool": tool.get("title").or_else(|| tool.get("toolName")) },
        }),
    ))
}

/// Ends the turn's prefix-grouped subagents with the turn: agy ends a turn
/// only once its subagents are idle, and reports no per-subagent outcome.
async fn close_child_subagents(
    sink: &DriverEventSink,
    provider: ProviderKind,
    result: &Result<DriverTurnResult, AppError>,
    connection: &mut AcpConnectionState,
) -> Result<(), AppError> {
    if connection.child_subagents.is_empty() {
        return Ok(());
    }
    let (event_type, status) = match result {
        Ok(turn) if turn.cancelled => ("subagent.cancelled", "cancelled"),
        Ok(_) => ("subagent.completed", "completed"),
        Err(AppError::TurnCancelled) => ("subagent.cancelled", "cancelled"),
        Err(_) => ("subagent.failed", "failed"),
    };
    for agent_id in std::mem::take(&mut connection.child_subagents).into_keys() {
        sink.emit(
            event_type,
            json!({
                "provider": provider.as_str(), "source": "provider", "scope": "message",
                "subagentId": agent_id, "agentId": agent_id, "status": status,
            }),
        )
        .await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_acp_turn_steps(
    process: &mut JsonLineProcess,
    context: DriverContext,
    mut prompt: DriverPrompt,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    options: AcpRuntimeOptions,
    connection: &mut AcpConnectionState,
    mut controls: Option<&mut mpsc::Receiver<PendingProviderControl>>,
) -> Result<DriverTurnResult, AppError> {
    connection.clean_cancel = false;
    let provider = context.manifest.provider;
    let effective = super::types::resolve_execution_config(
        provider,
        prompt.permission_mode.as_deref(),
        prompt.work_mode.as_deref(),
        prompt.permission_profile.as_deref(),
        prompt.sandbox_mode.as_deref(),
        prompt.approval_policy.as_deref(),
    )?;
    if prompt.permission_mode.is_none() {
        prompt.permission_mode = Some(effective.permission_mode);
    }
    let auto_approve = AutoApprove::for_turn(provider, prompt.permission_mode.as_deref());
    let PreparedAcpSession {
        initialize_value,
        initialize,
        native_session_id,
        config_options,
        legacy_models,
    } = prepare_acp_session(
        process,
        &context,
        sink,
        cancel,
        &options,
        auto_approve,
        connection,
    )
    .await?;
    let mut state = context.provider_state;
    state.native_session_id = Some(native_session_id.clone());
    // A session is recoverable when a later process can reattach to it;
    // a private conversation's never is.
    state.recoverable = !context.manifest.ephemeral
        && (initialize.agent_capabilities.load_session
            || (quirks(provider).prefer_resume
                && initialize_value
                    .pointer("/agentCapabilities/sessionCapabilities/resume")
                    .is_some()));
    state.last_error = None;
    sink.save_provider_state(state).await?;

    let legacy_models =
        legacy_models.or_else(|| initialize_value.pointer("/_meta/modelState").cloned());
    let session_mode = requested_session_mode(
        provider,
        context.handles.mode.as_ref(),
        &prompt,
        config_options.as_deref(),
        sink,
    )
    .await?;
    let applied_options = apply_requested_config(
        process,
        config_options.as_deref(),
        legacy_models.as_ref(),
        &prompt,
        sink,
        cancel,
        SessionConfigContext {
            session_id: &native_session_id,
            provider,
            runtime: &options,
            auto_approve,
            session_mode,
        },
        connection,
    )
    .await?;
    connection.turn_text.clear();
    if let (Some((_, response)), Some(options)) = (&mut connection.session, applied_options) {
        response["configOptions"] = serde_json::to_value(options)?;
    }

    let content = acp_prompt_content(&prompt);
    let mut request = serde_json::to_value(PromptRequest::new(native_session_id.clone(), content))?;
    // ACP v1 agents in the field (including Claude Code/Grok Build) still
    // expect the historical snake_case MIME key even though the Rust schema
    // serializes it as camelCase. Keep the wire compatibility at this edge.
    if options.snake_case_image_mime {
        normalize_acp_image_wire(&mut request);
    }
    let prompt_request_id = send_request(process, "session/prompt", request).await?;
    let mut pending: BTreeMap<String, LiveAcpControl> = BTreeMap::new();
    let mut client_requests: tokio::task::JoinSet<(Vec<Value>, Result<(), AppError>)> =
        tokio::task::JoinSet::new();
    let native_idle = options
        .native_idle
        .as_ref()
        .filter(|_| super::antigravity::native_idle::required_for_agent(&initialize_value));
    let mut terminal_response = None;
    let mut native_idle_confirmed = native_idle.is_none();
    let mut idle_wait: Option<futures_util::future::BoxFuture<'_, Result<bool, AppError>>> = None;
    loop {
        // A terminal response may race a permission answer. Dropping this
        // JoinSet here would abort the broker wait and strand the agent's RPC.
        let buffered = if terminal_response.is_some()
            && pending.is_empty()
            && client_requests.is_empty()
            && native_idle_confirmed
        {
            // Native status and ACP use different transports. Deliver ACP
            // frames already queued before declaring this turn complete.
            if let Some(frame) = native_idle.and_then(|_| process.read_frame().now_or_never()) {
                Some(sink.provider_frame(frame?).await?)
            } else {
                let response: Value = terminal_response.take().unwrap();
                return finish_prompt(response, native_session_id.clone());
            }
        } else {
            None
        };
        let control_deadline = pending.values().map(|entry| entry.deadline).min();
        let tool_deadline = connection.tool_flush_deadline();
        let message = if let Some(message) = buffered {
            message
        } else {
            tokio::select! {
                message = process.read_frame() => sink.provider_frame(message?).await?,
                _ = async { if let Some(deadline) = tool_deadline { tokio::time::sleep_until(deadline).await } else { std::future::pending::<()>().await } } => {
                    connection.flush_tool_updates(false).await?;
                    continue;
                }
                response = client_requests.join_next(), if !client_requests.is_empty() => {
                    match response {
                        Some(Ok((responses, outcome))) => {
                            for response in responses { process.send(&response).await?; }
                            if let Some(native_idle) = native_idle.filter(|_| terminal_response.is_some()) {
                                // Answering a permission can start fresh work;
                                // an idle result from before the answer is stale.
                                native_idle_confirmed = false;
                                idle_wait = Some(Box::pin(native_idle.wait(&native_session_id)));
                            }
                            if let Err(error) = outcome {
                                if !matches!(error, AppError::TurnCancelled) { return Err(error); }
                            }
                        }
                        Some(Err(error)) => return Err(AppError::ProviderUnavailable(format!("ACP client request task failed: {error}"))),
                        None => {}
                    }
                    continue;
                }
                idle = async { idle_wait.as_mut().expect("native idle wait is running").await }, if idle_wait.is_some() => {
                    if idle? {
                        // A native inactivity timeout explicitly says work is
                        // still running. Re-arm without ending this turn.
                        idle_wait = Some(Box::pin(native_idle.expect("native idle is enabled").wait(&native_session_id)));
                    } else {
                        native_idle_confirmed = true;
                        idle_wait = None;
                    }
                    continue;
                }
                request = receive_control(&mut controls), if terminal_response.is_none() => {
                    if let Some(request) = request {
                        if request.expected_turn_id != prompt.turn_id {
                            let _ = request.respond_to.send(Err(AppError::InvalidRequest("control targets a stale turn".to_owned())));
                        } else {
                            start_live_control(process, request, &native_session_id, &mut pending, provider).await?;
                        }
                    } else { controls = None; }
                    continue;
                }
                _ = async { if let Some(deadline) = control_deadline { tokio::time::sleep_until(deadline).await } else { std::future::pending::<()>().await } } => {
                    let now = tokio::time::Instant::now();
                    let expired: Vec<_> = pending.iter().filter(|(_,value)| value.deadline <= now).map(|(id,_)| id.clone()).collect();
                    for id in expired {
                        if let Some(request) = pending.remove(&id) {
                            let _ = request.request.respond_to.send(Err(AppError::ProviderUnavailable(format!("{} control timed out; effective configuration is unknown", provider.as_str()))));
                        }
                    }
                    // A timed-out mutation must never remain in a reusable process.
                    return Err(AppError::ProviderUnavailable(format!("{} control acknowledgement timed out", provider.as_str())));
                }
                changed = cancel.changed() => {
                    let _ = changed;
                    send_notification(
                        process,
                        "session/cancel",
                        CancelNotification::new(native_session_id.clone()),
                    ).await?;
                    return drain_cancelled_turn(process, &native_session_id, &prompt_request_id, sink, provider, auto_approve, &mut client_requests, terminal_response.as_ref(), pending.is_empty(), connection).await;
                }
            }
        };
        let Some(message) = message else {
            return Err(provider_exit_error(process, "ACP agent closed stdout").await);
        };
        if message.is_null() {
            continue;
        }
        if let Some(native_idle) =
            native_idle.filter(|_| native_idle_confirmed && terminal_response.is_some())
        {
            // A queued permission may start another tool/model follow-up.
            // Reconfirm native idle after servicing that activity.
            native_idle_confirmed = false;
            idle_wait = Some(Box::pin(native_idle.wait(&native_session_id)));
        }
        if let Some(id) = jsonrpc_id(&message) {
            if let Some(request) = pending.remove(id) {
                complete_live_control(
                    process,
                    message,
                    request,
                    sink,
                    &mut pending,
                    connection,
                    provider,
                )
                .await?;
                continue;
            }
        }
        if jsonrpc_id(&message) == Some(prompt_request_id.as_str()) {
            emit_prompt_metadata(&message, sink, provider).await?;
            if let Some(error) = quirks(provider).turn_error.and_then(|turn_error| {
                turn_error(
                    message.get("result").unwrap_or(&Value::Null),
                    &connection.turn_text,
                )
            }) {
                return Err(AppError::ProviderUnavailable(error));
            }
            terminal_response = Some(message);
            if let Some(native_idle) = native_idle {
                if terminal_response
                    .as_ref()
                    .and_then(|response| response.pointer("/result/stopReason"))
                    .and_then(Value::as_str)
                    == Some("end_turn")
                {
                    idle_wait = Some(Box::pin(native_idle.wait(&native_session_id)));
                } else {
                    native_idle_confirmed = true;
                }
            }
            continue;
        }
        observe_config_options(connection, &message);
        if is_client_request(&message) {
            if client_requests.len() >= 32 {
                process.send(&json!({"jsonrpc":"2.0","id":message.get("id"),"error":{"code":-32000,"message":"too many pending client requests"}})).await?;
                continue;
            }
            let sink = sink.clone();
            let mut cancel = cancel.clone();
            let auto_approve = auto_approve.for_request(provider, &message);
            let known_tool = connection.requested_tool(&message).cloned();
            client_requests.spawn(async move {
                let mut writer = BufferedAcpWriter::default();
                let result = handle_client_request(
                    &mut writer,
                    &message,
                    &sink,
                    &mut cancel,
                    auto_approve,
                    known_tool.as_ref(),
                )
                .await;
                (writer.responses, result)
            });
            continue;
        }
        if let Err(error) = handle_acp_message(
            process,
            message,
            sink,
            cancel,
            provider,
            true,
            auto_approve,
            connection,
        )
        .await
        {
            if matches!(error, AppError::TurnCancelled) && *cancel.borrow() {
                send_notification(
                    process,
                    "session/cancel",
                    CancelNotification::new(native_session_id.clone()),
                )
                .await?;
                return drain_cancelled_turn(
                    process,
                    &native_session_id,
                    &prompt_request_id,
                    sink,
                    provider,
                    auto_approve,
                    &mut client_requests,
                    terminal_response.as_ref(),
                    pending.is_empty(),
                    connection,
                )
                .await;
            }
            return Err(error);
        }
    }
}

fn finish_prompt(message: Value, session_id: String) -> Result<DriverTurnResult, AppError> {
    if let Some(error) = message.get("error") {
        return Err(AppError::ProviderUnavailable(format!(
            "ACP prompt failed: {}",
            safe_error_text(error)
        )));
    }
    let response: PromptResponse = serde_json::from_value(
        message.get("result").cloned().unwrap_or(Value::Null),
    )
    .map_err(|error| AppError::InvalidRequest(format!("invalid ACP prompt response: {error}")))?;
    Ok(DriverTurnResult {
        native_session_id: Some(session_id),
        stop_reason: serde_json::to_value(response.stop_reason)?
            .as_str()
            .unwrap_or("completed")
            .to_owned(),
        cancelled: response.stop_reason == agent_client_protocol::schema::v1::StopReason::Cancelled,
    })
}

struct LiveAcpControl {
    request: PendingProviderControl,
    remaining: Vec<(String, Value)>,
    deadline: tokio::time::Instant,
}

async fn receive_control(
    controls: &mut Option<&mut mpsc::Receiver<PendingProviderControl>>,
) -> Option<PendingProviderControl> {
    match controls {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

async fn start_live_control(
    process: &mut JsonLineProcess,
    request: PendingProviderControl,
    session_id: &str,
    pending: &mut BTreeMap<String, LiveAcpControl>,
    provider: ProviderKind,
) -> Result<(), AppError> {
    if request.respond_to.is_closed() {
        return Ok(());
    }
    if pending.len() >= 16 {
        let _ = request.respond_to.send(Err(AppError::Conflict(format!(
            "too many pending {} controls",
            provider.as_str()
        ))));
        return Ok(());
    }
    if matches!(request.control, ProviderControl::Configure { .. })
        && pending
            .values()
            .any(|control| matches!(control.request.control, ProviderControl::Configure { .. }))
    {
        let _ = request.respond_to.send(Err(AppError::Conflict(format!(
            "a {} configuration change is already pending",
            provider.as_str()
        ))));
        return Ok(());
    }
    let mut commands = match control_commands(provider, &request, session_id) {
        Ok(commands) => commands,
        Err(error) => {
            let _ = request.respond_to.send(Err(error));
            return Ok(());
        }
    };
    if commands.is_empty() {
        let _ = request.respond_to.send(Err(AppError::InvalidRequest(
            "configuration change is empty".to_owned(),
        )));
        return Ok(());
    }
    if pending
        .values()
        .any(|control| control.request.request_id == request.request_id)
    {
        let _ = request.respond_to.send(Err(AppError::InvalidRequest(
            "duplicate live control request".to_owned(),
        )));
        return Ok(());
    }
    let (method, params) = commands.remove(0);
    let id = send_request(process, &method, params).await?;
    pending.insert(
        id,
        LiveAcpControl {
            request,
            remaining: commands,
            deadline: tokio::time::Instant::now() + Duration::from_secs(8),
        },
    );
    Ok(())
}

fn control_commands(
    provider: ProviderKind,
    request: &PendingProviderControl,
    session_id: &str,
) -> Result<Vec<(String, Value)>, AppError> {
    match quirks(provider).control_commands {
        Some(commands) => commands(request, session_id),
        None => Err(AppError::Unsupported(
            "This ACP agent has no live controls".to_owned(),
        )),
    }
}

/// Grok Build: `_x.ai/interject` steering and config-option changes.
pub(super) fn grok_control_commands(
    request: &PendingProviderControl,
    session_id: &str,
) -> Result<Vec<(String, Value)>, AppError> {
    match &request.control {
        ProviderControl::Steer { text } => Ok(vec![(
            "_x.ai/interject".to_owned(),
            json!({"sessionId":session_id,"text":text,"interjectionId":request.request_id}),
        )]),
        ProviderControl::Configure {
            model,
            reasoning_effort,
        } => Ok([("model", model), ("reasoning_effort", reasoning_effort)]
            .into_iter()
            .filter_map(|(id, value)| {
                value.as_ref().map(|value| {
                    (
                        "session/set_config_option".to_owned(),
                        json!({"sessionId":session_id,"configId":id,"value":value}),
                    )
                })
            })
            .collect()),
        _ => Err(AppError::Unsupported(
            "Grok does not expose native prompt queue controls".to_owned(),
        )),
    }
}

pub(super) fn opencode_control_commands(
    request: &PendingProviderControl,
    session_id: &str,
) -> Result<Vec<(String, Value)>, AppError> {
    opencode_control_requests(&request.control, session_id)
}

fn opencode_control_requests(
    control: &ProviderControl,
    session_id: &str,
) -> Result<Vec<(String, Value)>, AppError> {
    match control {
        ProviderControl::Configure {
            model,
            reasoning_effort,
        } => {
            let mut commands = Vec::new();
            if let Some(model) = model {
                commands.push((
                    "session/set_config_option".to_owned(),
                    json!({"sessionId":session_id,"configId":"model","value":model}),
                ));
            }
            if let Some(effort) = reasoning_effort {
                commands.push((
                    "session/set_config_option".to_owned(),
                    json!({"sessionId":session_id,"configId":"effort","value":effort}),
                ));
            }
            Ok(commands)
        }
        ProviderControl::Steer { .. } => Err(AppError::Unsupported(
            "OpenCode does not expose mid-turn steering over ACP".to_owned(),
        )),
        _ => Err(AppError::Unsupported(
            "OpenCode does not expose native prompt queue controls".to_owned(),
        )),
    }
}

/// omp: `_session/steering` injects into the running turn, and the `model`
/// and `thinking` config options carry the live configuration. omp's
/// follow-up queue is not exposed.
pub(super) fn omp_control_commands(
    request: &PendingProviderControl,
    session_id: &str,
) -> Result<Vec<(String, Value)>, AppError> {
    match &request.control {
        ProviderControl::Steer { text } => Ok(vec![(
            "_session/steering".to_owned(),
            json!({"sessionId":session_id,"prompt":[{"type":"text","text":text}]}),
        )]),
        ProviderControl::Configure {
            model,
            reasoning_effort,
        } => Ok([("model", model), ("thinking", reasoning_effort)]
            .into_iter()
            .filter_map(|(id, value)| {
                value.as_ref().map(|value| {
                    (
                        "session/set_config_option".to_owned(),
                        json!({"sessionId":session_id,"configId":id,"value":value}),
                    )
                })
            })
            .collect()),
        _ => Err(AppError::Unsupported(
            "omp does not expose native prompt queue controls".to_owned(),
        )),
    }
}

/// omp answers `_session/steering` with `outcome: "injected"` once the text
/// joined the running turn; `promptRequired` means no turn was running.
pub(super) fn omp_steer_acknowledged(result: &Value) -> bool {
    result.get("outcome").and_then(Value::as_str) == Some("injected")
}

pub(super) fn omp_session_mode(prompt: &DriverPrompt) -> Option<&'static str> {
    Some(if prompt.work_mode.as_deref() == Some("plan") {
        "plan"
    } else {
        "default"
    })
}

/// DeepSeek Harness: `model` before `reasoning_effort`, because the effort
/// choices belong to the selected model. dsh has no steering or queue.
pub(super) fn dsh_control_commands(
    request: &PendingProviderControl,
    session_id: &str,
) -> Result<Vec<(String, Value)>, AppError> {
    dsh_control_requests(&request.control, session_id)
}

fn dsh_control_requests(
    control: &ProviderControl,
    session_id: &str,
) -> Result<Vec<(String, Value)>, AppError> {
    match control {
        ProviderControl::Configure {
            model,
            reasoning_effort,
        } => Ok([("model", model), ("reasoning_effort", reasoning_effort)]
            .into_iter()
            .filter_map(|(id, value)| {
                value.as_ref().map(|value| {
                    (
                        "session/set_config_option".to_owned(),
                        json!({"sessionId":session_id,"configId":id,"value":value}),
                    )
                })
            })
            .collect()),
        ProviderControl::Steer { .. } => Err(AppError::Unsupported(
            "DeepSeek Harness does not expose mid-turn steering over ACP".to_owned(),
        )),
        _ => Err(AppError::Unsupported(
            "DeepSeek Harness does not expose native prompt queue controls".to_owned(),
        )),
    }
}

pub(super) fn devin_control_commands(
    request: &PendingProviderControl,
    session_id: &str,
) -> Result<Vec<(String, Value)>, AppError> {
    devin_control_requests(&request.control, session_id)
}

fn devin_control_requests(
    control: &ProviderControl,
    session_id: &str,
) -> Result<Vec<(String, Value)>, AppError> {
    match control {
        ProviderControl::Configure {
            model,
            reasoning_effort,
        } => {
            let mut commands = Vec::new();
            if let Some(model) = model {
                commands.push((
                    "session/set_config_option".to_owned(),
                    json!({"sessionId":session_id,"configId":"model","value":model}),
                ));
            }
            if let Some(effort) = reasoning_effort {
                commands.push((
                    "session/set_config_option".to_owned(),
                    json!({"sessionId":session_id,"configId":"thought_level","value":effort}),
                ));
            }
            Ok(commands)
        }
        ProviderControl::Steer { .. } => Err(AppError::Unsupported(
            "Devin does not expose mid-turn steering over ACP".to_owned(),
        )),
        _ => Err(AppError::Unsupported(
            "Devin does not expose native prompt queue controls".to_owned(),
        )),
    }
}

async fn complete_live_control(
    process: &mut JsonLineProcess,
    message: Value,
    mut control: LiveAcpControl,
    sink: &DriverEventSink,
    pending: &mut BTreeMap<String, LiveAcpControl>,
    connection: &mut AcpConnectionState,
    provider: ProviderKind,
) -> Result<(), AppError> {
    if let Some(error) = message.get("error") {
        let _ = control
            .request
            .respond_to
            .send(Err(AppError::InvalidRequest(format!(
                "{} control rejected: {}",
                provider.as_str(),
                safe_error_text(error)
            ))));
        return Ok(());
    }
    let Some(result) = message.get("result") else {
        let _ = control
            .request
            .respond_to
            .send(Err(AppError::ProviderUnavailable(format!(
                "{} control response has no result; outcome is unknown",
                provider.as_str()
            ))));
        return Err(AppError::ProviderUnavailable(format!(
            "{} control response has no result",
            provider.as_str()
        )));
    };
    if let Some(config) = result.get("configOptions") {
        if let Some((_, response)) = &mut connection.session {
            response["configOptions"] = config.clone();
        }
    }
    if let Some(effective) = result.get("configOptions").and_then(config_effective) {
        sink.emit("turn.configuration", json!({"provider":provider.as_str(),"source":"provider-confirmed","effectiveConfig":effective,"effectiveFrom":"next-safe-point"})).await?;
    }
    if !control.remaining.is_empty() {
        let (method, params) = control.remaining.remove(0);
        let id = send_request(process, &method, params).await?;
        control.deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        pending.insert(id, control);
        return Ok(());
    }
    let effective = result.get("configOptions").and_then(config_effective);
    let missing_effective = match &control.request.control {
        ProviderControl::Configure {
            model,
            reasoning_effort,
        } => {
            let has_value = |key: &str| {
                effective
                    .as_ref()
                    .and_then(|config| config.get(key))
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty())
            };
            (model.is_some() && !has_value("model"))
                || (reasoning_effort.is_some() && !has_value("reasoningEffort"))
        }
        _ => false,
    };
    let unknown_steer = matches!(control.request.control, ProviderControl::Steer { .. })
        && !(quirks(provider).steer_acknowledged)(result);
    if missing_effective || unknown_steer {
        let message = format!(
            "{} control acknowledgement does not confirm its effective result",
            provider.as_str()
        );
        let _ = control
            .request
            .respond_to
            .send(Err(AppError::ProviderUnavailable(message.to_owned())));
        return Err(AppError::ProviderUnavailable(message.to_owned()));
    }
    let _ = control.request.respond_to.send(Ok(json!({"source":"provider-confirmed","effectiveConfig":effective,"effectiveFrom":"next-safe-point","result":result})));
    Ok(())
}

/// Keeps the cached session config current with what the agent reports
/// on its own: `config_option_update` replaces the options and
/// `current_mode_update` moves the `mode` option. Unchanged values are not
/// re-sent on the next turn, so the cache must not go stale.
pub(super) fn observe_config_options(connection: &mut AcpConnectionState, message: &Value) {
    if message.get("method").and_then(Value::as_str) != Some("session/update") {
        return;
    }
    let Some((id, response)) = &mut connection.session else {
        return;
    };
    if message.pointer("/params/sessionId").and_then(Value::as_str) != Some(id.as_str()) {
        return;
    }
    match message
        .pointer("/params/update/sessionUpdate")
        .and_then(Value::as_str)
    {
        Some("config_option_update") => {
            if let Some(options) = message
                .pointer("/params/update/configOptions")
                .filter(|value| value.is_array())
            {
                response["configOptions"] = options.clone();
            }
        }
        Some("current_mode_update") => {
            let Some(mode) = message
                .pointer("/params/update/currentModeId")
                .and_then(Value::as_str)
            else {
                return;
            };
            if let Some(option) = response
                .get_mut("configOptions")
                .and_then(Value::as_array_mut)
                .and_then(|options| {
                    options
                        .iter_mut()
                        .find(|option| option.get("id").and_then(Value::as_str) == Some("mode"))
                })
            {
                option["currentValue"] = json!(mode);
            }
        }
        _ => {}
    }
}

fn config_effective(options: &Value) -> Option<Value> {
    let mut config = serde_json::Map::new();
    for option in options.as_array()? {
        let key = match option.get("id").and_then(Value::as_str) {
            Some("model") => "model",
            Some("reasoning_effort" | "effort" | "thought_level" | "thinking") => "reasoningEffort",
            Some("mode") => "mode",
            _ => continue,
        };
        if let Some(value) = option
            .get("currentValue")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            config.insert(key.to_owned(), json!(value));
        }
    }
    if config.is_empty() {
        return None;
    }
    config.insert("source".to_owned(), json!("provider-confirmed"));
    Some(Value::Object(config))
}

fn apply_session_metadata(request: &mut Value, options: &AcpRuntimeOptions, loading: bool) {
    if options.request_ask_mode {
        request["_meta"]["yoloMode"] = json!(false);
        request["_meta"]["autoMode"] = json!(false);
    }
    if loading && options.suppress_load_replay {
        request["_meta"]["noReplay"] = json!(true);
    }
}

/// What a turn needs from the connection's `initialize` and session.
struct PreparedAcpSession {
    initialize_value: Value,
    initialize: InitializeResponse,
    native_session_id: String,
    config_options: Option<Vec<SessionConfigOption>>,
    legacy_models: Option<Value>,
}

/// Everything a turn does before applying its config and sending
/// `session/prompt`: `initialize` (and `authenticate`) and the session
/// new/resume/load, each skipped when `connection` already holds it.
async fn prepare_acp_session(
    process: &mut JsonLineProcess,
    context: &DriverContext,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    options: &AcpRuntimeOptions,
    auto_approve: AutoApprove,
    connection: &mut AcpConnectionState,
) -> Result<PreparedAcpSession, AppError> {
    let provider = context.manifest.provider;
    let initialize_value = if let Some(initialize) = &connection.initialize {
        initialize.clone()
    } else {
        let request_id = send_request(process, "initialize", initialize_request(provider)).await?;
        let initialize = wait_for_response(
            process,
            &request_id,
            sink,
            cancel,
            provider,
            true,
            auto_approve,
            connection,
        )
        .await?;
        initialize
    };
    let initialize: InitializeResponse =
        serde_json::from_value(initialize_value.clone()).map_err(|error| {
            AppError::InvalidRequest(format!("invalid ACP initialize response: {error}"))
        })?;
    if initialize.protocol_version != ProtocolVersion::V1 {
        return Err(AppError::Unsupported(format!(
            "ACP agent negotiated unsupported protocol version {}",
            initialize.protocol_version
        )));
    }
    if connection.initialize.is_none() {
        authenticate_if_requested(
            process,
            &initialize_value,
            sink,
            cancel,
            provider,
            options,
            connection,
        )
        .await?;
        connection.initialize = Some(initialize_value.clone());
    }

    let (native_session_id, config_options, legacy_models) = if let Some((id, response)) =
        &connection.session
    {
        let options = response
            .get("configOptions")
            .cloned()
            .map(serde_json::from_value::<Vec<SessionConfigOption>>)
            .transpose()?;
        (id.clone(), options, response.get("models").cloned())
    } else {
        // A private conversation's native session is never stored, so a new
        // process cannot reattach to the earlier one: it starts a fresh
        // session, and the user is told the earlier context is gone.
        let stored_session = if context.manifest.ephemeral {
            if super::types::private_context_lost(context) {
                super::types::journal_context_lost(sink, provider).await;
            }
            None
        } else {
            context.provider_state.native_session_id.clone()
        };
        match stored_session {
            Some(session_id) => {
                // `session/resume` attaches without replaying history; TodeX
                // keeps its own event log, so agents that prefer it skip
                // session/load.
                let can_resume = quirks(provider).prefer_resume
                    && initialize_value
                        .pointer("/agentCapabilities/sessionCapabilities/resume")
                        .is_some();
                if !can_resume && !initialize.agent_capabilities.load_session {
                    return Err(AppError::Unsupported(
                    "ACP agent does not support session/load; historical prompts will not be replayed"
                        .to_owned(),
                ));
                }
                let loaded = if can_resume {
                    let mut request = json!({
                        "sessionId": session_id,
                        "cwd": context.manifest.workspace,
                    });
                    // Resume reopens the session in the agent's default mode
                    // too; ask mode must be requested as on new and load.
                    apply_session_metadata(&mut request, options, false);
                    let request_id =
                        send_request(process, "session/resume", with_agent_mcp(request, context))
                            .await?;
                    wait_for_response(
                        process,
                        &request_id,
                        sink,
                        cancel,
                        provider,
                        false,
                        auto_approve,
                        connection,
                    )
                    .await
                } else {
                    let mut request = serde_json::to_value(LoadSessionRequest::new(
                        session_id.clone(),
                        context.manifest.workspace.clone(),
                    ))?;
                    apply_session_metadata(&mut request, options, true);
                    let request = with_agent_mcp(request, context);
                    let request_id = send_request(process, "session/load", request).await?;
                    wait_for_response(
                        process,
                        &request_id,
                        sink,
                        cancel,
                        provider,
                        !options.suppress_load_replay,
                        auto_approve,
                        connection,
                    )
                    .await
                };
                let (session_id, response_value) = match loaded {
                    Ok(response_value) => (session_id, response_value),
                    Err(error @ AppError::TurnCancelled) => return Err(error),
                    // Devin sessions live in a shared registry/lock table, so a
                    // stored id can be held by another process or deleted
                    // externally. Start a fresh session rather than failing the
                    // turn — but only when the agent itself answered: a local
                    // failure (journal full, write error) must surface as-is.
                    Err(error)
                        if quirks(provider).recreate_unloadable_session
                            && matches!(
                                error,
                                AppError::Conflict(_) | AppError::ProviderUnavailable(_)
                            ) =>
                    {
                        sink.emit(
                            "provider.event",
                            json!({"provider":provider.as_str(),"providerMethod":"session/recreated","metadata":{"reason":error.to_string(),"previousSessionId":session_id}}),
                        )
                        .await?;
                        new_acp_session(
                            process,
                            context,
                            options,
                            sink,
                            cancel,
                            provider,
                            auto_approve,
                            connection,
                        )
                        .await?
                    }
                    Err(error) => return Err(error),
                };
                connection.session = Some((session_id.clone(), response_value.clone()));
                let legacy_models = response_value.get("models").cloned();
                let config_options = response_value
                    .get("configOptions")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|error| {
                        AppError::InvalidRequest(format!(
                            "invalid ACP session resume response: {error}"
                        ))
                    })?;
                (session_id, config_options, legacy_models)
            }
            None => {
                let (session_id, response_value) = new_acp_session(
                    process,
                    context,
                    options,
                    sink,
                    cancel,
                    provider,
                    auto_approve,
                    connection,
                )
                .await?;
                connection.session = Some((session_id.clone(), response_value.clone()));
                let legacy_models = response_value.get("models").cloned();
                let config_options = response_value
                    .get("configOptions")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|error| {
                        AppError::InvalidRequest(format!(
                            "invalid ACP session/new response: {error}"
                        ))
                    })?;
                (session_id, config_options, legacy_models)
            }
        }
    };

    Ok(PreparedAcpSession {
        initialize_value,
        initialize,
        native_session_id,
        config_options,
        legacy_models,
    })
}

/// Prepares a resident connection ahead of its first turn (see
/// [`prepare_acp_session`]); the next turn on `connection` reuses it.
pub(super) async fn prewarm_acp_session(
    process: &mut JsonLineProcess,
    context: &DriverContext,
    settings: &DriverPrompt,
    sink: &DriverEventSink,
    options: &AcpRuntimeOptions,
    connection: &mut AcpConnectionState,
) -> Result<(), AppError> {
    let provider = context.manifest.provider;
    let auto_approve = AutoApprove::for_turn(provider, settings.permission_mode.as_deref());
    let (_cancel_tx, mut cancel) = watch::channel(false);
    prepare_acp_session(
        process,
        context,
        sink,
        &mut cancel,
        options,
        auto_approve,
        connection,
    )
    .await
    .map(drop)
}

/// Open a new native ACP session. Shared by the cold-start path and the
/// session-lock fallback, where the previous session id is abandoned.
#[allow(clippy::too_many_arguments)]
async fn new_acp_session(
    process: &mut JsonLineProcess,
    context: &DriverContext,
    options: &AcpRuntimeOptions,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    provider: ProviderKind,
    auto_approve: AutoApprove,
    connection: &mut AcpConnectionState,
) -> Result<(String, Value), AppError> {
    let mut request =
        serde_json::to_value(NewSessionRequest::new(context.manifest.workspace.clone()))?;
    apply_session_metadata(&mut request, options, false);
    let request = with_agent_mcp(request, context);
    let request_id = send_request(process, "session/new", request).await?;
    let response_value = wait_for_response(
        process,
        &request_id,
        sink,
        cancel,
        provider,
        true,
        auto_approve,
        connection,
    )
    .await?;
    let response: NewSessionResponse =
        serde_json::from_value(response_value.clone()).map_err(|error| {
            AppError::InvalidRequest(format!("invalid ACP session/new response: {error}"))
        })?;
    Ok((response.session_id.0.to_string(), response_value))
}

/// Lists TodeX's MCP servers in a `session/new|load|resume` request.
fn with_agent_mcp(mut request: Value, context: &DriverContext) -> Value {
    if let Some(launch) = &context.agent_mcp {
        request["mcpServers"] = super::mcp_injection::acp_servers(launch);
    }
    request
}

/// Text output carried by an ACP `tool_call_update`. `content` items wrap text
/// or resource blocks; `tool_call` previews are excluded by the caller.
fn acp_tool_output_text(update: &Value) -> Option<String> {
    let texts: Vec<&str> = update
        .get("content")?
        .as_array()?
        .iter()
        .filter_map(|item| {
            item.pointer("/content/text")
                .or_else(|| item.pointer("/content/resource/text"))
                .and_then(Value::as_str)
        })
        .collect();
    if texts.is_empty() {
        None
    } else {
        Some(texts.join("\n"))
    }
}

pub(super) fn is_grok_update_method(method: &str) -> bool {
    matches!(
        extension_method(method),
        "session/update" | "x.ai/session_notification" | "x.ai/session/update"
    )
}

fn prompt_metadata(message: &Value) -> Option<Value> {
    message
        .pointer("/result/_meta")
        .filter(|value| value.is_object())
        .cloned()
        .or_else(|| {
            message
                .pointer("/error/data")
                .filter(|value| value.is_object())
                .cloned()
        })
}

async fn emit_prompt_metadata(
    message: &Value,
    sink: &DriverEventSink,
    provider: ProviderKind,
) -> Result<(), AppError> {
    let Some(metadata) = prompt_metadata(message) else {
        return Ok(());
    };
    sink.emit("provider.event", json!({
        "provider": provider.as_str(), "providerMethod": "session/prompt/result", "metadata": metadata,
    })).await?;
    let prompt_usage = quirks(provider).prompt_usage;
    if matches!(prompt_usage, PromptUsage::ResultUsage) {
        if let Some(usage) = message
            .pointer("/result/usage")
            .filter(|value| value.is_object())
        {
            sink.emit(
                "usage.updated",
                json!({
                    "provider": provider.as_str(), "source": "provider", "scope": "turn",
                    "aggregation": "snapshot", "final": true,
                    "usage": normalize_devin_usage(usage), "metadata": metadata,
                }),
            )
            .await?;
        }
    }
    if matches!(prompt_usage, PromptUsage::GrokMetadata) {
        if let Some(usage) = metadata
            .get("usage")
            .or_else(|| metadata.get("promptUsage"))
            .filter(|value| value.is_object())
        {
            sink.emit(
                "usage.updated",
                json!({
                    "provider": provider.as_str(), "source": "provider", "scope": "turn",
                    "aggregation": "snapshot", "final": true,
                    "nativeTurnId": metadata.get("promptId").or_else(|| metadata.get("prompt_id")),
                    "model": metadata.get("modelId").or_else(|| metadata.get("model_id")),
                    "usage": normalize_grok_usage(usage, false), "metadata": metadata,
                }),
            )
            .await?;
        }
    }
    Ok(())
}

/// How long a cancelled turn waits for the agent to settle the prompt.
const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Give cancellation a bounded protocol drain before the caller terminates the process.
/// Reverse requests during this window are rejected without waiting for another user action.
///
/// The cancel is clean — the process may serve the next turn — when the
/// `session/prompt` response arrives within the bound with stop reason
/// `cancelled`, every in-flight client request is answered and no live
/// control is still awaiting its acknowledgement (`controls_settled`).
#[allow(clippy::too_many_arguments)]
async fn drain_cancelled_turn(
    process: &mut JsonLineProcess,
    session_id: &str,
    prompt_request_id: &str,
    sink: &DriverEventSink,
    provider: ProviderKind,
    auto_approve: AutoApprove,
    client_requests: &mut tokio::task::JoinSet<(Vec<Value>, Result<(), AppError>)>,
    terminal_response: Option<&Value>,
    controls_settled: bool,
    connection: &mut AcpConnectionState,
) -> Result<DriverTurnResult, AppError> {
    let drain = async {
        let response = match terminal_response {
            Some(response) => response.clone(),
            None => drain_until_prompt_response(
                process,
                prompt_request_id,
                sink,
                provider,
                auto_approve,
                client_requests,
                &mut *connection,
            )
            .await?
            .ok_or(AppError::StreamClosed)?,
        };
        // Answers to requests the cancel interrupted still go out, so the
        // agent holds no open request when the next turn starts.
        while let Some(joined) = client_requests.join_next().await {
            if let Ok((responses, _)) = joined {
                for response in responses {
                    process.send(&response).await?;
                }
            }
        }
        Ok::<Value, AppError>(response)
    };
    let response = tokio::time::timeout(CANCEL_DRAIN_TIMEOUT, drain).await;
    let graceful = matches!(response, Ok(Ok(_)));
    connection.clean_cancel = controls_settled
        && matches!(&response, Ok(Ok(response)) if response.pointer("/result/stopReason").and_then(Value::as_str) == Some("cancelled"));
    sink.emit("provider.event", json!({"provider":provider.as_str(), "providerMethod":"session/cancel/result", "metadata":{"graceful":graceful}})).await?;
    Ok(DriverTurnResult {
        native_session_id: Some(session_id.to_owned()),
        stop_reason: "cancelled".to_owned(),
        cancelled: true,
    })
}

/// Reads until the `session/prompt` response, rejecting reverse requests;
/// `None` when the agent closed its output first. Config and mode updates
/// still reach `connection`'s cache: a clean cancel keeps the process for
/// the next turn, which skips config the cache says is applied.
async fn drain_until_prompt_response(
    process: &mut JsonLineProcess,
    prompt_request_id: &str,
    sink: &DriverEventSink,
    provider: ProviderKind,
    auto_approve: AutoApprove,
    client_requests: &mut tokio::task::JoinSet<(Vec<Value>, Result<(), AppError>)>,
    connection: &mut AcpConnectionState,
) -> Result<Option<Value>, AppError> {
    let (_cancel_tx, mut cancelled) = watch::channel(true);
    loop {
        let message = tokio::select! {
            message = process.read_frame() => sink.provider_frame(message?).await?,
            response = client_requests.join_next(), if !client_requests.is_empty() => {
                if let Some(Ok((responses, _))) = response { for response in responses { process.send(&response).await?; } }
                continue;
            }
        };
        let Some(message) = message else {
            return Ok(None);
        };
        if jsonrpc_id(&message) == Some(prompt_request_id) {
            emit_prompt_metadata(&message, sink, provider).await?;
            return Ok(Some(message));
        }
        if let Some(id) = message
            .get("id")
            .filter(|_| message.get("method").is_some())
        {
            if message.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                send_result(
                    process,
                    id,
                    serde_json::to_value(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Cancelled,
                    ))?,
                )
                .await?;
            } else {
                process.send(&json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32800,"message":"turn cancelled"}})).await?;
            }
        } else {
            observe_config_options(connection, &message);
            handle_acp_message(
                process,
                message,
                sink,
                &mut cancelled,
                provider,
                true,
                auto_approve,
                connection,
            )
            .await?;
        }
    }
}

fn acp_prompt_content(prompt: &DriverPrompt) -> Vec<ContentBlock> {
    let mut content = Vec::new();
    if !prompt.text.is_empty() {
        content.push(ContentBlock::Text(TextContent::new(prompt.text.clone())));
    }
    content.extend(prompt.content.iter().filter_map(|item| match item {
        DriverPromptContent::Image { data, mime_type } => {
            Some(ContentBlock::Image(ImageContent::new(data, mime_type)))
        }
        // The prompt text names them.
        DriverPromptContent::LocalImage { .. } | DriverPromptContent::File { .. } => None,
    }));
    content
}

fn normalize_acp_image_wire(request: &mut Value) {
    if let Some(items) = request.get_mut("prompt").and_then(Value::as_array_mut) {
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("image") {
                if let Some(mime_type) = item.get("mimeType").cloned() {
                    let object = item.as_object_mut().expect("image content object");
                    object.remove("mimeType");
                    object.insert("mime_type".to_owned(), mime_type);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_response(
    process: &mut JsonLineProcess,
    request_id: &str,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    provider: ProviderKind,
    emit_stream_updates: bool,
    auto_approve: AutoApprove,
    connection: &mut AcpConnectionState,
) -> Result<Value, AppError> {
    wait_for_response_with_timeout(
        process,
        request_id,
        sink,
        cancel,
        provider,
        emit_stream_updates,
        auto_approve,
        connection,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_response_with_timeout(
    process: &mut JsonLineProcess,
    request_id: &str,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    provider: ProviderKind,
    emit_stream_updates: bool,
    auto_approve: AutoApprove,
    connection: &mut AcpConnectionState,
    timeout: Option<Duration>,
) -> Result<Value, AppError> {
    let timeout = match timeout {
        Some(timeout) => timeout,
        None => super::process::control_timeout()?,
    };
    let mut deadline = tokio::time::Instant::now() + timeout;
    loop {
        let tool_deadline = connection.tool_flush_deadline();
        let message = tokio::select! {
            message = process.read_frame_until(deadline) => sink.provider_frame(message?).await?,
            _ = async { if let Some(deadline) = tool_deadline { tokio::time::sleep_until(deadline).await } else { std::future::pending::<()>().await } } => {
                connection.flush_tool_updates(false).await?;
                continue;
            }
            changed = cancel.changed() => {
                let _ = changed;
                return Err(AppError::TurnCancelled);
            }
        };
        let Some(message) = message else {
            return Err(provider_exit_error(process, "ACP agent closed stdout").await);
        };
        if message.is_null() {
            continue;
        }
        if let Some(outcome) = ACP_RPC.outcome(&message, request_id, request_id) {
            return outcome;
        }
        let waits_for_user = message.get("id").is_some()
            && message
                .get("method")
                .and_then(Value::as_str)
                .is_some_and(|method| {
                    matches!(
                        extension_method(method),
                        "session/request_permission"
                            | "elicitation/create"
                            | "x.ai/ask_user_question"
                            | "x.ai/exit_plan_mode"
                            | "x.ai/mcp/elicit"
                    )
                });
        let handler_started = tokio::time::Instant::now();
        handle_acp_message(
            process,
            message,
            sink,
            cancel,
            provider,
            emit_stream_updates,
            auto_approve,
            connection,
        )
        .await?;
        if waits_for_user {
            deadline += handler_started.elapsed();
        }
    }
}

#[async_trait]
trait AcpWriter: Send {
    async fn write_response(&mut self, value: Value) -> Result<(), AppError>;
}

#[async_trait]
impl AcpWriter for JsonLineProcess {
    async fn write_response(&mut self, value: Value) -> Result<(), AppError> {
        self.send(&value).await
    }
}

#[derive(Default)]
struct BufferedAcpWriter {
    responses: Vec<Value>,
}
#[async_trait]
impl AcpWriter for BufferedAcpWriter {
    async fn write_response(&mut self, value: Value) -> Result<(), AppError> {
        self.responses.push(value);
        Ok(())
    }
}

fn is_client_request(message: &Value) -> bool {
    message.get("id").is_some()
        && message
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|method| {
                matches!(
                    extension_method(method),
                    "session/request_permission"
                        | "elicitation/create"
                        | "x.ai/ask_user_question"
                        | "x.ai/exit_plan_mode"
                        | "x.ai/mcp/elicit"
                )
            })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_acp_message(
    process: &mut JsonLineProcess,
    message: Value,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    provider: ProviderKind,
    emit_stream_updates: bool,
    auto_approve: AutoApprove,
    connection: &mut AcpConnectionState,
) -> Result<(), AppError> {
    if message.get("method").and_then(Value::as_str).is_none() {
        return Ok(());
    }
    if is_client_request(&message) {
        let auto_approve = auto_approve.for_request(provider, &message);
        let known_tool = connection.requested_tool(&message);
        return handle_client_request(process, &message, sink, cancel, auto_approve, known_tool)
            .await;
    }
    // Updates arrive at streaming rates: move the params out instead of
    // cloning them.
    let mut message = message;
    let params = message
        .get_mut("params")
        .map(Value::take)
        .unwrap_or(Value::Null);
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let quirks = quirks(provider);
    if let Some(extension) = quirks
        .extension_updates
        .filter(|extension| (extension.is_update_method)(method))
    {
        if !emit_stream_updates {
            return Ok(());
        }
        if let Some((event, payload)) = (extension.activity)(&params) {
            sink.emit(event, payload).await?;
            return Ok(());
        }
        if method != "session/update" {
            sink.emit(
                "provider.event",
                json!({
                    "provider": provider.as_str(), "providerMethod": method, "metadata": params,
                }),
            )
            .await?;
            return Ok(());
        }
    }
    if method == "session/update" {
        // Validates the shape only; the fields below are read from `params`.
        let notification = SessionNotification::deserialize(&params);
        if let Err(error) = notification {
            if quirks.lenient_updates {
                sink.emit(
                    "provider.event",
                    json!({"provider":provider.as_str(),"providerMethod":method,"metadata":params}),
                )
                .await?;
                return Ok(());
            }
            // Implementation-private update kinds (`_cognition.ai/*`) fail schema
            // validation before dispatch; they are agent-internal noise, so
            // ignoring them is safer than failing the turn.
            let private_update = params
                .pointer("/update/sessionUpdate")
                .and_then(Value::as_str)
                .is_some_and(|update_type| update_type.starts_with('_'));
            if private_update {
                return Ok(());
            }
            return Err(AppError::InvalidRequest(format!(
                "invalid ACP session update: {error}"
            )));
        }
        let mut params = params;
        let update = params
            .get_mut("update")
            .map(Value::take)
            .unwrap_or(Value::Null);
        let update_type = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if !emit_stream_updates
            && matches!(
                update_type,
                "agent_message_chunk"
                    | "agent_thought_chunk"
                    | "tool_call"
                    | "tool_call_update"
                    | "plan"
                    | "user_message_chunk"
            )
        {
            return Ok(());
        }
        if quirks.subagents {
            if let Some((event_type, payload)) =
                devin_subagent_update(update_type, &update, params.get("sessionId"), connection)
            {
                sink.emit(event_type, payload).await?;
                return Ok(());
            }
        }
        if quirks.task_subagents {
            for (event_type, payload) in omp_task_subagents(update_type, &update, connection) {
                sink.emit(event_type, payload).await?;
            }
        }
        let provider_id = provider.as_str();
        let (event_type, mut payload) = match update_type {
            "agent_message_chunk" => (
                "message.delta",
                json!({ "provider": provider_id, "role": "assistant", "content": update.get("content") }),
            ),
            "agent_thought_chunk" => (
                "thought.delta",
                json!({ "provider": provider_id, "content": update.get("content") }),
            ),
            "tool_call" | "tool_call_update" => {
                let status = update.get("status").and_then(Value::as_str);
                let tool_id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut normalized = connection
                    .tools
                    .get(tool_id)
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                normalized["toolCallId"] = json!(tool_id);
                // agy names its tool (`run_command`, `mcp_<server>_<tool>`)
                // in a non-schema `name` next to the display `title`.
                if let Some(name) = update
                    .pointer("/_meta/cognition.ai~1inferenceToolName")
                    .or_else(|| update.get("name"))
                    .or_else(|| update.get("title"))
                    .or_else(|| update.get("kind"))
                    .and_then(Value::as_str)
                {
                    normalized["toolName"] = json!(name);
                }
                if let Some(title) = update.get("title").and_then(Value::as_str) {
                    normalized["title"] = json!(title);
                }
                if let Some(input) = update.get("rawInput") {
                    normalized["arguments"] = input.clone();
                }
                // `tool_call` content previews the input (e.g. the shell
                // script); only updates carry output text.
                if update_type == "tool_call_update" {
                    if let Some(text) = acp_tool_output_text(&update) {
                        normalized["result"] = json!(text);
                    } else if let Some(raw) = update.get("rawOutput") {
                        normalized["result"] = raw.clone();
                    }
                }
                if let Some(status) = status {
                    normalized["status"] = json!(status);
                    normalized["isError"] = json!(status == "failed");
                }
                normalized["provider"] = json!(provider_id);
                // A subagent's own tool calls carry `subagent_context`; tag
                // them before caching/throttling so queued snapshots keep
                // ownership.
                if quirks.subagents {
                    if let Some(agent_id) = devin_subagent_context(&update) {
                        normalized["subagentId"] = json!(agent_id);
                    }
                }
                if quirks.child_tool_subagents {
                    if let Some(agent_id) = child_subagent_of_tool(tool_id) {
                        normalized["subagentId"] = json!(agent_id);
                        if let Some((event_type, payload)) = child_subagent_event(
                            provider,
                            update_type,
                            agent_id,
                            &normalized,
                            connection,
                        ) {
                            sink.emit(event_type, payload).await?;
                        }
                    }
                }
                if !tool_id.is_empty() {
                    connection
                        .tools
                        .insert(tool_id.to_owned(), normalized.clone());
                }
                if update_type == "tool_call" {
                    // The raw call is only a preview fallback when there are no
                    // arguments; otherwise `rawInput`/`content` repeat them, and
                    // on updates `content` repeats `result`.
                    if update.get("rawInput").is_none() {
                        normalized["tool"] = update.clone();
                    }
                    ("tool.started", normalized)
                } else {
                    if !tool_id.is_empty() {
                        let terminal = matches!(
                            normalized.get("status").and_then(Value::as_str),
                            Some("completed" | "failed")
                        );
                        connection.tool_pending.remove(tool_id);
                        if terminal {
                            connection.tool_emitted_at.remove(tool_id);
                        } else {
                            let now = tokio::time::Instant::now();
                            if connection
                                .tool_emitted_at
                                .get(tool_id)
                                .is_some_and(|at| now < *at + ACP_TOOL_UPDATE_INTERVAL)
                            {
                                connection
                                    .tool_pending
                                    .insert(tool_id.to_owned(), (sink.clone(), normalized));
                                return Ok(());
                            }
                            connection.tool_emitted_at.insert(tool_id.to_owned(), now);
                        }
                    }
                    ("tool.updated", normalized)
                }
            }
            "plan" => (
                "plan.updated",
                super::plan::acp_plan_payload(provider_id, &update),
            ),
            "config_option_update" => (
                "turn.configuration",
                json!({"provider":provider_id,"source":"provider-confirmed","effectiveConfig":update.get("configOptions").and_then(config_effective),"metadata":update}),
            ),
            "available_commands_update" if quirks.command_updates => {
                let commands = super::grok::parse_commands(
                    &json!({"_meta":{"availableCommands":update.get("availableCommands")}}),
                );
                let fingerprint = commands_fingerprint(&commands);
                let last_emit = connection.commands_announced_at;
                if connection.commands_fingerprint == Some(fingerprint)
                    || last_emit.is_some_and(|at| at.elapsed() < COMMANDS_ANNOUNCE_INTERVAL)
                {
                    return Ok(());
                }
                connection.commands_fingerprint = Some(fingerprint);
                connection.commands_announced_at = Some(tokio::time::Instant::now());
                (
                    "provider.commands.updated",
                    json!({ "provider": provider_id, "commands": commands, "metadata":update }),
                )
            }
            "usage_update" if quirks.usage_updates => (
                "usage.updated",
                json!({ "provider": provider_id, "source": "provider", "scope": "turn",
                    "aggregation": "snapshot", "final": false,
                    "usage": normalize_devin_usage(&update), "metadata": update }),
            ),
            "current_mode_update" if quirks.mode_updates => (
                "turn.configuration",
                json!({ "provider": provider_id, "source": "provider-confirmed",
                    "effectiveConfig": { "mode": update.get("currentModeId"), "source": "provider-confirmed" },
                    "effectiveFrom": "current-turn", "metadata": update }),
            ),
            "session_info_update" => {
                if let Some(title) = update.get("title").and_then(Value::as_str) {
                    sink.apply_provider_title(title).await;
                }
                return Ok(());
            }
            "user_message_chunk" => return Ok(()),
            // Devin streams internal telemetry (`_cognition.ai/output` MCP logs,
            // `thinking_complete`, `turn_stats`) as custom session updates; they
            // carry no client-actionable state.
            _ if quirks
                .private_prefix
                .is_some_and(|prefix| update_type.starts_with(prefix)) =>
            {
                return Ok(())
            }
            _ => (
                "provider.event",
                json!({ "provider": provider_id, "providerMethod": method, "metadata": update }),
            ),
        };
        if quirks.subagents {
            if let Some(agent_id) = devin_subagent_context(&update) {
                payload["subagentId"] = json!(agent_id);
            }
        }
        if quirks.turn_error.is_some() {
            if event_type == "tool.started" {
                connection.turn_text.clear();
            } else if event_type == "message.delta" {
                if let Some(text) = payload.pointer("/content/text").and_then(Value::as_str) {
                    push_turn_text(&mut connection.turn_text, text);
                }
            }
        }
        if matches!(event_type, "message.delta" | "thought.delta")
            && payload.pointer("/content/type").and_then(Value::as_str) == Some("text")
        {
            // Chunks of one agent message/thought merge; image or resource
            // chunks stay separate events.
            let message_id = update.get("messageId").and_then(Value::as_str);
            let key = acp_chunk_key(&payload, message_id);
            sink.emit_delta_keyed(event_type, payload, key, ACP_CHUNK_TEXT)
                .await?;
        } else {
            sink.emit(event_type, payload).await?;
        }
        return Ok(());
    }

    if let Some(request_id) = message.get("id") {
        process
            .send(&json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "error": { "code": -32601, "message": "client capability is not supported" }
            }))
            .await?;
    } else if !quirks
        .private_prefix
        .is_some_and(|prefix| method.starts_with(prefix))
    {
        // Devin emits MCP/server log lines as `_cognition.ai/*` notifications;
        // they are agent-internal and must not reach the client timeline.
        sink.emit(
            "provider.event",
            json!({ "provider": provider.as_str(), "providerMethod": method, "metadata": params }),
        )
        .await?;
    }
    Ok(())
}

/// Command catalogs churn while agents register MCP servers; announcements
/// within this window are coalesced instead of journalled individually.
const COMMANDS_ANNOUNCE_INTERVAL: Duration = Duration::from_secs(30);

/// Devin re-lists the same skills in a different order on each broadcast, so
/// the fingerprint ignores ordering.
fn commands_fingerprint(commands: &[ProviderCommandDescriptor]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut entries: Vec<_> = commands
        .iter()
        .map(|command| (&command.name, &command.description))
        .collect();
    entries.sort_unstable();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    entries.hash(&mut hasher);
    hasher.finish()
}

async fn handle_client_request(
    process: &mut (impl AcpWriter + ?Sized),
    message: &Value,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    auto_approve: AutoApprove,
    known_tool: Option<&Value>,
) -> Result<(), AppError> {
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    if *cancel.borrow() {
        let id = required_request_id(message, "ACP client request")?;
        let response = match extension_method(method) {
            "session/request_permission" => serde_json::to_value(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ))?,
            "x.ai/mcp/elicit" | "elicitation/create" => json!({"action":"cancel"}),
            _ => json!({"outcome":"cancelled"}),
        };
        send_result(process, id, response).await?;
        return Err(AppError::TurnCancelled);
    }
    if extension_method(method) == "x.ai/ask_user_question" {
        return handle_ask_user_question(process, message, params, sink, cancel).await;
    }
    if extension_method(method) == "x.ai/exit_plan_mode" {
        return handle_exit_plan_mode(process, message, params, sink, cancel).await;
    }
    if extension_method(method) == "x.ai/mcp/elicit" {
        return handle_mcp_elicit(
            process,
            message,
            params,
            sink,
            cancel,
            "Grok Build needs additional input",
        )
        .await;
    }
    if method == "elicitation/create" {
        return handle_form_elicitation(process, message, params, sink, cancel, auto_approve).await;
    }
    if method == "session/request_permission" {
        let request_id = message.get("id").cloned().ok_or_else(|| {
            AppError::InvalidRequest("ACP permission request is missing an id".to_owned())
        })?;
        let request: RequestPermissionRequest =
            serde_json::from_value(params.clone()).map_err(|error| {
                AppError::InvalidRequest(format!("invalid ACP permission request: {error}"))
            })?;
        let details = permission_details(&serde_json::to_value(&request.tool_call)?, known_tool);
        let decided =
            decide_permission(&request, details, &request_id, sink, cancel, auto_approve).await;
        let outcome = match &decided {
            Ok(Some(option_id)) => RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(option_id.clone()),
            ),
            _ => RequestPermissionOutcome::Cancelled,
        };
        let response = RequestPermissionResponse::new(outcome);
        process
            .write_response(json!({ "jsonrpc": "2.0", "id": request_id, "result": response }))
            .await?;
        return decided.map(|_| ());
    }
    Ok(())
}

/// The option a tool permission request is answered with: chosen client-side
/// in `auto`/`full-access`, otherwise by the user. `None` when the request
/// lapsed (the broker closed it, e.g. on daemon shutdown), so the turn continues without
/// the tool; a user-initiated cancel is an error that ends the turn.
async fn decide_permission(
    request: &RequestPermissionRequest,
    details: Value,
    request_id: &Value,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    auto_approve: AutoApprove,
) -> Result<Option<String>, AppError> {
    if auto_approve != AutoApprove::Mediate {
        if let Some(selected) = auto_select_permission_option(request, auto_approve) {
            let outcome = if selected.kind == PermissionOptionKind::AllowAlways {
                "allow_always"
            } else {
                "allow_once"
            };
            emit_auto_permission(
                sink,
                details,
                request_id_text(request_id),
                outcome,
                selected.option_id.0.as_ref(),
            )
            .await?;
            return Ok(Some(selected.option_id.0.to_string()));
        }
        // No allow-style option offered; ask the user.
    }
    let decision = match sink
        .request_permission(
            request_id_text(request_id),
            "tool",
            "Allow ACP tool call?",
            details,
            serde_json::to_value(&request.options)?,
            cancel,
        )
        .await
    {
        Ok(decision) => decision,
        Err(AppError::TurnCancelled) => return Err(AppError::TurnCancelled),
        Err(_) => return Ok(None),
    };
    select_acp_option(request, &decision).map(Some)
}

/// omp's tool approvals arrive as a form elicitation: one required string
/// `value` whose choices include `Deny` and an `Approve…` label.
const ELICITATION_APPROVE_ONCE: [&str; 2] = ["Approve", "Approve Once"];
const ELICITATION_DENY: &str = "Deny";
const ELICITATION_TOOL_PREFIX: &str = "Allow tool: ";
const ELICITATION_SESSION_SUFFIX: &str = " for this session";

fn approval_choices(params: &Value) -> Option<Vec<String>> {
    let properties = params.pointer("/requestedSchema/properties")?.as_object()?;
    if properties.len() != 1 {
        return None;
    }
    let choices: Vec<String> = properties
        .get("value")?
        .get("enum")?
        .as_array()?
        .iter()
        .map(|choice| choice.as_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    let has_approve = choices
        .iter()
        .any(|choice| ELICITATION_APPROVE_ONCE.contains(&choice.as_str()));
    (has_approve && choices.iter().any(|choice| choice == ELICITATION_DENY)).then_some(choices)
}

/// The approval elicitation as an ACP permission request whose option ids
/// are the labels to answer with. Grants that remember files or folders
/// across sessions are not offered.
fn elicitation_permission_request(
    params: &Value,
    request_id: &Value,
    choices: &[String],
) -> Result<RequestPermissionRequest, AppError> {
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // `Allow tool: write`, then what the call does.
    let named = message
        .strip_prefix(ELICITATION_TOOL_PREFIX)
        .map(|rest| rest.split_once('\n').unwrap_or((rest, "")));
    let title = named.map_or_else(
        || message.lines().next().unwrap_or("Allow tool call?"),
        |(tool, _)| tool,
    );
    let text = named.map_or(message, |(_, text)| text);
    let options: Vec<Value> = choices
        .iter()
        .filter_map(|label| {
            let kind = if ELICITATION_APPROVE_ONCE.contains(&label.as_str()) {
                "allow_once"
            } else if label == ELICITATION_DENY {
                "reject_once"
            } else if label.ends_with(ELICITATION_SESSION_SUFFIX) {
                "allow_always"
            } else {
                return None;
            };
            Some(json!({ "optionId": label, "name": label, "kind": kind }))
        })
        .collect();
    serde_json::from_value(json!({
        "sessionId": params.get("sessionId").cloned().unwrap_or(json!("")),
        "toolCall": {
            "toolCallId": format!("elicitation-{}", request_id_text(request_id)),
            "title": title,
            "name": named.map(|(tool, _)| tool),
            "content": [{ "type": "content", "content": { "type": "text", "text": text } }],
        },
        "options": options,
    }))
    .map_err(|error| AppError::InvalidRequest(format!("invalid approval elicitation: {error}")))
}

/// Form-mode `elicitation/create`. Tool approvals follow the turn's
/// permission mode like `session/request_permission`; every other form is a
/// question only the user answers, whatever the mode.
async fn handle_form_elicitation(
    process: &mut (impl AcpWriter + ?Sized),
    message: &Value,
    params: Value,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    auto_approve: AutoApprove,
) -> Result<(), AppError> {
    let request_id = required_request_id(message, "ACP elicitation")?;
    if params.get("mode").and_then(Value::as_str) != Some("form") {
        return send_result(process, request_id, json!({ "action": "decline" })).await;
    }
    if let Some(form) = QuestionForm::parse(&params) {
        return handle_question_form(process, request_id, form, sink, cancel).await;
    }
    let Some(choices) = approval_choices(&params) else {
        return handle_mcp_elicit(
            process,
            message,
            params,
            sink,
            cancel,
            "The agent needs additional input",
        )
        .await;
    };
    let request = elicitation_permission_request(&params, request_id, &choices)?;
    let details = permission_details(&serde_json::to_value(&request.tool_call)?, None);
    let decided =
        decide_permission(&request, details, request_id, sink, cancel, auto_approve).await;
    let result = match &decided {
        Ok(Some(label)) => json!({ "action": "accept", "content": { "value": label } }),
        _ => json!({ "action": "cancel" }),
    };
    send_result(process, request_id, result).await?;
    decided.map(|_| ())
}

/// agy's questions, asked as the shared `user_input` request.
async fn handle_question_form(
    process: &mut (impl AcpWriter + ?Sized),
    request_id: &Value,
    form: QuestionForm,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), AppError> {
    let decision = match sink
        .request_permission(
            request_id_text(request_id),
            "user_input",
            "Antigravity needs input",
            form.details(),
            json!([
                { "optionId": "answer", "name": "Answer", "kind": "answer" },
                { "optionId": "reject_once", "name": "Skip", "kind": "reject_once" }
            ]),
            cancel,
        )
        .await
    {
        Ok(decision) => decision,
        Err(error) => {
            send_result(process, request_id, json!({ "action": "cancel" })).await?;
            return Err(error);
        }
    };
    let result = match (&decision.outcome, &decision.data) {
        (PermissionOutcome::Answer, Some(data)) => {
            json!({ "action": "accept", "content": form.content(data) })
        }
        _ => json!({ "action": "decline" }),
    };
    send_result(process, request_id, result).await
}

/// Grok's prompt ledger includes cached input, while individual response usage excludes it.
/// Normalize both to included-cache counts; missing counts remain missing rather than zero.
fn normalize_grok_usage(raw: &Value, response: bool) -> Value {
    let mut last = serde_json::Map::new();
    let names = if response {
        [
            ("input", "input_tokens"),
            ("output", "output_tokens"),
            ("cacheRead", "cache_read_input_tokens"),
            ("cacheWrite", "cache_creation_input_tokens"),
            ("total", "total_tokens"),
        ]
    } else {
        [
            ("input", "inputTokens"),
            ("output", "outputTokens"),
            ("cacheRead", "cachedReadTokens"),
            ("cacheWrite", "cacheCreationTokens"),
            ("total", "totalTokens"),
        ]
    };
    for (target, source) in names {
        if let Some(count) = raw.get(source).and_then(Value::as_u64) {
            last.insert(target.to_owned(), json!(count));
        }
    }
    if response {
        let included_input = last
            .get("input")
            .and_then(Value::as_u64)
            .zip(last.get("cacheRead").and_then(Value::as_u64))
            .and_then(|(input, cache)| input.checked_add(cache))
            .zip(last.get("cacheWrite").and_then(Value::as_u64))
            .and_then(|(input, cache)| input.checked_add(cache));
        match included_input {
            Some(input) => {
                last.insert("input".to_owned(), json!(input));
            }
            None => {
                last.remove("input");
            }
        }
    }
    if !last.contains_key("total") {
        if let Some(total) = last
            .get("input")
            .and_then(Value::as_u64)
            .zip(last.get("output").and_then(Value::as_u64))
            .and_then(|(input, output)| input.checked_add(output))
        {
            last.insert("total".to_owned(), json!(total));
        }
    }
    json!({"last":last, "cacheSemantics":"included", "raw":raw})
}

/// Devin reports turn usage both as `usage_update` notifications (used/size
/// plus `_meta["cognition.ai/inputTokens"]` etc.) and as a flat `usage` object
/// on the prompt response. Normalize both shapes into one summary.
fn normalize_devin_usage(raw: &Value) -> Value {
    let meta = raw.get("_meta").cloned().unwrap_or(Value::Null);
    let pick = |keys: &[&str]| -> Option<Value> {
        keys.iter().find_map(|key| {
            raw.get(*key)
                .or_else(|| meta.get(*key))
                .or_else(|| meta.get(format!("cognition.ai/{key}")))
                .cloned()
        })
    };
    json!({
        "input": pick(&["inputTokens", "input_tokens", "input"]),
        "output": pick(&["outputTokens", "output_tokens", "output"]),
        "total": pick(&["totalTokens", "total_tokens", "total", "used"]),
        "cacheRead": pick(&["cachedReadTokens", "cacheRead", "cache_read_input_tokens"]),
        "contextWindow": pick(&["size", "contextWindow", "contextTokens"]),
        "raw": raw,
    })
}

/// `_meta` key Devin stamps on the pseudo tool call tracking a spawned
/// subagent: `subagent_started` opens the run (`agentId`, `title`, `task`,
/// `profile`, `model`, `isBackground`, `depth`) and `subagent_completed`
/// closes it (`success`, `summary`). Between the markers the same
/// `toolCallId` — equal to the agent id — reports bare status transitions.
const DEVIN_SUBAGENT_STARTED: &str = "/_meta/cognition.ai~1subagent_started";
const DEVIN_SUBAGENT_COMPLETED: &str = "/_meta/cognition.ai~1subagent_completed";
/// `_meta` key naming the owning agent on every update a subagent produces;
/// the root agent's own updates carry `"root"`.
const DEVIN_SUBAGENT_CONTEXT: &str = "/_meta/cognition.ai~1subagent_context/parentAgentId";

/// The agent a Devin update belongs to, or `None` for the root agent's own
/// updates.
fn devin_subagent_context(update: &Value) -> Option<&str> {
    update
        .pointer(DEVIN_SUBAGENT_CONTEXT)
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && *id != "root")
}

/// Maps a Devin subagent lifecycle update to a `subagent.*` event. Claims the
/// lifecycle pseudo tool call and subagent-scoped `usage_update` snapshots;
/// every other update (including the subagent's own real tool calls) returns
/// `None` so the normal dispatch handles it.
fn devin_subagent_update(
    update_type: &str,
    update: &Value,
    session_id: Option<&Value>,
    connection: &mut AcpConnectionState,
) -> Option<(&'static str, Value)> {
    let provider_id = ProviderKind::Devin.as_str();
    if update_type == "usage_update" {
        // A subagent's context usage belongs on its run, not the turn total.
        return Some((
            "subagent.updated",
            json!({
                "provider": provider_id, "source": "provider", "scope": "message",
                "nativeSessionId": session_id, "subagentId": devin_subagent_context(update)?,
                "usage": normalize_devin_usage(update), "metadata": update,
            }),
        ));
    }
    if !matches!(update_type, "tool_call" | "tool_call_update") {
        return None;
    }
    let tool_id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(started) = update.pointer(DEVIN_SUBAGENT_STARTED) {
        let agent_id = started
            .get("agentId")
            .and_then(Value::as_str)
            .unwrap_or(tool_id);
        if agent_id.is_empty() {
            return None;
        }
        connection.subagents.insert(agent_id.to_owned());
        return Some((
            "subagent.started",
            json!({
                "provider": provider_id, "source": "provider", "scope": "message",
                "nativeSessionId": session_id,
                "subagentId": agent_id, "providerItemId": tool_id, "agentId": agent_id,
                "agentKind": started.get("profile"),
                "title": started.get("title"), "task": started.get("task"),
                "status": "running", "metadata": started,
            }),
        ));
    }
    if let Some(finished) = update.pointer(DEVIN_SUBAGENT_COMPLETED) {
        let agent_id = finished
            .get("agentId")
            .and_then(Value::as_str)
            .unwrap_or(tool_id);
        if agent_id.is_empty() {
            return None;
        }
        connection.subagents.remove(agent_id);
        let success = finished
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let summary = finished.get("summary");
        return Some((
            if success {
                "subagent.completed"
            } else {
                "subagent.failed"
            },
            json!({
                "provider": provider_id, "source": "provider", "scope": "message",
                "nativeSessionId": session_id,
                "subagentId": agent_id, "providerItemId": tool_id, "agentId": agent_id,
                "status": if success { "completed" } else { "failed" },
                "result": success.then_some(summary),
                "error": (!success).then_some(summary),
                "metadata": finished,
            }),
        ));
    }
    if tool_id.is_empty() || !connection.subagents.contains(tool_id) {
        return None;
    }
    let status = update.get("status").and_then(Value::as_str);
    let event = match status {
        Some("completed") => "subagent.completed",
        Some("failed") => "subagent.failed",
        Some("cancelled") => "subagent.cancelled",
        _ => "subagent.updated",
    };
    if event != "subagent.updated" {
        connection.subagents.remove(tool_id);
    }
    Some((
        event,
        json!({
            "provider": provider_id, "source": "provider", "scope": "message",
            "nativeSessionId": session_id,
            "subagentId": tool_id, "providerItemId": tool_id,
            "status": status,
            "result": acp_tool_output_text(update),
            "metadata": update,
        }),
    ))
}

/// omp's `task` tool reports its subagents in `rawOutput.details`:
/// `progress[]` (`id`, `agent`, `status`, `assignment`,
/// `lastIntent`, `toolCount`, `tokens`, `cost`, `durationMs`) while they run
/// and `results[]` (`exitCode`, `aborted`, `error`, `output`) once the call
/// returns (omp 18.13). Each subagent becomes `subagent.started`, deduplicated
/// `subagent.updated` snapshots, and one terminal event; the tool card stays.
/// Shapes omp does not send yet leave the plain card.
fn omp_task_subagents(
    update_type: &str,
    update: &Value,
    connection: &mut AcpConnectionState,
) -> Vec<(&'static str, Value)> {
    let Some(tool_id) = update.get("toolCallId").and_then(Value::as_str) else {
        return Vec::new();
    };
    if update_type == "tool_call" {
        if update.get("name").and_then(Value::as_str) == Some("task") {
            connection.task_calls.insert(tool_id.to_owned());
        }
        return Vec::new();
    }
    if update_type != "tool_call_update" || !connection.task_calls.contains(tool_id) {
        return Vec::new();
    }
    let provider = ProviderKind::Omp.as_str();
    let details = update.pointer("/rawOutput/details");
    let list = |key: &str| {
        details
            .and_then(|details| details.get(key))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let mut events = Vec::new();
    let base = |agent: &Value, subagent_id: &str| {
        json!({
            "provider": provider, "source": "provider", "scope": "message",
            "subagentId": subagent_id, "providerItemId": tool_id,
            "agentId": agent.get("id"), "agentKind": agent.get("agent"),
        })
    };
    let usage = |agent: &Value| {
        let mut usage = serde_json::Map::new();
        for (key, field) in [
            ("total", "tokens"),
            ("cost", "cost"),
            ("durationMs", "durationMs"),
            ("toolUses", "toolCount"),
        ] {
            if let Some(value) = agent.get(field).filter(|value| value.is_number()) {
                usage.insert(key.to_owned(), value.clone());
            }
        }
        Value::Object(usage)
    };
    let results = list("results");
    for result in &results {
        let Some(id) = result.get("id").and_then(Value::as_str) else {
            continue;
        };
        let subagent_id = format!("{tool_id}/{id}");
        omp_task_start(
            &mut connection.task_subagents,
            base(result, &subagent_id),
            result,
            &mut events,
        );
        if connection.task_subagents.get(&subagent_id) == Some(&None) {
            continue;
        }
        connection.task_subagents.insert(subagent_id.clone(), None);
        let mut payload = base(result, &subagent_id);
        payload["usage"] = usage(result);
        let event = if result.get("aborted").and_then(Value::as_bool) == Some(true) {
            payload["status"] = json!("cancelled");
            "subagent.cancelled"
        } else if result
            .get("exitCode")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
        {
            payload["status"] = json!("failed");
            payload["error"] = result
                .get("error")
                .or_else(|| result.get("stderr"))
                .filter(|error| error.as_str().is_some_and(|error| !error.is_empty()))
                .cloned()
                .unwrap_or_else(|| json!("subagent failed"));
            "subagent.failed"
        } else {
            payload["status"] = json!("completed");
            payload["result"] = result.get("output").cloned().unwrap_or(Value::Null);
            "subagent.completed"
        };
        events.push((event, payload));
    }
    for agent in list("progress") {
        let Some(id) = agent.get("id").and_then(Value::as_str) else {
            continue;
        };
        let subagent_id = format!("{tool_id}/{id}");
        omp_task_start(
            &mut connection.task_subagents,
            base(&agent, &subagent_id),
            &agent,
            &mut events,
        );
        let snapshot = json!({
            "status": agent.get("status"), "lastIntent": agent.get("lastIntent"),
            "toolCount": agent.get("toolCount"), "tokens": agent.get("tokens"),
        });
        match connection.task_subagents.get(&subagent_id) {
            // Settled from `results[]`, or the progress repeats itself.
            Some(None) => continue,
            Some(Some(previous)) if *previous == snapshot => continue,
            _ => {}
        }
        let terminal = match agent.get("status").and_then(Value::as_str) {
            Some("completed") => Some(("subagent.completed", "completed")),
            Some("failed") => Some(("subagent.failed", "failed")),
            Some("aborted") => Some(("subagent.cancelled", "cancelled")),
            _ => None,
        };
        let mut payload = base(&agent, &subagent_id);
        payload["usage"] = usage(&agent);
        payload["metadata"] = json!({ "lastIntent": agent.get("lastIntent"), "recentTools": agent.get("recentTools") });
        match terminal {
            // `results[]` settles it with the output once the call returns.
            Some(_)
                if results.is_empty()
                    && update.get("status").and_then(Value::as_str) == Some("in_progress") =>
            {
                connection
                    .task_subagents
                    .insert(subagent_id, Some(snapshot));
                payload["status"] = json!("running");
                events.push(("subagent.updated", payload));
            }
            Some((event, status)) => {
                connection.task_subagents.insert(subagent_id, None);
                payload["status"] = json!(status);
                events.push((event, payload));
            }
            None => {
                connection
                    .task_subagents
                    .insert(subagent_id, Some(snapshot));
                payload["status"] = json!("running");
                events.push(("subagent.updated", payload));
            }
        }
    }
    // The call ended: whatever never settled did not finish.
    if matches!(
        update.get("status").and_then(Value::as_str),
        Some("completed" | "failed")
    ) {
        connection.task_calls.remove(tool_id);
        let prefix = format!("{tool_id}/");
        let open: Vec<String> = connection
            .task_subagents
            .iter()
            .filter(|(id, state)| id.starts_with(&prefix) && state.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for subagent_id in open {
            connection.task_subagents.insert(subagent_id.clone(), None);
            events.push((
                "subagent.cancelled",
                json!({
                    "provider": provider, "source": "provider", "scope": "message",
                    "subagentId": subagent_id, "providerItemId": tool_id, "status": "cancelled",
                }),
            ));
        }
    }
    events
}

/// The `subagent.started` of an omp `task` subagent the first time it shows.
fn omp_task_start(
    states: &mut BTreeMap<String, Option<Value>>,
    mut payload: Value,
    agent: &Value,
    events: &mut Vec<(&'static str, Value)>,
) {
    let Some(subagent_id) = payload["subagentId"].as_str().map(str::to_owned) else {
        return;
    };
    if states.contains_key(&subagent_id) {
        return;
    }
    states.insert(subagent_id, Some(Value::Null));
    // The subagent's name: omp rewrites `description` with its latest output.
    payload["title"] = agent.get("id").cloned().unwrap_or(Value::Null);
    payload["task"] = agent
        .get("assignment")
        .or_else(|| agent.get("task"))
        .cloned()
        .unwrap_or(Value::Null);
    payload["status"] = json!("running");
    events.push(("subagent.started", payload));
}

pub(super) fn grok_activity_event(params: &Value) -> Option<(&'static str, Value)> {
    let update = params.get("update")?;
    let kind = update.get("sessionUpdate")?.as_str()?;
    let event = match kind {
        "subagent_spawned" => "subagent.started",
        "subagent_progress" => "subagent.updated",
        "subagent_finished" => match update.get("status")?.as_str()? {
            "completed" => "subagent.completed",
            "failed" => "subagent.failed",
            "cancelled" => "subagent.cancelled",
            _ => return None,
        },
        "auto_compact_started" => "compaction.started",
        "auto_compact_completed" => "compaction.completed",
        "auto_compact_failed" => "compaction.failed",
        "auto_compact_cancelled" => "compaction.cancelled",
        "response_completed" if update.get("usage").is_some_and(Value::is_object) => {
            "usage.updated"
        }
        _ => return None,
    };
    if event.starts_with("subagent.") && !update.get("subagent_id").is_some_and(Value::is_string) {
        return None;
    }
    Some((
        event,
        json!({
            "provider": "grok-build", "source": "provider", "scope": "message",
            "nativeSessionId": params.get("sessionId"), "turnId": update.get("parent_prompt_id"),
            "subagentId": update.get("subagent_id"), "parentId": update.get("parent_session_id"),
            "title": update.get("subagent_type"), "task": update.get("description"),
            "result": update.get("output"), "status": update.get("status"), "error": update.get("error"),
            "messageId": update.get("message_id"), "usage": update.get("usage").map(|usage| normalize_grok_usage(usage, true)), "metadata": update,
        }),
    ))
}

async fn handle_ask_user_question(
    process: &mut (impl AcpWriter + ?Sized),
    message: &Value,
    params: Value,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), AppError> {
    let request_id = required_request_id(message, "Grok Build question")?;
    let questions = params
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AppError::InvalidRequest("Grok Build questions must be an array".to_owned())
        })?;
    if questions.is_empty() {
        return send_invalid_params(process, request_id, "questions must not be empty").await;
    }
    let mut answers = serde_json::Map::new();
    for (question_index, question) in questions.iter().enumerate() {
        let decision = match sink
            .request_permission(
                request_id_text(request_id),
                "question",
                question_text(question).unwrap_or("Grok Build has a question"),
                json!({ "question": question, "questionIndex": question_index }),
                Value::Array(question_permission_options(question, question_index)),
                cancel,
            )
            .await
        {
            Ok(decision) => decision,
            Err(error) => {
                send_result(process, request_id, json!({ "outcome": "cancelled" })).await?;
                return Err(error);
            }
        };
        if matches!(
            decision.outcome,
            PermissionOutcome::RejectOnce
                | PermissionOutcome::RejectAlways
                | PermissionOutcome::AllowAlways
        ) {
            return send_result(process, request_id, json!({ "outcome": "cancelled" })).await;
        }
        if let Some(provided) = decision
            .data
            .as_ref()
            .and_then(|data| data.get("answers").or(Some(data)))
            .and_then(Value::as_object)
        {
            answers.extend(provided.clone());
            continue;
        }
        let Some(Value::Object(answer)) =
            selected_question_answer(questions, decision.option_id.as_deref())
        else {
            return send_result(process, request_id, json!({ "outcome": "cancelled" })).await;
        };
        answers.extend(answer);
    }
    send_result(
        process,
        request_id,
        json!({ "outcome": "accepted", "answers": answers }),
    )
    .await
}

async fn handle_exit_plan_mode(
    process: &mut (impl AcpWriter + ?Sized),
    message: &Value,
    params: Value,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), AppError> {
    let request_id = required_request_id(message, "Grok Build plan approval")?;
    if !params.is_object() {
        return send_invalid_params(process, request_id, "plan parameters must be an object").await;
    }
    let decision = match sink
        .request_permission(
            request_id_text(request_id),
            "plan",
            "Approve Grok Build plan?",
            params.clone(),
            json!([
                { "optionId": "approve", "name": "Approve", "kind": "allow_once" },
                { "optionId": "cancel", "name": "Request changes", "kind": "reject_once" }
            ]),
            cancel,
        )
        .await
    {
        Ok(decision) => decision,
        Err(error) => {
            send_result(process, request_id, json!({ "outcome": "cancelled" })).await?;
            return Err(error);
        }
    };
    let result = match decision.outcome {
        PermissionOutcome::AllowOnce | PermissionOutcome::AllowAlways => {
            json!({ "outcome": "approved" })
        }
        PermissionOutcome::RejectOnce
        | PermissionOutcome::RejectAlways
        | PermissionOutcome::Answer
        | PermissionOutcome::AbortTurn => {
            let feedback = decision
                .data
                .as_ref()
                .and_then(|data| data.get("feedback"))
                .and_then(Value::as_str);
            match feedback {
                Some(feedback) => json!({ "outcome": "cancelled", "feedback": feedback }),
                None => json!({ "outcome": "cancelled" }),
            }
        }
    };
    send_result(process, request_id, result).await
}

async fn handle_mcp_elicit(
    process: &mut (impl AcpWriter + ?Sized),
    message: &Value,
    params: Value,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    default_title: &str,
) -> Result<(), AppError> {
    let request_id = required_request_id(message, "MCP elicitation")?;
    if !params.is_object() {
        return send_invalid_params(
            process,
            request_id,
            "elicitation parameters must be an object",
        )
        .await;
    }
    let title = params
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(default_title)
        .to_owned();
    let decision = match sink
        .request_permission(
            request_id_text(request_id),
            "elicitation",
            title,
            params,
            json!([
                { "optionId": "submit", "name": "Submit", "kind": "answer" },
                { "optionId": "cancel", "name": "Cancel", "kind": "reject_once" }
            ]),
            cancel,
        )
        .await
    {
        Ok(decision) => decision,
        Err(error) => {
            send_result(process, request_id, json!({ "action": "cancel" })).await?;
            return Err(error);
        }
    };
    let result = match decision.outcome {
        PermissionOutcome::Answer | PermissionOutcome::AllowOnce => decision
            .data
            .filter(Value::is_object)
            .map(|content| json!({ "action": "accept", "content": content }))
            .unwrap_or_else(|| json!({ "action": "cancel" })),
        _ => json!({ "action": "cancel" }),
    };
    send_result(process, request_id, result).await
}

fn extension_method(method: &str) -> &str {
    method.strip_prefix('_').unwrap_or(method)
}

fn required_request_id<'a>(message: &'a Value, context: &str) -> Result<&'a Value, AppError> {
    message
        .get("id")
        .ok_or_else(|| AppError::InvalidRequest(format!("{context} request is missing an id")))
}

fn request_id_text(id: &Value) -> String {
    id.as_str()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| id.to_string())
}

async fn send_result(
    process: &mut (impl AcpWriter + ?Sized),
    id: &Value,
    result: Value,
) -> Result<(), AppError> {
    process
        .write_response(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        .await
}

async fn send_invalid_params(
    process: &mut (impl AcpWriter + ?Sized),
    id: &Value,
    message: &str,
) -> Result<(), AppError> {
    process
        .write_response(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32602, "message": message }
        }))
        .await
}

fn question_text(question: &Value) -> Option<&str> {
    question
        .get("question")
        .or_else(|| question.get("prompt"))
        .and_then(Value::as_str)
}

fn question_permission_options(question: &Value, question_index: usize) -> Vec<Value> {
    let mut options = question
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, option)| {
            let label = option
                .as_str()
                .or_else(|| option.get("label").and_then(Value::as_str))
                .or_else(|| option.get("name").and_then(Value::as_str))
                .or_else(|| option.get("value").and_then(Value::as_str))?;
            Some(json!({
                "optionId": format!("answer:{question_index}:{index}"),
                "name": label,
                "kind": "answer"
            }))
        })
        .collect::<Vec<_>>();
    options.push(json!({
        "optionId": "cancel",
        "name": "Cancel",
        "kind": "reject_once"
    }));
    options
}

fn selected_question_answer(questions: &[Value], option_id: Option<&str>) -> Option<Value> {
    let (kind, question_index, option_index) =
        option_id?.split_once(':').and_then(|(kind, rest)| {
            let (question, option) = rest.split_once(':')?;
            Some((
                kind,
                question.parse::<usize>().ok()?,
                option.parse::<usize>().ok()?,
            ))
        })?;
    if kind != "answer" {
        return None;
    }
    let question = questions.get(question_index)?;
    let question_text = question
        .get("question")
        .or_else(|| question.get("prompt"))
        .and_then(Value::as_str)?;
    let option = question.get("options")?.as_array()?.get(option_index)?;
    let answer = option
        .as_str()
        .or_else(|| option.get("label").and_then(Value::as_str))
        .or_else(|| option.get("name").and_then(Value::as_str))
        .or_else(|| option.get("value").and_then(Value::as_str))?;
    let mut answers = serde_json::Map::new();
    answers.insert(question_text.to_owned(), json!([answer]));
    Some(Value::Object(answers))
}

async fn authenticate_if_requested(
    process: &mut JsonLineProcess,
    initialize: &Value,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    provider: ProviderKind,
    options: &AcpRuntimeOptions,
    connection: &mut AcpConnectionState,
) -> Result<(), AppError> {
    if !options.authenticate {
        return Ok(());
    }
    let Some(selected) = select_auth_method(initialize, options.auth_method.as_deref(), provider)?
    else {
        return Ok(());
    };
    let mut params = json!({ "methodId": selected });
    if let Some(meta) = &options.auth_meta {
        params["_meta"] = meta.clone();
    }
    let request_id = send_request(process, "authenticate", params).await?;
    wait_for_response_with_timeout(
        process,
        &request_id,
        sink,
        cancel,
        provider,
        true,
        AutoApprove::Mediate,
        connection,
        options.auth_timeout,
    )
    .await?;
    Ok(())
}

pub(super) fn select_auth_method(
    initialize: &Value,
    configured: Option<&str>,
    provider: ProviderKind,
) -> Result<Option<String>, AppError> {
    let advertised = initialize
        .get("authMethods")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|method| method.get("id").and_then(Value::as_str))
        .collect::<Vec<_>>();
    if advertised.is_empty() {
        return Ok(None);
    }
    let configured = configured
        .map(str::trim)
        .filter(|method| !method.is_empty());
    let selected = configured
        .or_else(|| {
            initialize
                .pointer("/_meta/defaultAuthMethodId")
                .and_then(Value::as_str)
        })
        .or_else(|| advertised.contains(&"cached_token").then_some("cached_token"))
        .or_else(|| (advertised.len() == 1).then_some(advertised[0]))
        .ok_or_else(|| {
            AppError::ProviderUnavailable(format!(
                "{} advertised multiple authentication methods but no default; configure an auth method",
                provider.as_str()
            ))
        })?;
    if !advertised.contains(&selected) {
        return Err(AppError::ProviderUnavailable(format!(
            "authentication method '{selected}' is not advertised by {}",
            provider.as_str()
        )));
    }
    if let Some((headless, hint)) = quirks(provider).headless_auth {
        if !headless(selected) {
            return Err(AppError::ProviderUnavailable(format!(
                "authentication method '{selected}' requires interaction; {hint}"
            )));
        }
    }
    Ok(Some(selected.to_owned()))
}

pub(super) fn is_grok_headless_auth_method(method: &str) -> bool {
    matches!(method, "cached_token" | "xai.api_key")
}

#[derive(Clone, Copy)]
struct SessionConfigContext<'a> {
    session_id: &'a str,
    provider: ProviderKind,
    runtime: &'a AcpRuntimeOptions,
    auto_approve: AutoApprove,
    /// The `mode` config value to request, see [`requested_session_mode`].
    session_mode: Option<&'static str>,
}

/// The `mode` config value a prompt requests (`quirks.session_mode`). When it
/// asks for `auto` and the session does not offer it, the provider's
/// `auto_mode_fallback` runs instead: TodeX's own tools ask as in `ask`, and
/// the turn says so with `auto_mode_unavailable`.
async fn requested_session_mode(
    provider: ProviderKind,
    tool_mode: Option<&super::types::TurnModeHandle>,
    prompt: &DriverPrompt,
    options: Option<&[SessionConfigOption]>,
    sink: &DriverEventSink,
) -> Result<Option<&'static str>, AppError> {
    let quirks = quirks(provider);
    let requested = quirks.session_mode.and_then(|mode| mode(prompt));
    let (Some("auto"), Some(fallback)) = (requested, quirks.auto_mode_fallback) else {
        return Ok(requested);
    };
    if options.is_some_and(|options| config_offers(options, "mode", "auto")) {
        return Ok(requested);
    }
    if let Some(mode) = tool_mode {
        mode.downgrade_to_ask(prompt.work_mode.as_deref().unwrap_or("implement"));
    }
    sink.emit(
        "provider.event",
        json!({
            "provider": provider.as_str(),
            "providerMethod": "auto_mode_unavailable",
            "metadata": {
                "reason": format!(
                    "This {} account does not offer the agent's Auto mode; the turn asks for approval as in ask mode.",
                    super::profile::profile(provider).display_name
                ),
            },
        }),
    )
    .await?;
    Ok(Some(fallback))
}

/// Whether the select option `config_id` offers `value`.
fn config_offers(options: &[SessionConfigOption], config_id: &str, value: &str) -> bool {
    use agent_client_protocol::schema::v1::{SessionConfigKind, SessionConfigSelectOptions};
    options
        .iter()
        .find(|option| option.id.0.as_ref() == config_id)
        .is_some_and(|option| match &option.kind {
            SessionConfigKind::Select(select) => match &select.options {
                SessionConfigSelectOptions::Ungrouped(options) => options
                    .iter()
                    .any(|option| option.value.0.as_ref() == value),
                SessionConfigSelectOptions::Grouped(groups) => groups
                    .iter()
                    .flat_map(|group| &group.options)
                    .any(|option| option.value.0.as_ref() == value),
                _ => false,
            },
            _ => false,
        })
}

#[allow(clippy::too_many_arguments)]
async fn apply_requested_config(
    process: &mut JsonLineProcess,
    options: Option<&[SessionConfigOption]>,
    legacy_models: Option<&Value>,
    prompt: &DriverPrompt,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    context: SessionConfigContext<'_>,
    connection: &mut AcpConnectionState,
) -> Result<Option<Vec<SessionConfigOption>>, AppError> {
    if options.is_none() && context.runtime.legacy_model_state {
        apply_legacy_model_config(
            process,
            legacy_models,
            prompt,
            sink,
            cancel,
            context,
            connection,
        )
        .await?;
        return Ok(None);
    }
    // Agents name the per-model thinking-level option differently (OpenCode
    // `effort`, Devin `thought_level`, plain ACP `reasoning_effort`).
    let quirks = quirks(context.provider);
    let mut requested_configs = vec![
        ("model", prompt.model.as_deref()),
        (quirks.effort_config, prompt.reasoning_effort.as_deref()),
    ];
    if quirks.session_mode.is_some() {
        requested_configs.push(("mode", context.session_mode));
    }
    let mut current_options = options.map(<[SessionConfigOption]>::to_vec);
    for (config_id, requested) in requested_configs {
        let Some(requested) = requested else {
            continue;
        };
        let supported = current_options.as_deref().is_some_and(|options| {
            options
                .iter()
                .any(|option| option.id.0.as_ref() == config_id)
        });
        if !supported {
            if context.runtime.allow_cli_config_fallback {
                continue;
            }
            return Err(AppError::Unsupported(format!(
                "{} does not expose session config option '{config_id}'",
                context.provider.as_str()
            )));
        }
        // The session already reports this value (a resident session keeps
        // it from the last turn, a new one from session/new|load|resume).
        if current_options
            .as_deref()
            .is_some_and(|options| config_current_value(options, config_id) == Some(requested))
        {
            continue;
        }
        let request_id = send_request(
            process,
            "session/set_config_option",
            json!({
                "sessionId": context.session_id,
                "configId": config_id,
                "value": requested,
            }),
        )
        .await?;
        let response = wait_for_response(
            process,
            &request_id,
            sink,
            cancel,
            context.provider,
            true,
            context.auto_approve,
            connection,
        )
        .await?;
        let response: SetSessionConfigOptionResponse =
            serde_json::from_value(response).map_err(|error| {
                AppError::InvalidRequest(format!(
                    "invalid ACP session/set_config_option response: {error}"
                ))
            })?;
        current_options = Some(response.config_options);
        // Cache each acknowledged value at once: a later failure in this turn
        // must not leave the session believing an older value.
        if let (Some((_, session)), Some(options)) = (&mut connection.session, &current_options) {
            session["configOptions"] = serde_json::to_value(options)?;
        }
    }
    if let Some(options) = &current_options {
        if let Some(effective) = config_effective(&serde_json::to_value(options)?) {
            sink.emit("turn.configuration", json!({"provider":context.provider.as_str(), "source":"provider-confirmed", "effectiveConfig":effective, "effectiveFrom":"current-turn"})).await?;
        }
    }
    Ok(current_options)
}

/// The `currentValue` of the select option `config_id`.
fn config_current_value<'a>(
    options: &'a [SessionConfigOption],
    config_id: &str,
) -> Option<&'a str> {
    use agent_client_protocol::schema::v1::SessionConfigKind;
    options
        .iter()
        .find(|option| option.id.0.as_ref() == config_id)
        .and_then(|option| match &option.kind {
            SessionConfigKind::Select(select) => Some(select.current_value.0.as_ref()),
            _ => None,
        })
}

/// Devin session modes map the product permission modes onto its native
/// ask / accept-edits / plan / bypass selector. Plan work always wins.
pub(super) fn devin_session_mode(prompt: &DriverPrompt) -> Option<&'static str> {
    if prompt.work_mode.as_deref() == Some("plan") {
        return Some("plan");
    }
    // Devin has no auto-approval tier: `accept-edits` still prompts for shell
    // commands and is the only mode that surfaces approval requests, so both
    // `ask` and a stale `auto` selection resolve to it. Devin's own `ask` mode
    // is read-only Q&A, which is not what manual approval means here.
    // Restated on every turn, also without a mode (the `ask` default): a
    // resident session otherwise stays in the `bypass` an earlier
    // `full-access` turn set.
    match prompt.permission_mode.as_deref() {
        Some("full-access") => Some("bypass"),
        _ => Some("accept-edits"),
    }
}

/// OpenCode session modes are only build/plan; always restate the mode so a
/// session left in plan mode returns to build on the next implement turn.
pub(super) fn opencode_session_mode(prompt: &DriverPrompt) -> Option<&'static str> {
    Some(if prompt.work_mode.as_deref() == Some("plan") {
        "plan"
    } else {
        "build"
    })
}

async fn apply_legacy_model_config(
    process: &mut JsonLineProcess,
    models: Option<&Value>,
    prompt: &DriverPrompt,
    sink: &DriverEventSink,
    cancel: &mut watch::Receiver<bool>,
    context: SessionConfigContext<'_>,
    connection: &mut AcpConnectionState,
) -> Result<(), AppError> {
    if prompt.model.is_none() && prompt.reasoning_effort.is_none() {
        return Ok(());
    }
    let model_id = prompt.model.as_deref().or_else(|| {
        models
            .and_then(|value| value.get("currentModelId"))
            .and_then(Value::as_str)
    });
    let Some(model_id) = model_id else {
        if context.runtime.allow_cli_config_fallback {
            return Ok(());
        }
        return Err(AppError::Unsupported(
            "Grok Build did not expose a model for session configuration".to_owned(),
        ));
    };
    let model = models
        .and_then(|value| value.get("availableModels"))
        .and_then(Value::as_array)
        .and_then(|models| {
            models.iter().find(|model| {
                model
                    .get("modelId")
                    .or_else(|| model.get("id"))
                    .and_then(Value::as_str)
                    == Some(model_id)
            })
        });
    let mut meta = serde_json::Map::new();
    if let Some(effort) = prompt.reasoning_effort.as_deref() {
        let supports_effort = model
            .and_then(|model| model.pointer("/_meta/supportsReasoningEffort"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !supports_effort {
            if context.runtime.allow_cli_config_fallback {
                return Ok(());
            }
            return Err(AppError::Unsupported(format!(
                "Grok Build model '{model_id}' does not support reasoning effort"
            )));
        }
        meta.insert("reasoningEffort".to_owned(), json!(effort));
    }
    let mut request = json!({ "sessionId": context.session_id, "modelId": model_id });
    if !meta.is_empty() {
        request["_meta"] = Value::Object(meta);
    }
    let request_id = send_request(process, "session/set_model", request).await?;
    wait_for_response(
        process,
        &request_id,
        sink,
        cancel,
        context.provider,
        true,
        context.auto_approve,
        connection,
    )
    .await?;
    Ok(())
}

/// Pick the option a client-side auto-approval should select. Neither mode
/// prefers `allow_always`: the agent would remember it for the rest of its
/// resident session, so a later `ask` turn would never be asked. `auto`
/// selects `allow_once` only; `full-access` falls back to `allow_always` when
/// that is all the request offers. Requests without such an option return
/// `None` and fall back to user mediation.
fn auto_select_permission_option(
    request: &RequestPermissionRequest,
    auto_approve: AutoApprove,
) -> Option<PermissionOption> {
    let find = |kind: PermissionOptionKind| {
        request
            .options
            .iter()
            .find(|option| option.kind == kind)
            .cloned()
    };
    match auto_approve {
        AutoApprove::Mediate => None,
        AutoApprove::Once => find(PermissionOptionKind::AllowOnce),
        AutoApprove::Always => find(PermissionOptionKind::AllowOnce)
            .or_else(|| find(PermissionOptionKind::AllowAlways)),
    }
}

/// Record a client-side auto-approval in the journal without emitting a
/// `permission.requested` frame, so neither the conversation status nor any
/// client treats it as a pending user prompt.
async fn emit_auto_permission(
    sink: &DriverEventSink,
    details: Value,
    provider_request_id: String,
    outcome: &str,
    option_id: &str,
) -> Result<(), AppError> {
    let permission_id = format!("perm_{}", uuid::Uuid::new_v4().simple());
    sink.emit(
        "permission.resolved",
        json!({
            "permissionId": permission_id,
            "providerRequestId": provider_request_id,
            "kind": "tool",
            "title": "Allow ACP tool call?",
            "details": details,
            "outcome": outcome,
            "optionId": option_id,
            "autoApproved": true,
        }),
    )
    .await?;
    Ok(())
}

fn select_acp_option(
    request: &RequestPermissionRequest,
    decision: &super::types::PermissionDecision,
) -> Result<String, AppError> {
    let expected_kind = match decision.outcome {
        PermissionOutcome::AllowOnce => PermissionOptionKind::AllowOnce,
        PermissionOutcome::AllowAlways => PermissionOptionKind::AllowAlways,
        PermissionOutcome::RejectOnce => PermissionOptionKind::RejectOnce,
        PermissionOutcome::RejectAlways => PermissionOptionKind::RejectAlways,
        PermissionOutcome::Answer | PermissionOutcome::AbortTurn => {
            return Err(AppError::InvalidRequest(
                "answer outcome cannot authorize an ACP tool permission".to_owned(),
            ));
        }
    };
    if let Some(option_id) = &decision.option_id {
        let matching = request
            .options
            .iter()
            .filter(|option| option.option_id.0.as_ref() == option_id)
            .collect::<Vec<_>>();
        if matching.len() != 1 {
            return Err(AppError::InvalidRequest(
                "selected ACP permission option is missing or ambiguous".to_owned(),
            ));
        }
        if matching[0].kind != expected_kind {
            return Err(AppError::InvalidRequest(
                "selected ACP permission option does not match the declared outcome".to_owned(),
            ));
        }
        return Ok(option_id.clone());
    }
    request
        .options
        .iter()
        .find(|option| option.kind == expected_kind)
        .map(|option| option.option_id.0.to_string())
        .ok_or_else(|| {
            AppError::InvalidRequest(format!(
                "ACP permission request has no option matching {}",
                expected_kind_name(expected_kind)
            ))
        })
}

fn expected_kind_name(kind: PermissionOptionKind) -> &'static str {
    match kind {
        PermissionOptionKind::AllowOnce => "allow_once",
        PermissionOptionKind::AllowAlways => "allow_always",
        PermissionOptionKind::RejectOnce => "reject_once",
        PermissionOptionKind::RejectAlways => "reject_always",
        _ => "unknown",
    }
}

/// Every request gets a fresh JSON-RPC id: when a wait aborts early (timeout,
/// cancellation, emit failure) the agent's late response stays queued on
/// stdout, and a reused id would let the next wait consume it as its own answer.
async fn send_request(
    process: &mut JsonLineProcess,
    method: &str,
    params: impl serde::Serialize,
) -> Result<String, AppError> {
    let id = super::rpc::fresh_id(method);
    process
        .send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": serde_json::to_value(params)?,
        }))
        .await?;
    Ok(id)
}

async fn send_notification(
    process: &mut JsonLineProcess,
    method: &str,
    params: impl serde::Serialize,
) -> Result<(), AppError> {
    process
        .send(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": serde_json::to_value(params)?,
        }))
        .await
}

fn jsonrpc_id(message: &Value) -> Option<&str> {
    message.get("id").and_then(Value::as_str)
}

/// Shared ACP probe helper: drains trailing `session/update` notifications
/// after `session/new` until `drain` expires or an `available_commands_update`
/// arrives, answering any unsupported server-initiated probe requests with
/// JSON-RPC method-not-found (`-32601`).
pub(super) async fn drain_probe_command_updates(
    process: &mut JsonLineProcess,
    drain: Duration,
    updates: &mut Vec<Value>,
) -> Result<(), AppError> {
    let deadline = tokio::time::Instant::now() + drain;
    loop {
        let read = tokio::time::timeout_at(deadline, process.read()).await;
        let Ok(Ok(Some(message))) = read else {
            break;
        };
        if message.get("method").and_then(Value::as_str) == Some("session/update") {
            let update = message.get("params").cloned().unwrap_or(Value::Null);
            let is_commands = update
                .pointer("/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("available_commands_update");
            updates.push(update);
            if is_commands {
                break;
            }
        } else if let Some(request_id) = message
            .get("id")
            .filter(|_| message.get("method").is_some())
        {
            process
                .send(&json!({
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": {
                        "code": -32601,
                        "message": "client capability is not supported during probe"
                    }
                }))
                .await?;
        }
    }
    Ok(())
}

/// Extracts the latest `availableCommands` catalog from ACP probe updates.
pub(super) fn parse_probe_commands(
    updates: &[Value],
) -> Vec<super::types::ProviderCommandDescriptor> {
    updates
        .iter()
        .rev()
        .find_map(|update| {
            update
                .pointer("/update/availableCommands")
                .filter(|commands| commands.is_array())
                .cloned()
        })
        .map(|commands| {
            super::grok::parse_commands(&json!({ "_meta": { "availableCommands": commands } }))
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devin_session_mode_maps_permission_and_work_modes() {
        let mut prompt = image_prompt();
        prompt.permission_mode = Some("ask".to_owned());
        assert_eq!(devin_session_mode(&prompt), Some("accept-edits"));
        prompt.permission_mode = Some("auto".to_owned());
        assert_eq!(devin_session_mode(&prompt), Some("accept-edits"));
        prompt.permission_mode = Some("full-access".to_owned());
        assert_eq!(devin_session_mode(&prompt), Some("bypass"));
        // A turn without a mode does not inherit the previous turn's bypass.
        prompt.permission_mode = None;
        assert_eq!(devin_session_mode(&prompt), Some("accept-edits"));
        prompt.permission_mode = Some("accept-edits".to_owned());
        assert_eq!(devin_session_mode(&prompt), Some("accept-edits"));
        prompt.permission_mode = Some("auto".to_owned());
        prompt.work_mode = Some("plan".to_owned());
        assert_eq!(devin_session_mode(&prompt), Some("plan"));
    }

    #[test]
    fn devin_usage_normalizes_notifications_and_prompt_results() {
        let update = json!({
            "used": 12466, "size": 262000,
            "_meta": {
                "cognition.ai/inputTokens": 12422,
                "cognition.ai/outputTokens": 44
            }
        });
        let usage = normalize_devin_usage(&update);
        assert_eq!(usage["input"], 12422);
        assert_eq!(usage["output"], 44);
        assert_eq!(usage["total"], 12466);
        assert_eq!(usage["contextWindow"], 262000);

        let result = json!({"totalTokens": 12466, "inputTokens": 12422, "outputTokens": 44});
        let usage = normalize_devin_usage(&result);
        assert_eq!(usage["input"], 12422);
        assert_eq!(usage["total"], 12466);
        assert!(usage["contextWindow"].is_null());
    }

    #[test]
    fn dsh_controls_set_model_before_reasoning_effort() {
        let commands = dsh_control_requests(
            &ProviderControl::Configure {
                model: Some(r#"["deepseek-official","deepseek-v4-pro"]"#.to_owned()),
                reasoning_effort: Some("max".to_owned()),
            },
            "dsh-native",
        )
        .unwrap();
        let configs: Vec<_> = commands
            .iter()
            .map(|(method, params)| {
                assert_eq!(method, "session/set_config_option");
                assert_eq!(params["sessionId"], "dsh-native");
                params["configId"].as_str().unwrap()
            })
            .collect();
        assert_eq!(configs, ["model", "reasoning_effort"]);
        assert_eq!(
            commands[0].1["value"],
            r#"["deepseek-official","deepseek-v4-pro"]"#
        );
        for control in [
            ProviderControl::Steer {
                text: "redirect".to_owned(),
            },
            ProviderControl::QueueList,
        ] {
            assert!(matches!(
                dsh_control_requests(&control, "dsh-native"),
                Err(AppError::Unsupported(_))
            ));
        }
    }

    #[test]
    fn devin_controls_use_plain_string_config_values() {
        let commands = devin_control_requests(
            &ProviderControl::Configure {
                model: Some("claude-opus-5-low".to_owned()),
                reasoning_effort: None,
            },
            "devin-native",
        )
        .unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].0, "session/set_config_option");
        assert_eq!(commands[0].1["configId"], "model");
        assert_eq!(commands[0].1["value"], "claude-opus-5-low");
        assert!(matches!(
            devin_control_requests(
                &ProviderControl::Steer {
                    text: "redirect".to_owned()
                },
                "devin-native"
            ),
            Err(AppError::Unsupported(_))
        ));
        let effort = devin_control_requests(
            &ProviderControl::Configure {
                model: None,
                reasoning_effort: Some("high".to_owned()),
            },
            "devin-native",
        )
        .unwrap();
        assert_eq!(effort.len(), 1);
        assert_eq!(effort[0].0, "session/set_config_option");
        assert_eq!(effort[0].1["configId"], "thought_level");
        assert_eq!(effort[0].1["value"], "high");
        assert!(matches!(
            devin_control_requests(&ProviderControl::QueueList, "devin-native"),
            Err(AppError::Unsupported(_))
        ));
    }

    fn image_prompt() -> DriverPrompt {
        DriverPrompt {
            turn_id: "turn-1".to_owned(),
            text: "inspect this".to_owned(),
            content: vec![super::super::types::DriverPromptContent::Image {
                data: "aGVsbG8=".to_owned(),
                mime_type: "image/png".to_owned(),
            }],
            skills: Vec::new(),
            model: None,
            reasoning_effort: None,
            permission_mode: None,
            work_mode: None,
            permission_profile: None,
            sandbox_mode: None,
            approval_policy: None,
            after_plan: None,
            replan: None,
        }
    }

    #[test]
    fn acp_prompt_serializes_images_as_protocol_content_blocks() {
        let mut value = serde_json::to_value(PromptRequest::new(
            "session-1".to_owned(),
            acp_prompt_content(&image_prompt()),
        ))
        .unwrap();
        normalize_acp_image_wire(&mut value);
        assert_eq!(value["prompt"][0]["type"], "text");
        assert_eq!(value["prompt"][1]["type"], "image");
        assert_eq!(value["prompt"][1]["data"], "aGVsbG8=");
        assert_eq!(value["prompt"][1]["mime_type"], "image/png");
        assert!(value["prompt"][1].get("mimeType").is_none());
    }

    fn request(options: Value) -> RequestPermissionRequest {
        serde_json::from_value(json!({
            "sessionId": "session-1",
            "toolCall": { "toolCallId": "tool-1" },
            "options": options,
        }))
        .expect("fixture ACP permission request")
    }

    fn decision(outcome: PermissionOutcome) -> super::super::types::PermissionDecision {
        super::super::types::PermissionDecision {
            outcome,
            option_id: None,
            data: None,
        }
    }

    #[test]
    fn auto_approval_never_prefers_a_remembered_grant() {
        let both = request(json!([
            { "optionId": "always", "name": "Always", "kind": "allow_always" },
            { "optionId": "once", "name": "Once", "kind": "allow_once" },
            { "optionId": "reject", "name": "Reject", "kind": "reject_once" }
        ]));
        let always_only = request(json!([
            { "optionId": "always", "name": "Always", "kind": "allow_always" },
            { "optionId": "reject", "name": "Reject", "kind": "reject_once" }
        ]));
        let selected = |request: &RequestPermissionRequest, mode| {
            auto_select_permission_option(request, mode).map(|option| option.option_id.to_string())
        };
        assert_eq!(selected(&both, AutoApprove::Once).as_deref(), Some("once"));
        assert_eq!(
            selected(&both, AutoApprove::Always).as_deref(),
            Some("once")
        );
        // `auto` leaves a grant the agent would remember to the user.
        assert_eq!(selected(&always_only, AutoApprove::Once), None);
        assert_eq!(
            selected(&always_only, AutoApprove::Always).as_deref(),
            Some("always")
        );
        assert_eq!(selected(&both, AutoApprove::Mediate), None);
    }

    #[test]
    fn permission_selection_preserves_reject_semantics_when_options_are_reordered() {
        let request = request(json!([
            { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
            { "optionId": "reject", "name": "Reject", "kind": "reject_once" }
        ]));
        assert_eq!(
            select_acp_option(&request, &decision(PermissionOutcome::RejectOnce)).unwrap(),
            "reject"
        );
    }

    #[test]
    fn permission_selection_rejects_missing_semantic_option() {
        let request = request(json!([
            { "optionId": "allow", "name": "Allow", "kind": "allow_once" }
        ]));
        assert!(matches!(
            select_acp_option(&request, &decision(PermissionOutcome::RejectOnce)),
            Err(AppError::InvalidRequest(message)) if message.contains("reject_once")
        ));
    }

    #[test]
    fn permission_selection_rejects_option_outcome_mismatch() {
        let request = request(json!([
            { "optionId": "reject", "name": "Reject", "kind": "reject_always" }
        ]));
        let mut decision = decision(PermissionOutcome::AllowAlways);
        decision.option_id = Some("reject".to_owned());
        assert!(matches!(
            select_acp_option(&request, &decision),
            Err(AppError::InvalidRequest(message)) if message.contains("does not match")
        ));
    }

    #[test]
    fn answer_outcome_cannot_authorize_an_acp_tool_permission() {
        let request = request(json!([
            { "optionId": "allow", "name": "Allow", "kind": "allow_once" }
        ]));
        assert!(matches!(
            select_acp_option(&request, &decision(PermissionOutcome::Answer)),
            Err(AppError::InvalidRequest(message)) if message.contains("cannot authorize")
        ));
    }

    #[test]
    fn grok_authentication_only_allows_known_headless_methods() {
        assert!(is_grok_headless_auth_method("cached_token"));
        assert!(is_grok_headless_auth_method("xai.api_key"));
        assert!(!is_grok_headless_auth_method("grok.com"));
        assert!(!is_grok_headless_auth_method("oidc"));
        assert!(!is_grok_headless_auth_method("future-browser-flow"));
    }

    #[test]
    fn acp_profile_auth_method_selects_single_advertised_method() {
        let initialize = json!({ "authMethods": [{ "id": "devin-browser" }] });
        assert_eq!(
            select_auth_method(&initialize, None, ProviderKind::Acp)
                .unwrap()
                .as_deref(),
            Some("devin-browser")
        );
    }

    #[test]
    fn acp_profile_auth_method_honors_configured_choice() {
        let initialize = json!({ "authMethods": [{ "id": "a" }, { "id": "b" }] });
        assert_eq!(
            select_auth_method(&initialize, Some("b"), ProviderKind::Acp)
                .unwrap()
                .as_deref(),
            Some("b")
        );
        assert!(matches!(
            select_auth_method(&initialize, None, ProviderKind::Acp),
            Err(AppError::ProviderUnavailable(message)) if message.contains("multiple authentication methods")
        ));
        assert!(matches!(
            select_auth_method(&initialize, Some("missing"), ProviderKind::Acp),
            Err(AppError::ProviderUnavailable(message)) if message.contains("not advertised")
        ));
        assert_eq!(
            select_auth_method(&json!({}), Some("a"), ProviderKind::Acp).unwrap(),
            None
        );
    }

    #[test]
    fn acp_profile_runtime_options_resolve_api_key_from_profile_env() {
        let profile = AcpProfileConfig {
            command: "devin".to_owned(),
            args: vec!["acp".to_owned()],
            env: BTreeMap::from([("TODEX_TEST_ACP_KEY_3f9b1c".to_owned(), "secret".to_owned())]),
            auth_method: None,
            api_key_env: Some("TODEX_TEST_ACP_KEY_3f9b1c".to_owned()),
            resident: true,
        };
        let options = profile_runtime_options(&profile).unwrap();
        assert!(options.authenticate);
        assert_eq!(options.auth_meta, Some(json!({ "api_key": "secret" })));
    }

    #[test]
    fn acp_profile_runtime_options_require_configured_api_key_env() {
        let profile = AcpProfileConfig {
            command: "devin".to_owned(),
            args: vec!["acp".to_owned()],
            env: BTreeMap::new(),
            auth_method: None,
            api_key_env: Some("TODEX_TEST_ACP_MISSING_7c2d4e".to_owned()),
            resident: true,
        };
        assert!(matches!(
            profile_runtime_options(&profile),
            Err(AppError::ProviderUnavailable(message)) if message.contains("api_key_env")
        ));
        let profile = AcpProfileConfig {
            api_key_env: None,
            ..profile
        };
        let options = profile_runtime_options(&profile).unwrap();
        assert!(!options.authenticate);
        assert_eq!(options.auth_meta, None);
    }

    #[test]
    fn acp_profile_runtime_options_extend_timeout_for_interactive_auth() {
        let profile = AcpProfileConfig {
            command: "devin".to_owned(),
            args: vec!["acp".to_owned()],
            env: BTreeMap::new(),
            auth_method: Some("devin-browser".to_owned()),
            api_key_env: None,
            resident: true,
        };
        let options = profile_runtime_options(&profile).unwrap();
        assert_eq!(options.auth_timeout, Some(INTERACTIVE_AUTH_TIMEOUT));

        let profile = AcpProfileConfig {
            env: BTreeMap::from([("TODEX_TEST_ACP_KEY_8a1f02".to_owned(), "secret".to_owned())]),
            api_key_env: Some("TODEX_TEST_ACP_KEY_8a1f02".to_owned()),
            ..profile
        };
        let options = profile_runtime_options(&profile).unwrap();
        assert_eq!(options.auth_timeout, None);
    }

    #[test]
    fn grok_questions_keep_question_and_option_indexes() {
        let questions = json!([
            { "question": "First?", "options": [{ "label": "A" }, { "label": "B" }] },
            { "question": "Second?", "options": ["C"] }
        ]);
        let questions = questions.as_array().unwrap();
        assert_eq!(
            question_permission_options(&questions[1], 1)[0]["optionId"],
            "answer:1:0"
        );
        assert_eq!(
            selected_question_answer(questions, Some("answer:1:0")).unwrap(),
            json!({ "Second?": ["C"] })
        );
    }
    #[test]
    fn grok_extension_activity_preserves_actual_failure_status() {
        let event = super::grok_activity_event(&json!({"sessionId":"parent", "update":{"sessionUpdate":"subagent_finished", "subagent_id":"child", "status":"failed", "error":"failure"}})).unwrap();
        assert_eq!(event.0, "subagent.failed");
        assert_eq!(event.1["subagentId"], "child");
        assert!(super::grok_activity_event(
            &json!({"update":{"sessionUpdate":"subagent_finished", "status":"unknown"}})
        )
        .is_none());
    }
    #[test]
    fn grok_usage_unifies_response_and_prompt_cache_semantics_without_inventing_missing_counts() {
        let response = normalize_grok_usage(
            &json!({"input_tokens":20,"output_tokens":10,"cache_read_input_tokens":50,"cache_creation_input_tokens":30}),
            true,
        );
        let prompt = normalize_grok_usage(
            &json!({"inputTokens":100,"outputTokens":10,"cachedReadTokens":50,"cacheCreationTokens":30,"totalTokens":110}),
            false,
        );
        assert_eq!(response["last"], prompt["last"]);
        assert_eq!(response["last"]["total"], 110);
        assert_eq!(prompt["cacheSemantics"], "included");
        let absent = normalize_grok_usage(&json!({"usageIsIncomplete":true}), false);
        assert_eq!(absent["last"], json!({}));
        assert_eq!(absent["raw"]["usageIsIncomplete"], true);
        let missing_cache =
            normalize_grok_usage(&json!({"input_tokens":20,"output_tokens":10}), true);
        assert!(missing_cache["last"].get("input").is_none());
        assert!(missing_cache["last"].get("total").is_none());
    }

    #[test]
    fn grok_error_metadata_keeps_partial_prompt_usage() {
        let message = json!({"error":{"message":"failed","data":{"promptUsage":{"inputTokens":8,"usageIsIncomplete":true}}}});
        assert_eq!(
            prompt_metadata(&message).unwrap()["promptUsage"]["inputTokens"],
            8
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn devin_internal_notifications_and_repeated_commands_are_not_journalled() {
        let root =
            std::env::temp_dir().join(format!("todex-acp-noise-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let store = crate::conversation::ConversationStore::new(root.join("data"))
            .await
            .unwrap();
        let manifest = store
            .create(crate::conversation::ConversationManifest::new(
                ProviderKind::Devin,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let hub = crate::conversation::ConversationEventHub::default();
        let mut events = hub.subscribe(&manifest.id);
        let sink = DriverEventSink::new(
            store,
            hub,
            crate::provider::types::PermissionBroker::default(),
            &manifest.id,
        );
        let mut process = JsonLineProcess::spawn(&CommandSpec::new("/bin/cat", &root))
            .await
            .unwrap();
        let (_tx, mut cancel) = watch::channel(false);
        let mut connection = AcpConnectionState::default();

        let commands = json!({
            "jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
                "sessionUpdate":"available_commands_update",
                "availableCommands":[{"name":"/help","description":"Help"}]
            }}
        });
        for message in [
            commands.clone(),
            commands,
            // A genuinely different catalog inside the coalescing window is
            // still suppressed; churning announcements would otherwise flood
            // the journal while MCP servers register.
            json!({
                "jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
                    "sessionUpdate":"available_commands_update",
                    "availableCommands":[{"name":"/help","description":"Help"},{"name":"/new","description":"New"}]
                }}
            }),
            json!({"jsonrpc":"2.0","method":"_cognition.ai/output","params":{"message":"MCP log"}}),
            json!({"jsonrpc":"2.0","method":"_cognition.ai/mcp/serversChanged","params":{}}),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"_cognition.ai/turn_stats","usedTokens":7}}}),
        ] {
            handle_acp_message(
                &mut process,
                message,
                &sink,
                &mut cancel,
                ProviderKind::Devin,
                true,
                AutoApprove::Mediate,
                &mut connection,
            )
            .await
            .unwrap();
        }

        let mut types = Vec::new();
        while let Ok(event) = events.try_recv() {
            types.push(event.event_type.clone());
        }
        assert_eq!(types, ["provider.commands.updated"]);
        process.terminate().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn initialize_advertises_subagent_support_only_for_devin() {
        let devin = serde_json::to_value(initialize_request(ProviderKind::Devin)).unwrap();
        assert_eq!(
            devin.pointer("/clientCapabilities/_meta/cognition.ai~1subagentSupport"),
            Some(&json!(true))
        );
        for provider in [
            ProviderKind::Acp,
            ProviderKind::GrokBuild,
            ProviderKind::Opencode,
        ] {
            let request = serde_json::to_value(initialize_request(provider)).unwrap();
            assert!(request.pointer("/clientCapabilities/_meta").is_none());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn devin_subagent_updates_emit_lifecycle_and_owned_events() {
        let root = std::env::temp_dir().join(format!(
            "todex-acp-subagent-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let store = crate::conversation::ConversationStore::new(root.join("data"))
            .await
            .unwrap();
        let manifest = store
            .create(crate::conversation::ConversationManifest::new(
                ProviderKind::Devin,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let sink = DriverEventSink::new(
            store.clone(),
            crate::conversation::ConversationEventHub::default(),
            crate::provider::types::PermissionBroker::default(),
            &manifest.id,
        )
        .with_turn_id("turn-1");
        let mut process = JsonLineProcess::spawn(&CommandSpec::new("/bin/cat", &root))
            .await
            .unwrap();
        let (_tx, mut cancel) = watch::channel(false);
        let mut connection = AcpConnectionState::default();
        let update = |update: Value| json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":update}});
        for message in [
            update(
                json!({"sessionUpdate":"tool_call_update","toolCallId":"a1","status":"in_progress",
                "_meta":{"cognition.ai/subagent_started":{"agentId":"a1","title":"List files","task":"list files","profile":"Explore","isBackground":true,"model":"SWE-2 High","depth":1}}}),
            ),
            update(
                json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"sub"},
                "_meta":{"cognition.ai/subagent_context":{"parentAgentId":"a1"}}}),
            ),
            update(
                json!({"sessionUpdate":"tool_call","toolCallId":"t9","title":"Ran ls","kind":"execute",
                "_meta":{"cognition.ai/subagent_context":{"parentAgentId":"a1"}}}),
            ),
            update(json!({"sessionUpdate":"usage_update","used":10,"size":100,
                "_meta":{"cognition.ai/subagent_context":{"parentAgentId":"a1"},"cognition.ai/inputTokens":10}})),
            update(
                json!({"sessionUpdate":"tool_call_update","toolCallId":"a1","status":"in_progress"}),
            ),
            update(
                json!({"sessionUpdate":"tool_call_update","toolCallId":"a1","status":"completed",
                "_meta":{"cognition.ai/subagent_completed":{"agentId":"a1","success":true,"summary":"done","depth":1}}}),
            ),
            // The root agent's own updates are tagged `root` and must not be
            // attributed to a subagent.
            update(
                json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"root"},
                "_meta":{"cognition.ai/subagent_context":{"parentAgentId":"root"}}}),
            ),
        ] {
            handle_acp_message(
                &mut process,
                message,
                &sink,
                &mut cancel,
                ProviderKind::Devin,
                true,
                AutoApprove::Mediate,
                &mut connection,
            )
            .await
            .unwrap();
        }

        let history = store.complete_history(&manifest.id).await.unwrap();
        let events: Vec<_> = history
            .iter()
            .map(|event| (event.event_type.as_str(), event.payload.clone()))
            .collect();
        assert_eq!(
            events.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [
                "subagent.started",
                "message.delta",
                "tool.started",
                "subagent.updated",
                "subagent.updated",
                "subagent.completed",
                "message.delta",
            ]
        );
        let started = &events[0].1;
        assert_eq!(started["subagentId"], "a1");
        assert_eq!(started["title"], "List files");
        assert_eq!(started["task"], "list files");
        assert_eq!(started["agentKind"], "Explore");
        assert_eq!(started["metadata"]["isBackground"], true);
        assert_eq!(events[1].1["subagentId"], "a1");
        assert_eq!(events[2].1["subagentId"], "a1");
        assert_eq!(events[2].1["toolCallId"], "t9");
        assert_eq!(events[3].1["subagentId"], "a1");
        assert_eq!(events[3].1["usage"]["total"], 10);
        assert_eq!(events[4].1["status"], "in_progress");
        assert_eq!(events[5].1["result"], "done");
        assert_eq!(events[5].1["status"], "completed");
        assert!(events[6].1.get("subagentId").is_none());
        assert!(connection.subagents.is_empty());
        process.terminate().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn child_subagent_prefix_is_a_hyphenated_uuid() {
        let id = "c5d1c2ec-362e-40d1-a2a0-f713260b44b8";
        assert_eq!(child_subagent_of_tool(&format!("{id}:call_77")), Some(id));
        for tool_id in [
            "call_16192488400278879223",
            "c5d1c2ec362e40d1a2a0f713260b44b8:call_77",
            "c5d1c2ec-362e-40d1-a2a0-f713260b44b8:",
            "mcp:server:tool",
            "",
        ] {
            assert_eq!(child_subagent_of_tool(tool_id), None, "{tool_id}");
        }
    }

    /// Frames as agy 1.5.27 streams a subagent run: the root's
    /// `invoke_subagent` returns at once, then the subagent's own calls
    /// arrive prefixed with its conversation id.
    #[cfg(unix)]
    #[tokio::test]
    async fn agy_subagent_tool_calls_group_into_subagent_runs() {
        let root = std::env::temp_dir().join(format!(
            "todex-acp-agy-subagent-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let store = crate::conversation::ConversationStore::new(root.join("data"))
            .await
            .unwrap();
        let manifest = store
            .create(crate::conversation::ConversationManifest::new(
                ProviderKind::Antigravity,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let sink = DriverEventSink::new(
            store.clone(),
            crate::conversation::ConversationEventHub::default(),
            crate::provider::types::PermissionBroker::default(),
            &manifest.id,
        )
        .with_turn_id("turn-1");
        let mut process = JsonLineProcess::spawn(&CommandSpec::new("/bin/cat", &root))
            .await
            .unwrap();
        let (_tx, mut cancel) = watch::channel(false);
        let mut connection = AcpConnectionState::default();
        let child = "c5d1c2ec-362e-40d1-a2a0-f713260b44b8";
        let update = |update: Value| json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":update}});
        let command = |id: &str, status: &str, sequence: &str| {
            update(
                json!({"sessionUpdate": sequence, "toolCallId": id, "name": "run_command",
                "status": status, "kind": "execute", "title": "echo hi",
                "rawInput": {"CommandLine": "echo hi"}}),
            )
        };
        for message in [
            update(
                json!({"sessionUpdate":"tool_call","toolCallId":"call_1","name":"invoke_subagent",
                "status":"in_progress","kind":"other","title":"Run invoke_subagent",
                "rawInput":{"Prompt":"echo","Role":"Command Runner","TypeName":"self"}}),
            ),
            update(
                json!({"sessionUpdate":"tool_call_update","toolCallId":"call_1","name":"invoke_subagent",
                "status":"completed","kind":"other","title":"Run invoke_subagent"}),
            ),
            command(&format!("{child}:call_2"), "pending", "tool_call"),
            command(&format!("{child}:call_2"), "completed", "tool_call_update"),
            command(&format!("{child}:call_3"), "pending", "tool_call"),
            command("call_4", "pending", "tool_call"),
        ] {
            handle_acp_message(
                &mut process,
                message,
                &sink,
                &mut cancel,
                ProviderKind::Antigravity,
                true,
                AutoApprove::Mediate,
                &mut connection,
            )
            .await
            .unwrap();
        }
        let turn = Ok(DriverTurnResult {
            native_session_id: Some("s".to_owned()),
            stop_reason: "end_turn".to_owned(),
            cancelled: false,
        });
        close_child_subagents(&sink, ProviderKind::Antigravity, &turn, &mut connection)
            .await
            .unwrap();

        let history = store.complete_history(&manifest.id).await.unwrap();
        let events: Vec<_> = history
            .iter()
            .map(|event| (event.event_type.as_str(), event.payload.clone()))
            .collect();
        assert_eq!(
            events.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [
                "tool.started",
                "tool.updated",
                "subagent.started",
                "tool.started",
                "tool.updated",
                "subagent.updated",
                "tool.started",
                "tool.started",
                "subagent.completed",
            ]
        );
        assert!(events[0].1.get("subagentId").is_none());
        assert_eq!(events[2].1["subagentId"], child);
        assert_eq!(events[2].1["status"], "running");
        assert_eq!(events[2].1["metadata"]["toolCount"], 1);
        assert_eq!(events[3].1["subagentId"], child);
        assert_eq!(events[4].1["subagentId"], child);
        assert_eq!(events[5].1["metadata"]["toolCount"], 2);
        assert_eq!(events[5].1["usage"]["toolCount"], 2);
        assert_eq!(events[6].1["subagentId"], child);
        assert!(events[7].1.get("subagentId").is_none());
        assert_eq!(events[8].1["subagentId"], child);
        assert_eq!(events[8].1["status"], "completed");
        assert!(connection.child_subagents.is_empty());
        process.terminate().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_subagents_end_with_the_turn_outcome() {
        let root = std::env::temp_dir().join(format!(
            "todex-acp-agy-subagent-end-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let store = crate::conversation::ConversationStore::new(root.join("data"))
            .await
            .unwrap();
        let manifest = store
            .create(crate::conversation::ConversationManifest::new(
                ProviderKind::Antigravity,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let sink = DriverEventSink::new(
            store.clone(),
            crate::conversation::ConversationEventHub::default(),
            crate::provider::types::PermissionBroker::default(),
            &manifest.id,
        )
        .with_turn_id("turn-1");
        let mut connection = AcpConnectionState::default();
        let ended = |cancelled| {
            Ok(DriverTurnResult {
                native_session_id: None,
                stop_reason: "end_turn".to_owned(),
                cancelled,
            })
        };
        for (result, expected) in [
            (ended(true), "cancelled"),
            (Err(AppError::TurnCancelled), "cancelled"),
            (
                Err(AppError::ProviderUnavailable("quota".to_owned())),
                "failed",
            ),
        ] {
            connection.child_subagents.insert(expected.to_owned(), 1);
            close_child_subagents(&sink, ProviderKind::Antigravity, &result, &mut connection)
                .await
                .unwrap();
            assert!(connection.child_subagents.is_empty());
        }
        // Nothing open: the turn adds no subagent events.
        close_child_subagents(
            &sink,
            ProviderKind::Antigravity,
            &ended(false),
            &mut connection,
        )
        .await
        .unwrap();

        let history = store.complete_history(&manifest.id).await.unwrap();
        let ends: Vec<_> = history
            .iter()
            .map(|event| {
                (
                    event.event_type.as_str(),
                    event.payload["status"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect();
        assert_eq!(
            ends,
            [
                ("subagent.cancelled", "cancelled".to_owned()),
                ("subagent.cancelled", "cancelled".to_owned()),
                ("subagent.failed", "failed".to_owned()),
            ]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn text_chunks_are_journalled_merged_and_before_the_next_event() {
        let root = std::env::temp_dir().join(format!(
            "todex-acp-chunks-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let store = crate::conversation::ConversationStore::new(root.join("data"))
            .await
            .unwrap();
        let manifest = store
            .create(crate::conversation::ConversationManifest::new(
                ProviderKind::Devin,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let sink = DriverEventSink::new(
            store.clone(),
            crate::conversation::ConversationEventHub::default(),
            crate::provider::types::PermissionBroker::default(),
            &manifest.id,
        )
        .with_turn_id("turn-1");
        let mut process = JsonLineProcess::spawn(&CommandSpec::new("/bin/cat", &root))
            .await
            .unwrap();
        let (_tx, mut cancel) = watch::channel(false);
        let mut connection = AcpConnectionState::default();
        let chunk = |kind: &str, content: Value| {
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
                "sessionUpdate":kind,"content":content
            }}})
        };
        let text = |text: &str| json!({"type":"text","text":text});
        for message in [
            chunk("agent_thought_chunk", text("plan ")),
            chunk("agent_thought_chunk", text("it")),
            chunk("agent_message_chunk", text("Hel")),
            chunk("agent_message_chunk", text("lo")),
            chunk(
                "agent_message_chunk",
                json!({"type":"image","data":"AA==","mimeType":"image/png"}),
            ),
            chunk("agent_message_chunk", text("!")),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
                "sessionUpdate":"tool_call","toolCallId":"exec_0","title":"Ran ls","kind":"execute"
            }}}),
        ] {
            handle_acp_message(
                &mut process,
                message,
                &sink,
                &mut cancel,
                ProviderKind::Devin,
                true,
                AutoApprove::Mediate,
                &mut connection,
            )
            .await
            .unwrap();
        }

        let history = store.complete_history(&manifest.id).await.unwrap();
        let journalled: Vec<_> = history
            .iter()
            .map(|event| {
                (
                    event.event_type.as_str(),
                    event.payload.pointer("/content/text").cloned(),
                )
            })
            .collect();
        assert_eq!(
            journalled,
            [
                ("thought.delta", Some(json!("plan it"))),
                ("message.delta", Some(json!("Hello"))),
                ("message.delta", None),
                ("message.delta", Some(json!("!"))),
                ("tool.started", None),
            ]
        );
        assert!(history
            .iter()
            .all(|event| event.payload["turnId"] == "turn-1"));
        process.terminate().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tool_updates_retain_call_details() {
        let root =
            std::env::temp_dir().join(format!("todex-acp-tool-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let store = crate::conversation::ConversationStore::new(root.join("data"))
            .await
            .unwrap();
        let manifest = store
            .create(crate::conversation::ConversationManifest::new(
                ProviderKind::Devin,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        let hub = crate::conversation::ConversationEventHub::default();
        let mut events = hub.subscribe(&manifest.id);
        let sink = DriverEventSink::new(
            store,
            hub,
            crate::provider::types::PermissionBroker::default(),
            &manifest.id,
        );
        let mut process = JsonLineProcess::spawn(&CommandSpec::new("/bin/cat", &root))
            .await
            .unwrap();
        let (_tx, mut cancel) = watch::channel(false);
        let mut connection = AcpConnectionState::default();

        for message in [
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
                "sessionUpdate":"tool_call","toolCallId":"exec_0","title":"Ran find",
                "kind":"execute","rawInput":{"command":"find . -name '*.md'"},
                "_meta":{"cognition.ai/inferenceToolName":"exec"}
            }}}),
            // Updates carry neither title nor rawInput; clients merge onto the
            // remembered call so the card keeps its name and arguments.
            // Progress snapshots inside the throttle window are held back and
            // superseded by the terminal snapshot.
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
                "sessionUpdate":"tool_call_update","toolCallId":"exec_0","status":"in_progress",
                "content":[{"type":"content","content":{"type":"text","text":"4"}}]
            }}}),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
                "sessionUpdate":"tool_call_update","toolCallId":"exec_0","status":"in_progress",
                "content":[{"type":"content","content":{"type":"text","text":"4 "}}]
            }}}),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
                "sessionUpdate":"tool_call_update","toolCallId":"exec_0","status":"completed",
                "content":[{"type":"content","content":{"type":"text","text":"42"}}],
                "_meta":{"cognition.ai/inferenceToolName":"exec"}
            }}}),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
                "sessionUpdate":"tool_call_update","toolCallId":"exec_1","status":"in_progress",
                "content":[{"type":"content","content":{"type":"text","text":"a"}}]
            }}}),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
                "sessionUpdate":"tool_call_update","toolCallId":"exec_1","status":"in_progress",
                "content":[{"type":"content","content":{"type":"text","text":"ab"}}]
            }}}),
        ] {
            handle_acp_message(
                &mut process,
                message,
                &sink,
                &mut cancel,
                ProviderKind::Devin,
                true,
                AutoApprove::Mediate,
                &mut connection,
            )
            .await
            .unwrap();
        }

        // The held snapshot of an unfinished call is flushed at turn end.
        connection.flush_tool_updates(true).await.unwrap();

        let mut payloads = Vec::new();
        while let Ok(event) = events.try_recv() {
            payloads.push((event.event_type.clone(), event.payload.clone()));
        }
        let results: Vec<_> = payloads
            .iter()
            .map(|(_, payload)| payload["result"].clone())
            .collect();
        assert_eq!(
            results,
            [
                Value::Null,
                json!("4"),
                json!("42"),
                json!("a"),
                json!("ab")
            ]
        );
        assert_eq!(payloads[0].0, "tool.started");
        assert_eq!(payloads[0].1["toolCallId"], "exec_0");
        assert_eq!(payloads[0].1["toolName"], "exec");
        assert_eq!(payloads[0].1["arguments"]["command"], "find . -name '*.md'");
        assert_eq!(payloads[2].0, "tool.updated");
        assert_eq!(payloads[2].1["toolName"], "exec");
        assert_eq!(payloads[2].1["arguments"]["command"], "find . -name '*.md'");
        assert_eq!(payloads[2].1["status"], "completed");
        // With arguments present, the raw ACP object would only repeat
        // `arguments` and `result`.
        assert!(payloads
            .iter()
            .all(|(_, payload)| payload.get("tool").is_none()));
        assert!(connection.tool_pending.is_empty());
        process.terminate().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn commands_fingerprint_ignores_order() {
        let command = |name: &str| ProviderCommandDescriptor {
            name: name.to_owned(),
            description: format!("{name} command"),
            source: "builtin".to_owned(),
            source_info: None,
            invocation: "provider-prompt".to_owned(),
            argument_hint: None,
            package_name: None,
            package_version: None,
        };
        let first = [command("help"), command("plan")];
        let reordered = [command("plan"), command("help")];
        assert_eq!(
            commands_fingerprint(&first),
            commands_fingerprint(&reordered)
        );
        assert_ne!(
            commands_fingerprint(&first),
            commands_fingerprint(&first[..1])
        );
    }

    /// A configured ACP profile driving the plain-ACP OpenCode wire fixture.
    #[cfg(unix)]
    struct GenericFixture {
        root: std::path::PathBuf,
        driver: std::sync::Arc<AcpDriver>,
        store: crate::conversation::ConversationStore,
        manifest: crate::conversation::ConversationManifest,
    }

    #[cfg(unix)]
    impl GenericFixture {
        async fn new(resident: bool) -> Self {
            Self::with_auth(resident, None).await
        }

        /// A fixture whose profile signs in with `auth_method` (no API key).
        async fn with_auth(resident: bool, auth_method: Option<&str>) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let root =
                std::env::temp_dir().join(format!("todex-acp-generic-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let root = std::fs::canonicalize(root).unwrap();
            let binary = root.join("acp-fixture");
            std::fs::write(
                &binary,
                include_str!("../../tests/fixtures/opencode_acp_fixture.py"),
            )
            .unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut config = crate::config::Config::default().agent;
            config.acp_profiles.insert(
                "fixture".to_owned(),
                AcpProfileConfig {
                    command: binary.to_string_lossy().to_string(),
                    args: Vec::new(),
                    env: BTreeMap::new(),
                    auth_method: auth_method.map(ToOwned::to_owned),
                    api_key_env: None,
                    resident,
                },
            );
            let driver = std::sync::Arc::new(AcpDriver::new(&config));
            let store = crate::conversation::ConversationStore::new(root.join("data"))
                .await
                .unwrap();
            let manifest = store
                .create(crate::conversation::ConversationManifest::new(
                    ProviderKind::Acp,
                    root.clone(),
                    None,
                    Some("fixture".to_owned()),
                ))
                .await
                .unwrap();
            Self {
                root,
                driver,
                store,
                manifest,
            }
        }

        async fn start(
            &self,
            turn_id: &str,
            text: &str,
            model: Option<&str>,
        ) -> (
            watch::Sender<bool>,
            tokio::task::JoinHandle<Result<DriverTurnResult, AppError>>,
        ) {
            let context = DriverContext {
                manifest: self.manifest.clone(),
                provider_state: self.store.provider_state(&self.manifest.id).await.unwrap(),
                agent_mcp: None,
                instructions: None,
                handles: Default::default(),
            };
            let prompt = DriverPrompt {
                turn_id: turn_id.to_owned(),
                text: text.to_owned(),
                content: vec![],
                skills: vec![],
                model: model.map(ToOwned::to_owned),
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
                self.store.clone(),
                crate::conversation::ConversationEventHub::default(),
                super::super::types::PermissionBroker::default(),
                &self.manifest.id,
            )
            .with_turn_id(turn_id);
            let driver = self.driver.clone();
            let (cancel, receiver) = watch::channel(false);
            let task =
                tokio::spawn(async move { driver.run_turn(context, prompt, sink, receiver).await });
            (cancel, task)
        }

        async fn run(&self, turn_id: &str, text: &str, model: Option<&str>) -> DriverTurnResult {
            let (_cancel, task) = self.start(turn_id, text, model).await;
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        }

        fn requests(&self) -> Vec<Value> {
            std::fs::read_to_string(self.root.join("opencode-requests.jsonl"))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        }

        fn count(&self, method: &str) -> usize {
            self.requests()
                .iter()
                .filter(|request| request["method"] == method)
                .count()
        }

        fn processes(&self) -> usize {
            self.requests()
                .iter()
                .map(|request| request["fixturePid"].as_u64())
                .collect::<BTreeSet<_>>()
                .len()
        }

        async fn wait_for_method(&self, method: &str) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.count(method) == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("fixture request deadline");
        }

        async fn finish(self) {
            self.driver.shutdown().await;
            std::fs::remove_dir_all(self.root).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resident_profile_runs_turns_on_one_process() {
        let fixture = GenericFixture::new(true).await;
        for turn in ["turn-first", "turn-second"] {
            assert_eq!(
                fixture.run(turn, "normal", None).await.stop_reason,
                "end_turn"
            );
        }
        assert_eq!(fixture.processes(), 1);
        assert_eq!(fixture.count("initialize"), 1);
        assert_eq!(fixture.count("session/new"), 1);
        assert_eq!(fixture.count("session/prompt"), 2);
        fixture.finish().await;
    }

    #[cfg(unix)]
    impl GenericFixture {
        async fn prewarm(&self) -> Result<ProviderPrewarm, AppError> {
            let context = DriverContext {
                manifest: self.manifest.clone(),
                provider_state: self.store.provider_state(&self.manifest.id).await.unwrap(),
                agent_mcp: None,
                instructions: None,
                handles: Default::default(),
            };
            let settings = DriverPrompt {
                turn_id: "prewarm".to_owned(),
                text: String::new(),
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
                self.store.clone(),
                crate::conversation::ConversationEventHub::default(),
                super::super::types::PermissionBroker::default(),
                &self.manifest.id,
            )
            .muted();
            tokio::time::timeout(
                Duration::from_secs(10),
                self.driver.prewarm(context, settings, sink),
            )
            .await
            .unwrap()
        }

        async fn journal_len(&self) -> usize {
            self.store
                .replay(&self.manifest.id, 0, 1000)
                .await
                .unwrap()
                .events
                .len()
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prewarm_prepares_the_session_the_first_turn_uses() {
        let fixture = GenericFixture::new(true).await;
        assert_eq!(fixture.prewarm().await.unwrap(), ProviderPrewarm::Warmed);
        assert_eq!(fixture.processes(), 1);
        assert_eq!(fixture.count("initialize"), 1);
        assert_eq!(fixture.count("session/new"), 1);
        assert_eq!(fixture.count("session/prompt"), 0);
        // A prewarm records nothing: no events, no native session.
        assert_eq!(fixture.journal_len().await, 0);
        let state = fixture
            .store
            .provider_state(&fixture.manifest.id)
            .await
            .unwrap();
        assert!(state.native_session_id.is_none());
        assert_eq!(
            fixture.prewarm().await.unwrap(),
            ProviderPrewarm::AlreadyWarm
        );

        let result = fixture.run("turn-first", "normal", None).await;
        assert_eq!(result.stop_reason, "end_turn");
        assert_eq!(fixture.processes(), 1);
        assert_eq!(fixture.count("initialize"), 1);
        assert_eq!(fixture.count("session/new"), 1);
        assert_eq!(fixture.count("session/resume"), 0);
        assert_eq!(fixture.count("session/prompt"), 1);
        // The turn records the session the prewarm opened.
        let state = fixture
            .store
            .provider_state(&fixture.manifest.id)
            .await
            .unwrap();
        assert!(state.native_session_id.is_some());
        assert_eq!(state.native_session_id, result.native_session_id);
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_turn_racing_a_prewarm_shares_its_session() {
        let fixture = GenericFixture::new(true).await;
        let (warmed, result) =
            tokio::join!(fixture.prewarm(), fixture.run("turn-race", "normal", None));
        assert!(matches!(
            warmed.unwrap(),
            ProviderPrewarm::Warmed | ProviderPrewarm::AlreadyWarm
        ));
        assert_eq!(result.stop_reason, "end_turn");
        assert_eq!(fixture.processes(), 1);
        assert_eq!(fixture.count("initialize"), 1);
        assert_eq!(fixture.count("session/new"), 1);
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prewarm_never_starts_an_interactive_sign_in() {
        // Without an API key the configured method may need the user.
        let fixture = GenericFixture::with_auth(true, Some("opencode-login")).await;
        assert_eq!(
            fixture.prewarm().await.unwrap(),
            ProviderPrewarm::AuthRequired
        );
        assert_eq!(
            ProviderPrewarm::AuthRequired.reason(),
            Some("auth_required")
        );
        assert_eq!(fixture.processes(), 0);
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prewarm_skips_a_per_turn_profile() {
        let fixture = GenericFixture::new(false).await;
        assert_eq!(
            fixture.prewarm().await.unwrap(),
            ProviderPrewarm::Unsupported
        );
        assert_eq!(fixture.processes(), 0);
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_resident_profile_starts_a_process_per_turn_and_resumes() {
        let fixture = GenericFixture::new(false).await;
        for turn in ["turn-first", "turn-second"] {
            assert_eq!(
                fixture.run(turn, "normal", None).await.stop_reason,
                "end_turn"
            );
        }
        assert_eq!(fixture.processes(), 2);
        assert_eq!(fixture.count("initialize"), 2);
        assert_eq!(fixture.count("session/new"), 1);
        // The agent advertises `sessionCapabilities.resume`: no history replay.
        assert_eq!(fixture.count("session/resume"), 1);
        assert_eq!(fixture.count("session/load"), 0);
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clean_cancel_keeps_the_resident_process() {
        let fixture = GenericFixture::new(true).await;
        let (cancel, task) = fixture.start("turn-cancel", "cancel", None).await;
        fixture.wait_for_method("session/prompt").await;
        cancel.send(true).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(result.cancelled);
        assert_eq!(fixture.count("session/cancel"), 1);
        assert_eq!(
            fixture.run("turn-next", "normal", None).await.stop_reason,
            "end_turn"
        );
        assert_eq!(fixture.processes(), 1);
        assert_eq!(fixture.count("initialize"), 1);
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn config_the_agent_changes_while_a_cancel_drains_reaches_the_cache() {
        let fixture = GenericFixture::new(true).await;
        let (cancel, task) = fixture.start("turn-cancel", "cancel-switch", None).await;
        fixture.wait_for_method("session/prompt").await;
        cancel.send(true).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(result.cancelled);
        let writes = fixture.count("session/set_config_option");
        // The agent switched to another model during the drain; the kept
        // process must be asked for the session's original one again.
        fixture
            .run("turn-next", "normal", Some("opencode/fixture-model"))
            .await;
        assert_eq!(fixture.processes(), 1);
        assert_eq!(fixture.count("session/set_config_option"), writes + 1);
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unchanged_session_config_is_not_sent_again() {
        let fixture = GenericFixture::new(true).await;
        let config_writes = |fixture: &GenericFixture| fixture.count("session/set_config_option");
        // session/new already reports the requested model.
        fixture
            .run("turn-current", "normal", Some("opencode/fixture-model"))
            .await;
        assert_eq!(config_writes(&fixture), 0);
        fixture
            .run("turn-switch", "normal", Some("opencode/other-model"))
            .await;
        assert_eq!(config_writes(&fixture), 1);
        // The acknowledged value is cached for the next turn.
        fixture
            .run("turn-same", "normal", Some("opencode/other-model"))
            .await;
        assert_eq!(config_writes(&fixture), 1);
        fixture.finish().await;
    }

    #[test]
    fn agent_reported_mode_updates_the_cached_config() {
        let mut connection = AcpConnectionState {
            session: Some((
                "s".to_owned(),
                json!({"configOptions":[{"id":"mode","name":"Mode","type":"select","currentValue":"plan","options":[]}]}),
            )),
            ..Default::default()
        };
        observe_config_options(
            &mut connection,
            &json!({"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"current_mode_update","currentModeId":"build"}}}),
        );
        let options: Vec<SessionConfigOption> =
            serde_json::from_value(connection.session.unwrap().1["configOptions"].clone()).unwrap();
        assert_eq!(config_current_value(&options, "mode"), Some("build"));
    }
}
