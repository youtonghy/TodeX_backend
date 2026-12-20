use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::config::AgentConfig;
use crate::conversation::{ProviderKind, ProviderState};
use crate::error::AppError;

use super::acp::{AcpQuirks, AcpRuntimeOptions, PromptUsage, PLAIN_ACP};
use super::discovery::{DiscoveryCache, DiscoveryKey, DiscoverySnapshot};
use super::process::{executable_available, CommandSpec, JsonLineProcess};
use super::profile::{
    CatalogProfile, ConfigHome, McpInjection, ProcessModel, ProviderProfile, SkillInjection,
};
use super::resident::{allowlisted_environment, initialize_acp, ResidentLaunch, ResidentSessions};
use super::rpc::{FailureWording, RpcClient, RpcPeer};
use super::types::{
    DriverContext, DriverEventSink, DriverPrompt, DriverTurnResult, ImageInputMode,
    PermissionConfigCapabilities, ProviderCommandDescriptor, ProviderControl, ProviderDescriptor,
    ProviderDriver, ProviderModelDescriptor, ProviderPrewarm,
};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(20);
const OPENCODE_RPC: RpcPeer = RpcPeer {
    name: "OpenCode",
    failure: FailureWording::Method,
    closed: "OpenCode closed stdout during control request",
    decline: Some("client capability is not supported during control request"),
    jsonrpc_field: true,
    result_optional: false,
    classify_error: None,
};
const COMMAND_DRAIN: Duration = Duration::from_millis(1500);
/// A cold probe spends ~0.5s spawning `opencode acp`, 3-6s in `session/new`
/// (provider catalogs load there) and up to `COMMAND_DRAIN` waiting for the
/// command list; the per-model effort sweep itself answers in milliseconds.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);

/// Where OpenCode deviates from plain ACP.
pub(super) const ACP_QUIRKS: AcpQuirks = AcpQuirks {
    client_side_approval: true,
    prefer_resume: true,
    control_commands: Some(super::acp::opencode_control_commands),
    prompt_usage: PromptUsage::ResultUsage,
    command_updates: true,
    usage_updates: true,
    effort_config: "effort",
    session_mode: Some(super::acp::opencode_session_mode),
    ..PLAIN_ACP
};

/// What OpenCode supports and how TodeX adapts to it.
pub(super) const PROFILE: ProviderProfile = ProviderProfile {
    kind: ProviderKind::Opencode,
    display_name: "OpenCode",
    permission_config: PermissionConfigCapabilities {
        modes: &["ask", "auto", "full-access"],
        default_mode: "auto",
        supports_plan: true,
        supports_replan: false,
        sandbox_modes: &[],
        approval_policies: &[],
        permission_profiles: &[],
        enforcement: "agent-policy",
        description: "OpenCode build/plan session modes over ACP; ask mediates each tool approval, auto/full-access approve client-side",
    },
    native_fork: true,
    native_compact: false,
    native_resume: true,
    cancel: true,
    permissions: true,
    tool_events: true,
    native_skills: true,
    native_mcp: true,
    model_selection: true,
    image_input: true,
    image_input_mode: ImageInputMode::Always,
    mcp_injection: McpInjection::AcpServers,
    skill_injection: SkillInjection::PromptText,
    profile_required: false,
    recovery_full_scan: false,
    process_model: ProcessModel::Resident {
        idle: Some(Duration::from_secs(300)),
        max_sessions: 32,
    },
    discovery_cache_ttl: Some(Duration::from_secs(300)),
    catalog: CatalogProfile::skills_only(
        ConfigHome {
            env: None,
            home_relative: ".config/opencode",
        },
        ".opencode/skills",
    ),
};

pub struct OpencodeDriver {
    binary: String,
    env_allowlist: Vec<String>,
    sessions: ResidentSessions,
    discovery: DiscoveryCache<DiscoveryKey, DiscoverySnapshot>,
}

impl OpencodeDriver {
    /// How a conversation's resident process is started.
    fn resident_launch(
        &self,
        context: &DriverContext,
        _prompt: &DriverPrompt,
    ) -> Result<ResidentLaunch, AppError> {
        let mut spec = self.command_spec(&context.manifest.workspace);
        if context.manifest.ephemeral {
            private_opencode_storage(&mut spec, &context.manifest.id)?;
        }
        Ok(ResidentLaunch {
            spec,
            runtime: self.runtime_options(),
        })
    }

    pub fn new(config: &AgentConfig) -> Self {
        Self {
            binary: config.opencode_bin.clone(),
            env_allowlist: config.opencode_env_allowlist.clone(),
            sessions: ResidentSessions::new(&PROFILE, "OpenCode")
                .with_idle_timeout(config.provider_keepalive())
                .with_config_restart(),
            discovery: DiscoveryCache::new(),
        }
    }

    fn command_spec(&self, workspace: &Path) -> CommandSpec {
        let mut spec = CommandSpec::new(&self.binary, workspace);
        spec.args = vec!["acp".to_owned()];
        spec.env = opencode_environment(&self.env_allowlist);
        spec
    }

    /// OpenCode keeps credentials in its own store (`opencode auth login`); the
    /// advertised `opencode-login` method only describes that terminal flow, so
    /// the daemon never sends `authenticate`.
    fn runtime_options(&self) -> AcpRuntimeOptions {
        AcpRuntimeOptions {
            suppress_load_replay: true,
            ..Default::default()
        }
    }

    /// Models and slash commands live behind `session/new`. The session is left
    /// open so callers can issue follow-up probes (per-model effort options);
    /// callers must close it best-effort via `close_probe_session`.
    async fn session_probe(
        &self,
        workspace: &Path,
    ) -> Result<(JsonLineProcess, Value, Vec<Value>), AppError> {
        let mut process = JsonLineProcess::spawn(&self.command_spec(workspace)).await?;
        let result = async {
            let _initialize = initialize_process(&mut process).await?;
            let mut updates = Vec::new();
            let response = control_request_updates(
                &mut process,
                "session",
                "session/new",
                json!({ "cwd": workspace, "mcpServers": [] }),
                &mut updates,
                None,
            )
            .await?;
            response
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    AppError::InvalidRequest("invalid OpenCode session/new response".to_owned())
                })?;
            // Command announcements trail the session/new response.
            let deadline = tokio::time::Instant::now() + COMMAND_DRAIN;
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
                } else if let Some(request_id) =
                    message.get("id").filter(|_| message.get("method").is_some())
                {
                    process
                        .send(&json!({"jsonrpc":"2.0","id":request_id,"error":{"code":-32601,"message":"client capability is not supported during probe"}}))
                        .await?;
                }
            }
            Ok((response, updates))
        }
        .await;
        match result {
            Ok((response, updates)) => Ok((process, response, updates)),
            Err(error) => {
                process.terminate().await;
                Err(error)
            }
        }
    }

    /// One probe yields both catalogs. Clients ask for models and commands
    /// together, so sharing a cached probe per workspace turns two 4-8s cold
    /// spawns into one; the cache makes the second query wait for the first.
    async fn discovery_snapshot(&self, workspace: &Path) -> Result<DiscoverySnapshot, AppError> {
        let key = DiscoveryKey::new(&self.binary, workspace).await;
        self.discovery
            .get_or_fetch(&key, || async {
                let (mut process, session, updates) = self.session_probe(workspace).await?;
                let mut models = super::devin::parse_devin_models(&session);
                let complete =
                    probe_efforts(&mut process, OPENCODE_RPC, "effort", &session, &mut models)
                        .await;
                close_probe_session(&mut process, OPENCODE_RPC, &session).await;
                process.terminate().await;
                let commands = updates
                    .iter()
                    .rev()
                    .find_map(|update| {
                        update
                            .pointer("/update/availableCommands")
                            .filter(|commands| commands.is_array())
                            .cloned()
                    })
                    .map(|commands| {
                        super::grok::parse_commands(
                            &json!({ "_meta": { "availableCommands": commands } }),
                        )
                    })
                    .unwrap_or_default();
                let snapshot = DiscoverySnapshot {
                    models,
                    commands,
                    complete,
                };
                let ttl = snapshot.ttl(PROFILE.discovery_cache_ttl.unwrap());
                Ok((snapshot, ttl))
            })
            .await
    }
}

/// OpenCode (`effort`) and omp (`thinking`) only expose the effort config
/// option of the currently selected model, so each model is selected once to
/// learn its effort levels. Returns whether every model answered.
pub(super) async fn probe_efforts(
    process: &mut JsonLineProcess,
    peer: RpcPeer,
    effort_config: &str,
    session: &Value,
    models: &mut [ProviderModelDescriptor],
) -> bool {
    let session_id = session
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut complete = true;
    for model in models {
        let response = RpcClient::new(process, peer)
            .request(
                "probe:model",
                "session/set_config_option",
                json!({"sessionId": session_id, "configId": "model", "value": model.id}),
                Some(CONTROL_TIMEOUT),
            )
            .await;
        let Ok(response) = response else {
            complete = false;
            continue;
        };
        let Some(effort) = response
            .get("configOptions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|option| option.get("id").and_then(Value::as_str) == Some(effort_config))
        else {
            continue;
        };
        model.supported_reasoning_efforts = effort
            .get("options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .filter_map(|option| {
                        option
                            .get("value")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        model.default_reasoning_effort = effort
            .get("currentValue")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    complete
}

/// Best-effort close for a probe session; failures are ignored because the
/// process is terminated immediately afterwards either way.
pub(super) async fn close_probe_session(
    process: &mut JsonLineProcess,
    peer: RpcPeer,
    session: &Value,
) {
    let Some(session_id) = session.get("sessionId").and_then(Value::as_str) else {
        return;
    };
    let _ = RpcClient::new(process, peer)
        .request(
            "session:close",
            "session/close",
            json!({ "sessionId": session_id }),
            None,
        )
        .await;
}

#[async_trait]
impl ProviderDriver for OpencodeDriver {
    fn supports_live_controls(&self) -> bool {
        true
    }

    async fn control(
        &self,
        conversation_id: &str,
        expected_turn_id: &str,
        request_id: &str,
        control: ProviderControl,
    ) -> Result<Value, AppError> {
        self.sessions
            .control(conversation_id, expected_turn_id, request_id, control)
            .await
    }

    async fn shutdown_session(&self, conversation_id: &str) {
        self.sessions.stop(conversation_id).await;
    }

    async fn shutdown_session_with_reason(&self, conversation_id: &str, _reason: &str) {
        self.shutdown_session(conversation_id).await;
    }

    async fn idle_session_ids(&self) -> Vec<String> {
        self.sessions.live_ids().await
    }

    fn supports_runtime_stop(&self) -> bool {
        true
    }

    async fn stop_runtime(&self, conversation_id: &str) -> Result<Value, AppError> {
        self.shutdown_session(conversation_id).await;
        Ok(
            json!({"provider":"opencode","conversationId":conversation_id,"status":"stopped","reason":"user_closed"}),
        )
    }

    async fn shutdown(&self) {
        self.sessions.stop_all().await;
    }

    fn descriptor(&self) -> ProviderDescriptor {
        let available = executable_available(&self.binary);
        ProviderDescriptor {
            id: ProviderKind::Opencode,
            display_name: PROFILE.display_name,
            available,
            unavailable_reason: (!available).then(|| {
                format!(
                    "executable '{}' was not found; install OpenCode from https://opencode.ai",
                    self.binary
                )
            }),
            profiles: Vec::new(),
            capabilities: PROFILE.capabilities(),
            models: Vec::new(),
        }
    }

    /// OpenCode writes into the conversation's private folder (relocated
    /// `XDG_DATA_HOME`), which the daemon deletes.
    fn private_conversations(&self) -> Option<super::types::PrivateConversations> {
        cfg!(unix).then_some(super::types::PrivateConversations::Scrubbed)
    }

    fn supports_native_fork(&self) -> bool {
        true
    }

    async fn fork_session(&self, context: DriverContext) -> Result<ProviderState, AppError> {
        let source = context
            .provider_state
            .native_session_id
            .as_deref()
            .ok_or_else(|| {
                AppError::InvalidRequest("OpenCode session has not started".to_owned())
            })?;
        let mut process =
            JsonLineProcess::spawn(&self.command_spec(&context.manifest.workspace)).await?;
        let result = async {
            let _initialize = initialize_process(&mut process).await?;
            let response = control_request(
                &mut process,
                "fork",
                "session/fork",
                json!({"sessionId": source, "cwd": context.manifest.workspace}),
                None,
            )
            .await?;
            let id = response
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && *id != source)
                .ok_or_else(|| {
                    AppError::InvalidRequest(
                        "invalid OpenCode fork response: missing distinct sessionId".to_owned(),
                    )
                })?;
            let mut state = context.provider_state.clone();
            state.native_session_id = Some(id.to_owned());
            state.recoverable = true;
            state.last_error = None;
            Ok(state)
        }
        .await;
        process.terminate().await;
        result
    }

    fn discovery_timeout(&self) -> Duration {
        DISCOVERY_TIMEOUT
    }

    async fn discover_models(
        &self,
        workspace: &Path,
    ) -> Result<Vec<ProviderModelDescriptor>, AppError> {
        Ok(self.discovery_snapshot(workspace).await?.models)
    }

    async fn discover_commands(
        &self,
        workspace: &Path,
    ) -> Result<Vec<ProviderCommandDescriptor>, AppError> {
        Ok(self.discovery_snapshot(workspace).await?.commands)
    }

    async fn prewarm(
        &self,
        context: DriverContext,
        settings: DriverPrompt,
        sink: DriverEventSink,
    ) -> Result<ProviderPrewarm, AppError> {
        self.sessions
            .prewarm(context, settings, sink, |context, prompt| {
                self.resident_launch(context, prompt)
            })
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
            .run_turn(context, prompt, sink, cancel, |context, prompt| {
                self.resident_launch(context, prompt)
            })
            .await
    }
}

async fn initialize_process(process: &mut JsonLineProcess) -> Result<Value, AppError> {
    initialize_acp(process, OPENCODE_RPC, None, None).await
}

async fn control_request(
    process: &mut JsonLineProcess,
    id: &str,
    method: &str,
    params: Value,
    timeout: Option<Duration>,
) -> Result<Value, AppError> {
    RpcClient::new(process, OPENCODE_RPC)
        .request(id, method, params, timeout)
        .await
}

async fn control_request_updates(
    process: &mut JsonLineProcess,
    id: &str,
    method: &str,
    params: Value,
    updates: &mut Vec<Value>,
    timeout: Option<Duration>,
) -> Result<Value, AppError> {
    RpcClient::new(process, OPENCODE_RPC)
        .request_collecting(id, method, params, timeout, updates)
        .await
}

/// Moves everything a private conversation's OpenCode process stores into
/// its private folder (see `docs/API.md`, "隐私对话"). OpenCode keeps its
/// database (sessions, messages), log, truncated tool output and snapshots
/// in `$XDG_DATA_HOME/opencode`, beside the credentials of `opencode auth`
/// and MCP OAuth: `XDG_DATA_HOME` points into the private folder, where the
/// two credential files are linked back. Snapshots (a git copy of the
/// workspace per step) are turned off rather than kept in memory.
#[cfg(unix)]
fn private_opencode_storage(spec: &mut CommandSpec, conversation_id: &str) -> Result<(), AppError> {
    spec.private = true;
    crate::private_dirs::private_temp_env(spec, conversation_id)?;
    let shared = crate::private_dirs::absolute_env_dir("XDG_DATA_HOME")
        .unwrap_or_else(|| {
            crate::private_dirs::user_home()
                .join(".local")
                .join("share")
        })
        .join("opencode");
    let data = crate::private_dirs::private_xdg_home(
        spec,
        conversation_id,
        "XDG_DATA_HOME",
        "data",
        "opencode",
    )?;
    for name in ["auth.json", "mcp-auth.json"] {
        crate::private_dirs::link_shared(&data, name, &shared.join(name))?;
    }
    let content = private_config_content(spec.env.get("OPENCODE_CONFIG_CONTENT"))?;
    spec.env
        .insert("OPENCODE_CONFIG_CONTENT".to_owned(), content);
    Ok(())
}

#[cfg(not(unix))]
fn private_opencode_storage(
    _spec: &mut CommandSpec,
    _conversation_id: &str,
) -> Result<(), AppError> {
    Err(AppError::Unsupported(
        "OpenCode private conversations need Linux or macOS".to_owned(),
    ))
}

/// `OPENCODE_CONFIG_CONTENT` for a private conversation: the forwarded
/// value (a JSON object) with snapshots turned off.
#[cfg_attr(not(unix), allow(dead_code))]
fn private_config_content(current: Option<&String>) -> Result<String, AppError> {
    let mut config = match current
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
    {
        Some(text) => serde_json::from_str::<Value>(text).map_err(|_| {
            AppError::InvalidRequest(
                "OPENCODE_CONFIG_CONTENT must be a JSON object for a private conversation"
                    .to_owned(),
            )
        })?,
        None => json!({}),
    };
    let Some(object) = config.as_object_mut() else {
        return Err(AppError::InvalidRequest(
            "OPENCODE_CONFIG_CONTENT must be a JSON object for a private conversation".to_owned(),
        ));
    };
    object.insert("snapshot".to_owned(), Value::Bool(false));
    Ok(config.to_string())
}

fn opencode_environment(allowlist: &[String]) -> BTreeMap<String, String> {
    allowlisted_environment(
        &[("NO_COLOR", "1"), ("OPENCODE_DISABLE_AUTOUPDATE", "1")],
        allowlist,
    )
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn opencode_environment_filters_names_and_daemon_env() {
        unsafe {
            std::env::set_var("OPENCODE_TEST_ALLOWED_KEY", "present");
            std::env::set_var("TODEX_AGENTD_SECRET_TEST", "daemon-only");
        }
        let env = opencode_environment(&[
            "OPENCODE_TEST_ALLOWED_KEY".to_owned(),
            "TODEX_AGENTD_SECRET_TEST".to_owned(),
            "NOT_A_VALID NAME".to_owned(),
            "OPENCODE_TEST_MISSING_KEY".to_owned(),
        ]);
        assert_eq!(
            env.get("OPENCODE_TEST_ALLOWED_KEY"),
            Some(&"present".to_owned())
        );
        assert!(!env.contains_key("TODEX_AGENTD_SECRET_TEST"));
        assert!(!env.contains_key("NOT_A_VALID NAME"));
        assert!(!env.contains_key("OPENCODE_TEST_MISSING_KEY"));
        assert_eq!(env.get("NO_COLOR"), Some(&"1".to_owned()));
        assert_eq!(
            env.get("OPENCODE_DISABLE_AUTOUPDATE"),
            Some(&"1".to_owned())
        );
    }

    #[cfg(unix)]
    struct Fixture {
        root: PathBuf,
        driver: std::sync::Arc<OpencodeDriver>,
        store: crate::conversation::ConversationStore,
        manifest: crate::conversation::ConversationManifest,
    }

    #[cfg(unix)]
    impl Fixture {
        async fn new() -> Self {
            Self::with_privacy(false).await
        }

        /// `ephemeral`: a private conversation.
        async fn with_privacy(ephemeral: bool) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let root =
                std::env::temp_dir().join(format!("todex-opencode-wire-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let root = std::fs::canonicalize(root).unwrap();
            let binary = root.join("opencode-fixture");
            std::fs::write(
                &binary,
                include_str!("../../tests/fixtures/opencode_acp_fixture.py"),
            )
            .unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
            let driver = std::sync::Arc::new(OpencodeDriver {
                binary: binary.to_string_lossy().to_string(),
                env_allowlist: vec![],
                // A private conversation's session must outlive this.
                sessions: if ephemeral {
                    ResidentSessions::new(&PROFILE, "OpenCode")
                        .with_idle_timeout(Duration::from_millis(50))
                } else {
                    ResidentSessions::new(&PROFILE, "OpenCode")
                },
                discovery: DiscoveryCache::new(),
            });
            let store = crate::conversation::ConversationStore::new(root.join("data"))
                .await
                .unwrap();
            let mut manifest = crate::conversation::ConversationManifest::new(
                ProviderKind::Opencode,
                root.clone(),
                None,
                None,
            );
            manifest.ephemeral = ephemeral;
            let manifest = store.create(manifest).await.unwrap();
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
        ) -> (
            watch::Sender<bool>,
            tokio::task::JoinHandle<Result<DriverTurnResult, AppError>>,
        ) {
            self.start_with(turn_id, text, None, None, None, None).await
        }

        async fn start_with(
            &self,
            turn_id: &str,
            text: &str,
            model: Option<&str>,
            effort: Option<&str>,
            permission_mode: Option<&str>,
            work_mode: Option<&str>,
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
                reasoning_effort: effort.map(ToOwned::to_owned),
                permission_mode: permission_mode.map(ToOwned::to_owned),
                work_mode: work_mode.map(ToOwned::to_owned),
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

        async fn wait_for_method(&self, method: &str) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if self
                        .requests()
                        .iter()
                        .any(|request| request["method"] == method)
                    {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("fixture request deadline");
        }

        fn requests(&self) -> Vec<Value> {
            std::fs::read_to_string(self.root.join("opencode-requests.jsonl"))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        }

        fn config_writes(&self) -> Vec<Value> {
            self.requests()
                .into_iter()
                .filter(|request| request["method"] == "session/set_config_option")
                .collect()
        }

        async fn finish(self) {
            self.driver.shutdown().await;
            std::fs::remove_dir_all(self.root).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wire_turns_reuse_resident_session_without_authenticate() {
        let fixture = Fixture::new().await;
        for turn in ["turn-first", "turn-second"] {
            let (_cancel, task) = fixture.start(turn, "normal").await;
            let result = tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(result.stop_reason, "end_turn");
        }
        let requests = fixture.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "initialize")
                .count(),
            1
        );
        // OpenCode credentials live in its own store; never send authenticate.
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "authenticate")
                .count(),
            0
        );
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "session/new")
                .count(),
            1
        );
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "session/load")
                .count(),
            0
        );
        // Every turn requests build mode, but the session already reports it,
        // so nothing is re-sent.
        assert!(fixture.config_writes().is_empty());
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "message.delta")
                .count(),
            2
        );
        // usage_update notifications and final result usage both normalize.
        assert!(
            events
                .iter()
                .filter(|event| event.event_type == "usage.updated")
                .count()
                >= 2
        );
        assert!(events
            .iter()
            .any(|event| event.event_type == "turn.configuration"
                && event.payload["effectiveConfig"]["mode"] == "build"));
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wire_applies_model_and_plan_mode_then_resets_to_build() {
        let fixture = Fixture::new().await;
        let (_cancel, task) = fixture
            .start_with(
                "turn-plan",
                "normal",
                Some("opencode/other-model"),
                None,
                None,
                Some("plan"),
            )
            .await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .stop_reason,
            "end_turn"
        );
        let writes = fixture.config_writes();
        assert!(writes
            .iter()
            .any(|request| request["params"]["configId"] == "model"
                && request["params"]["value"] == "opencode/other-model"));
        assert!(writes
            .iter()
            .any(|request| request["params"]["configId"] == "mode"
                && request["params"]["value"] == "plan"));

        let (_cancel, task) = fixture.start("turn-implement", "normal").await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .stop_reason,
            "end_turn"
        );
        let writes = fixture.config_writes();
        assert_eq!(
            writes
                .iter()
                .filter(|request| request["params"]["configId"] == "mode"
                    && request["params"]["value"] == "build")
                .count(),
            1
        );
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wire_live_configure_model_acknowledges_effective_config() {
        let fixture = Fixture::new().await;
        let (cancel, task) = fixture.start("turn-live", "hold").await;
        fixture.wait_for_method("session/prompt").await;
        let stale = fixture
            .driver
            .control(
                &fixture.manifest.id,
                "old-turn",
                "stale",
                ProviderControl::Configure {
                    model: Some("opencode/other-model".to_owned()),
                    reasoning_effort: None,
                },
            )
            .await;
        assert!(stale.is_err());
        let config = fixture
            .driver
            .control(
                &fixture.manifest.id,
                "turn-live",
                "config-1",
                ProviderControl::Configure {
                    model: Some("opencode/other-model".to_owned()),
                    reasoning_effort: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(config["source"], "provider-confirmed");
        assert_eq!(
            config["effectiveConfig"]["model"],
            json!("opencode/other-model")
        );
        let effort = fixture
            .driver
            .control(
                &fixture.manifest.id,
                "turn-live",
                "config-2",
                ProviderControl::Configure {
                    model: None,
                    reasoning_effort: Some("high".to_owned()),
                },
            )
            .await;
        assert!(effort.is_err());
        cancel.send(true).unwrap();
        assert!(task.await.unwrap().unwrap().cancelled);
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wire_cancel_then_resume_loads_native_session() {
        let fixture = Fixture::new().await;
        let (cancel, task) = fixture.start("turn-cancel", "cancel").await;
        fixture.wait_for_method("session/prompt").await;
        cancel.send(true).unwrap();
        assert!(task.await.unwrap().unwrap().cancelled);
        // The agent acknowledged the cancel: the process serves the next turn.
        for turn in ["turn-kept", "turn-resume"] {
            if turn == "turn-resume" {
                // A new process reattaches to the native session.
                fixture.driver.shutdown_session(&fixture.manifest.id).await;
            }
            let (_cancel, task) = fixture.start(turn, "normal").await;
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                    .stop_reason,
                "end_turn"
            );
        }
        assert_eq!(
            fixture
                .requests()
                .iter()
                .filter(|request| request["method"] == "initialize")
                .count(),
            2
        );
        // OpenCode advertises sessionCapabilities.resume; resuming attaches
        // without replaying history instead of session/load.
        assert_eq!(
            fixture
                .requests()
                .iter()
                .filter(|request| request["method"] == "session/resume")
                .count(),
            1
        );
        assert_eq!(
            fixture
                .requests()
                .iter()
                .filter(|request| request["method"] == "session/load")
                .count(),
            0
        );
        fixture.finish().await;
    }

    /// A private conversation never reattaches: a new process starts a new
    /// session, reports the lost context, and its OpenCode data lives in the
    /// conversation's private folder.
    #[cfg(unix)]
    #[tokio::test]
    async fn wire_private_conversation_restarts_without_resume() {
        let fixture = Fixture::with_privacy(true).await;
        let id = fixture.manifest.id.clone();
        for turn in ["turn-first", "turn-kept", "turn-after-restart"] {
            match turn {
                // Past the idle keepalive: the pinned process stays.
                "turn-kept" => tokio::time::sleep(Duration::from_millis(300)).await,
                "turn-after-restart" => fixture.driver.shutdown_session(&id).await,
                _ => {}
            }
            let (_cancel, task) = fixture.start(turn, "normal").await;
            let result = tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(result.stop_reason, "end_turn");
        }
        let count = |method: &str| {
            fixture
                .requests()
                .iter()
                .filter(|request| request["method"] == method)
                .count()
        };
        assert_eq!(count("initialize"), 2);
        assert_eq!(count("session/new"), 2);
        assert_eq!(count("session/resume"), 0);
        assert_eq!(count("session/load"), 0);
        let events = fixture.store.complete_history(&id).await.unwrap();
        let lost: Vec<_> = events
            .iter()
            .filter(|event| event.payload["providerMethod"] == "context_lost")
            .collect();
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].payload["turnId"], "turn-after-restart");
        assert!(!fixture.store.provider_state(&id).await.unwrap().recoverable);
        let folder = crate::private_dirs::root().conversation_path(&id);
        assert!(folder.join("xdg/data/opencode").is_dir());
        assert!(folder.join("tmp").is_dir());
        crate::private_dirs::root().remove_conversation(&id);
        fixture.finish().await;
    }

    #[test]
    fn private_config_content_turns_snapshots_off_and_keeps_the_rest() {
        let merged =
            private_config_content(Some(&r#"{"model":"a/b","snapshot":true}"#.to_owned())).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&merged).unwrap(),
            json!({"model": "a/b", "snapshot": false})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&private_config_content(None).unwrap()).unwrap(),
            json!({"snapshot": false})
        );
        assert!(private_config_content(Some(&"[1]".to_owned())).is_err());
        assert!(private_config_content(Some(&"{oops".to_owned())).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wire_probe_discovers_models_and_commands_then_closes() {
        let fixture = Fixture::new().await;
        let models = fixture.driver.discover_models(&fixture.root).await.unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "opencode/fixture-model");
        assert!(models[0].is_default);
        assert!(models[0].supported_reasoning_efforts.is_empty());
        // `effort` is per-model in OpenCode; the probe sets each model to read it.
        let effort_model = models
            .iter()
            .find(|model| model.id == "opencode/effort-model")
            .unwrap();
        assert_eq!(
            effort_model.supported_reasoning_efforts,
            vec!["low".to_owned(), "high".to_owned()]
        );
        assert_eq!(
            effort_model.default_reasoning_effort.as_deref(),
            Some("low")
        );
        let commands = fixture
            .driver
            .discover_commands(&fixture.root)
            .await
            .unwrap();
        assert_eq!(commands[0].name, "project:review");
        assert_eq!(commands[0].description, "Project plugin");
        let requests = fixture.requests();
        assert!(requests
            .iter()
            .any(|request| request["method"] == "session/close"));
        // Both catalogs come from one cached probe process.
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "initialize")
                .count(),
            1
        );
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wire_applies_effort_through_opencode_effort_option() {
        let fixture = Fixture::new().await;
        let (_cancel, task) = fixture
            .start_with(
                "turn-effort",
                "normal",
                Some("opencode/effort-model"),
                Some("high"),
                None,
                None,
            )
            .await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .stop_reason,
            "end_turn"
        );
        let writes = fixture.config_writes();
        assert!(writes
            .iter()
            .any(|request| request["params"]["configId"] == "effort"
                && request["params"]["value"] == "high"));
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "turn.configuration"
                && event.payload["effectiveConfig"]["reasoningEffort"] == "high"));
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wire_auto_mode_answers_permission_requests_client_side() {
        let fixture = Fixture::new().await;
        let (_cancel, task) = fixture
            .start_with("turn-auto", "permission", None, None, Some("auto"), None)
            .await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .stop_reason,
            "end_turn"
        );
        // The fixture finishes the turn only after the client answered request
        // 17; reaching end_turn proves no broker wait occurred.
        let response = fixture
            .requests()
            .into_iter()
            .find(|request| request["id"] == 17)
            .expect("permission response recorded");
        assert_eq!(
            response["result"]["outcome"]["optionId"].as_str(),
            Some("once")
        );
        let events = fixture
            .store
            .complete_history(&fixture.manifest.id)
            .await
            .unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "permission.requested"));
        assert!(events
            .iter()
            .any(|event| event.event_type == "permission.resolved"
                && event.payload["outcome"] == "allow_once"
                && event.payload["autoApproved"] == true));
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wire_full_access_answers_with_allow_once() {
        let fixture = Fixture::new().await;
        let (_cancel, task) = fixture
            .start_with(
                "turn-full",
                "permission",
                None,
                None,
                Some("full-access"),
                None,
            )
            .await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .stop_reason,
            "end_turn"
        );
        let response = fixture
            .requests()
            .into_iter()
            .find(|request| request["id"] == 17)
            .expect("permission response recorded");
        assert_eq!(
            response["result"]["outcome"]["optionId"].as_str(),
            // Not `always`: OpenCode would keep that grant for later turns
            // of the resident session, including `ask` ones.
            Some("once")
        );
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wire_ask_mode_brokers_permission_requests() {
        let fixture = Fixture::new().await;
        let (cancel, task) = fixture
            .start_with("turn-ask", "permission", None, None, Some("ask"), None)
            .await;
        // The broker waits for a user decision; no answer is written for request
        // 17 until cancellation ends the turn.
        fixture.wait_for_method("session/prompt").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(fixture
            .requests()
            .iter()
            .all(|request| request["id"] != 17 || request["method"].is_string()));
        cancel.send(true).unwrap();
        assert!(task.await.unwrap().unwrap().cancelled);
        fixture.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wire_fork_session_creates_distinct_native_session() {
        let fixture = Fixture::new().await;
        let (_cancel, task) = fixture.start("turn-source", "normal").await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .stop_reason,
            "end_turn"
        );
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
        let state = fixture.driver.fork_session(context).await.unwrap();
        assert_eq!(state.native_session_id.as_deref(), Some("ses_forked"));
        assert!(fixture
            .requests()
            .iter()
            .any(|request| request["method"] == "session/fork"
                && request["params"]["sessionId"] == "ses_fixture"));
        fixture.finish().await;
    }
}
