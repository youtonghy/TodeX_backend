//! One resident ACP agent process per conversation, kept between turns
//! (Grok Build, Devin, OpenCode, DeepSeek Harness, configured ACP profiles).
//!
//! Each conversation gets an actor owning the process: it runs turns one at
//! a time, forwards live controls into the running turn, keeps serving
//! notifications between turns and stops after the idle keepalive
//! (`[agent].provider_keepalive_seconds`). A turn that ends in a clean
//! cancel keeps the process; any other failure discards it. The provider
//! supplies how to launch it; everything else is shared.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch, Mutex};

use crate::conversation::ProviderKind;
use crate::error::AppError;

use super::acp::{
    prewarm_acp_session, run_acp_turn_controlled, AcpConnectionState, AcpRuntimeOptions,
};
use super::process::{CommandSpec, JsonLineProcess};
use super::profile::ProviderProfile;
use super::rpc::{RpcClient, RpcPeer};
use super::types::{
    DriverContext, DriverEventSink, DriverPrompt, DriverTurnResult, PendingProviderControl,
    ProviderControl, ProviderPrewarm,
};

/// How long a live control waits for the running turn to acknowledge it.
const CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(20);
/// How long stopping a session waits for its process to exit.
const STOP_TIMEOUT: Duration = Duration::from_secs(6);

/// How to start a conversation's process: command and ACP options.
pub(super) struct ResidentLaunch {
    pub spec: CommandSpec,
    pub runtime: AcpRuntimeOptions,
}

#[derive(Clone)]
struct SessionHandle {
    workspace: PathBuf,
    /// Set while a prewarm's process waits for its first turn.
    warm_pending: Arc<AtomicBool>,
    turns: mpsc::Sender<ResidentRequest>,
    controls: mpsc::Sender<PendingProviderControl>,
    shutdown: watch::Sender<bool>,
    stopped: watch::Receiver<bool>,
}

/// What a session actor is asked to do, one at a time.
enum ResidentRequest {
    Turn(ResidentTurn),
    Warm(ResidentWarm),
}

/// Prepares the session for its first turn without running one.
struct ResidentWarm {
    context: DriverContext,
    settings: DriverPrompt,
    sink: DriverEventSink,
    respond_to: oneshot::Sender<Result<(), AppError>>,
}

/// The settings a process was started with by a prewarm; the CLI flags a
/// launch derives from them are still valid for a turn with the same ones.
#[derive(PartialEq, Eq)]
struct WarmSettings {
    model: Option<String>,
    reasoning_effort: Option<String>,
    permission_mode: Option<String>,
    work_mode: Option<String>,
}

impl WarmSettings {
    fn of(prompt: &DriverPrompt) -> Self {
        Self {
            model: prompt.model.clone(),
            reasoning_effort: prompt.reasoning_effort.clone(),
            permission_mode: prompt.permission_mode.clone(),
            work_mode: prompt.work_mode.clone(),
        }
    }
}

struct ResidentTurn {
    context: DriverContext,
    prompt: DriverPrompt,
    sink: DriverEventSink,
    cancel: watch::Receiver<bool>,
    respond_to: oneshot::Sender<ResidentReply>,
    /// How a cold start would launch this turn; set for the first turn
    /// after a prewarm, which may need a process started with its flags.
    relaunch: Option<Box<ResidentLaunch>>,
}

enum ResidentReply {
    Finished(Result<DriverTurnResult, AppError>),
    /// The actor stopped before starting this turn; `retry` is false when the
    /// stop was requested, so the turn must not reopen the session.
    NotStarted {
        turn: Box<ResidentTurn>,
        retry: bool,
    },
}

/// The resident sessions of one provider.
pub(super) struct ResidentSessions {
    provider: ProviderKind,
    /// The provider as named in errors ("Grok", "Devin", "OpenCode").
    label: &'static str,
    idle_timeout: Duration,
    max_sessions: usize,
    /// Restart an idle process before a turn once TodeX has rewritten the
    /// provider's config, for agents that read it only at startup.
    restart_on_config_change: bool,
    sessions: Mutex<HashMap<String, SessionHandle>>,
}

impl ResidentSessions {
    /// Sessions sized by `profile`'s resident process model.
    pub(super) fn new(profile: &ProviderProfile, label: &'static str) -> Self {
        Self {
            provider: profile.kind,
            label,
            idle_timeout: profile
                .process_model
                .idle_timeout()
                .expect("resident providers declare an idle timeout"),
            max_sessions: profile
                .process_model
                .max_sessions()
                .expect("resident providers declare a session limit"),
            restart_on_config_change: false,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Replaces the profile's idle timeout (the configured keepalive).
    pub(super) fn with_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    /// Starts a new process for the next turn when this provider's managed
    /// config revision moved since the running one started (see
    /// [`crate::agent_providers::config_revision_for`]). The agent resumes its
    /// session, so the conversation continues with the new config.
    pub(super) fn with_config_restart(mut self) -> Self {
        self.restart_on_config_change = true;
        self
    }

    /// Runs a turn on the conversation's session, starting it with `launch`
    /// when none is running. A turn that raced the session's own stop (idle
    /// timeout, discarded process) never reached the agent and is retried
    /// once on a new session.
    pub(super) async fn run_turn(
        &self,
        context: DriverContext,
        prompt: DriverPrompt,
        sink: DriverEventSink,
        cancel: watch::Receiver<bool>,
        launch: impl Fn(&DriverContext, &DriverPrompt) -> Result<ResidentLaunch, AppError>,
    ) -> Result<DriverTurnResult, AppError> {
        let label = self.label;
        let conversation_id = context.manifest.id.clone();
        let mut turn = ResidentTurn {
            context,
            prompt,
            sink,
            cancel,
            respond_to: oneshot::channel().0,
            relaunch: None,
        };
        let mut retried = false;
        loop {
            let handle = self.session(&conversation_id, &turn, &launch).await?;
            if turn.relaunch.is_none() && handle.warm_pending.load(Ordering::Acquire) {
                // Without one, the turn runs strictly on the warm process.
                turn.relaunch = launch(&turn.context, &turn.prompt).ok().map(Box::new);
            }
            let (respond_to, response) = oneshot::channel();
            turn.respond_to = respond_to;
            let (returned, retry) = match handle.turns.send(ResidentRequest::Turn(turn)).await {
                Ok(()) => match response.await {
                    Ok(ResidentReply::Finished(result)) => return result,
                    Ok(ResidentReply::NotStarted { turn, retry }) => (*turn, retry),
                    Err(_) => {
                        return Err(AppError::ProviderUnavailable(format!(
                            "{label} session stopped before turn completed"
                        )))
                    }
                },
                // Closed between lookup and send: the actor is stopping.
                Err(mpsc::error::SendError(ResidentRequest::Turn(turn))) => {
                    (turn, !*handle.shutdown.borrow())
                }
                Err(mpsc::error::SendError(ResidentRequest::Warm(_))) => {
                    unreachable!("a turn was sent")
                }
            };
            if !retry || retried {
                return Err(AppError::Conflict(format!(
                    "{label} session closed before the turn started; retry"
                )));
            }
            retried = true;
            turn = returned;
            wait_stopped(handle).await;
        }
    }

    /// The conversation's live session, waiting out one that is stopping and
    /// starting a new one when none remains.
    async fn session(
        &self,
        conversation_id: &str,
        turn: &ResidentTurn,
        launch: &impl Fn(&DriverContext, &DriverPrompt) -> Result<ResidentLaunch, AppError>,
    ) -> Result<SessionHandle, AppError> {
        let label = self.label;
        loop {
            let stopping = {
                let mut sessions = self.sessions.lock().await;
                sessions.retain(|_, handle| !*handle.stopped.borrow());
                match sessions.get(conversation_id) {
                    Some(handle) if handle.turns.is_closed() => handle.clone(),
                    Some(handle) => {
                        if handle.workspace != turn.context.manifest.workspace {
                            return Err(AppError::InvalidRequest(format!(
                                "{label} resident session workspace changed"
                            )));
                        }
                        return Ok(handle.clone());
                    }
                    None => {
                        if sessions.len() >= self.max_sessions {
                            return Err(AppError::ProviderUnavailable(format!(
                                "{label} resident session limit reached ({}); close an idle session",
                                self.max_sessions
                            )));
                        }
                        let handle = self.spawn_session(
                            &turn.context.manifest.workspace,
                            launch(&turn.context, &turn.prompt)?,
                            turn.context.manifest.ephemeral,
                        );
                        sessions.insert(conversation_id.to_owned(), handle.clone());
                        return Ok(handle);
                    }
                }
            };
            // Its process is still exiting; never run two on one session.
            wait_stopped(stopping.clone()).await;
            let mut sessions = self.sessions.lock().await;
            if sessions
                .get(conversation_id)
                .is_some_and(|current| current.stopped.same_channel(&stopping.stopped))
            {
                sessions.remove(conversation_id);
            }
        }
    }

    /// Starts the conversation's session and prepares it for its first turn
    /// (see [`super::acp::prewarm_acp_session`]). A conversation that has a
    /// session, or a full session table, is left alone: a prewarm never
    /// evicts. Neither does it start a sign-in that may need the user (it
    /// would hold the actor for the interactive auth timeout); the first
    /// turn does that. A turn arriving meanwhile waits for the prewarm on
    /// the actor.
    pub(super) async fn prewarm(
        &self,
        context: DriverContext,
        settings: DriverPrompt,
        sink: DriverEventSink,
        launch: impl Fn(&DriverContext, &DriverPrompt) -> Result<ResidentLaunch, AppError>,
    ) -> Result<ProviderPrewarm, AppError> {
        let label = self.label;
        let conversation_id = context.manifest.id.clone();
        let (respond_to, response) = oneshot::channel();
        {
            let mut sessions = self.sessions.lock().await;
            sessions.retain(|_, handle| !*handle.stopped.borrow());
            if sessions.contains_key(&conversation_id) {
                return Ok(ProviderPrewarm::AlreadyWarm);
            }
            if sessions.len() >= self.max_sessions {
                return Ok(ProviderPrewarm::Limit);
            }
            let launched = launch(&context, &settings)?;
            if launched.runtime.interactive_auth() {
                return Ok(ProviderPrewarm::AuthRequired);
            }
            let handle = self.spawn_session(
                &context.manifest.workspace,
                launched,
                context.manifest.ephemeral,
            );
            handle.warm_pending.store(true, Ordering::Release);
            // The actor's queue is new and empty: the prewarm is queued
            // before any turn can find the session.
            if handle
                .turns
                .try_send(ResidentRequest::Warm(ResidentWarm {
                    context,
                    settings,
                    sink,
                    respond_to,
                }))
                .is_err()
            {
                return Err(AppError::ProviderUnavailable(format!(
                    "{label} session stopped before it was prepared"
                )));
            }
            sessions.insert(conversation_id, handle);
        }
        match response.await {
            Ok(Ok(())) => Ok(ProviderPrewarm::Warmed),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(AppError::ProviderUnavailable(format!(
                "{label} session stopped before it was prepared"
            ))),
        }
    }

    /// Starts a session actor. A private conversation's session is
    /// `pinned`: its process holds the only copy of the agent's context, so
    /// it never idles out and is not restarted for a config change.
    fn spawn_session(
        &self,
        workspace: &Path,
        launch: ResidentLaunch,
        pinned: bool,
    ) -> SessionHandle {
        let ResidentLaunch { mut spec, runtime } = launch;
        spec.private |= pinned;
        let warm_pending = Arc::new(AtomicBool::new(false));
        let (turns, turn_rx) = mpsc::channel(1);
        let (controls, control_rx) = mpsc::channel(16);
        let (shutdown, shutdown_rx) = watch::channel(false);
        let (stopped_tx, stopped) = watch::channel(false);
        tokio::spawn(
            SessionActor {
                provider: self.provider,
                label: self.label,
                idle_timeout: if pinned {
                    super::types::PINNED_IDLE_TIMEOUT
                } else {
                    self.idle_timeout
                },
                spec,
                runtime,
                warm_pending: warm_pending.clone(),
                config_revision: (self.restart_on_config_change && !pinned)
                    .then(|| crate::agent_providers::config_revision_for(self.provider)),
            }
            .run(turn_rx, control_rx, shutdown_rx, stopped_tx),
        );
        SessionHandle {
            workspace: workspace.to_owned(),
            warm_pending,
            turns,
            controls,
            shutdown,
            stopped,
        }
    }

    /// Whether a turn is queued behind the running one.
    #[cfg(all(test, unix))]
    pub(super) async fn has_queued_turn(&self, conversation_id: &str) -> bool {
        self.sessions
            .lock()
            .await
            .get(conversation_id)
            .is_some_and(|handle| handle.turns.capacity() == 0)
    }

    /// Forwards a live control into the conversation's running turn.
    pub(super) async fn control(
        &self,
        conversation_id: &str,
        expected_turn_id: &str,
        request_id: &str,
        control: ProviderControl,
    ) -> Result<Value, AppError> {
        let label = self.label;
        let handle = self
            .sessions
            .lock()
            .await
            .get(conversation_id)
            .cloned()
            .ok_or_else(|| AppError::InvalidRequest(format!("{label} session is not active")))?;
        let (respond_to, response) = oneshot::channel();
        handle
            .controls
            .try_send(PendingProviderControl {
                expected_turn_id: expected_turn_id.to_owned(),
                request_id: request_id.to_owned(),
                control,
                respond_to,
            })
            .map_err(|_| {
                AppError::ProviderUnavailable(format!(
                    "{label} control channel is unavailable or full"
                ))
            })?;
        tokio::time::timeout(CONTROL_ACK_TIMEOUT, response)
            .await
            .map_err(|_| {
                AppError::ProviderUnavailable(format!("{label} control acknowledgement timed out"))
            })?
            .map_err(|_| {
                AppError::ProviderUnavailable(format!(
                    "{label} turn ended before control acknowledgement"
                ))
            })?
    }

    /// Conversation IDs with a session handle that has not stopped yet.
    pub(super) async fn live_ids(&self) -> Vec<String> {
        let mut sessions = self.sessions.lock().await;
        sessions.retain(|_, handle| !*handle.stopped.borrow());
        sessions
            .iter()
            .filter(|(_, handle)| !handle.turns.is_closed())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Stops the conversation's session, if any, and waits for it to exit.
    pub(super) async fn stop(&self, conversation_id: &str) {
        let handle = self.sessions.lock().await.remove(conversation_id);
        if let Some(handle) = handle {
            stop_session(handle).await;
        }
    }

    /// Stops every session: all are signalled before any is awaited.
    pub(super) async fn stop_all(&self) {
        let handles: Vec<_> = self
            .sessions
            .lock()
            .await
            .drain()
            .map(|(_, handle)| handle)
            .collect();
        for handle in &handles {
            let _ = handle.shutdown.send(true);
        }
        for handle in handles {
            stop_session(handle).await;
        }
    }
}

async fn stop_session(handle: SessionHandle) {
    let _ = handle.shutdown.send(true);
    wait_stopped(handle).await;
}

/// Waits, bounded by [`STOP_TIMEOUT`], for the session's actor to finish.
async fn wait_stopped(mut handle: SessionHandle) {
    let _ = tokio::time::timeout(STOP_TIMEOUT, handle.stopped.wait_for(|stopped| *stopped)).await;
}

struct SessionActor {
    provider: ProviderKind,
    label: &'static str,
    idle_timeout: Duration,
    spec: CommandSpec,
    runtime: AcpRuntimeOptions,
    warm_pending: Arc<AtomicBool>,
    /// The managed config revision the running process started with, when
    /// config changes restart it.
    config_revision: Option<(u64, u64)>,
}

impl SessionActor {
    async fn run(
        mut self,
        mut turns: mpsc::Receiver<ResidentRequest>,
        mut controls: mpsc::Receiver<PendingProviderControl>,
        mut shutdown: watch::Receiver<bool>,
        stopped: watch::Sender<bool>,
    ) {
        let label = self.label;
        let mut process: Option<JsonLineProcess> = None;
        let mut connection = AcpConnectionState::default();
        let mut last_sink: Option<DriverEventSink> = None;
        // Set by a prewarm until the next turn.
        let mut warmed_with: Option<WarmSettings> = None;
        let mut idle_deadline = tokio::time::Instant::now() + self.idle_timeout;
        loop {
            // Biased: a requested stop wins, then a waiting turn; the idle
            // deadline only fires when nothing else is ready.
            let request = tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                request = turns.recv() => match request { Some(request) => request, None => break },
                control = controls.recv() => {
                    if let Some(control) = control {
                        let _ = control.respond_to.send(Err(AppError::InvalidRequest(format!("{label} has no active turn"))));
                    }
                    continue;
                }
                notification = async { match process.as_mut() { Some(process) => process.read().await, None => std::future::pending().await } } => {
                    let Ok(Some(message)) = notification else { break };
                    let Some(process) = process.as_mut() else { continue };
                    if let Some(id) = message.get("id").filter(|_| message.get("method").is_some()) {
                        if process.send(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32800,"message":"no active turn"}})).await.is_err() { break; }
                    } else if let Some(sink) = &last_sink {
                        super::acp::observe_config_options(&mut connection, &message);
                        let (_tx, mut cancel) = watch::channel(false);
                        if super::acp::handle_acp_message(process, message, sink, &mut cancel, self.provider, true, super::acp::AutoApprove::Mediate, &mut connection).await.is_err() { break; }
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(idle_deadline) => break,
            };
            let ResidentTurn {
                context,
                prompt,
                sink,
                mut cancel,
                respond_to,
                relaunch,
            } = match request {
                ResidentRequest::Turn(turn) => turn,
                ResidentRequest::Warm(warm) => {
                    let ResidentWarm {
                        context,
                        settings,
                        sink,
                        respond_to,
                    } = warm;
                    if process.is_none() {
                        match JsonLineProcess::spawn(&self.spec).await {
                            Ok(spawned) => process = Some(spawned),
                            Err(error) => {
                                let _ = respond_to.send(Err(error));
                                break;
                            }
                        }
                    }
                    let Some(running) = process.as_mut() else {
                        break;
                    };
                    let result = tokio::select! {
                        result = prewarm_acp_session(running, &context, &settings, &sink, &self.runtime, &mut connection) => result,
                        _ = shutdown.changed() => { let _ = respond_to.send(Err(AppError::TurnCancelled)); break; }
                    };
                    let prepared = result.is_ok();
                    let _ = respond_to.send(result);
                    if !prepared {
                        break;
                    }
                    // Notifications before the first turn are observed, not
                    // journalled.
                    if last_sink.is_none() {
                        warmed_with = Some(WarmSettings::of(&settings));
                        last_sink = Some(sink);
                    }
                    idle_deadline = tokio::time::Instant::now() + self.idle_timeout;
                    continue;
                }
            };
            self.warm_pending.store(false, Ordering::Release);
            let warmed = warmed_with.take();
            // A process a prewarm started with this turn's settings still
            // has the flags they map to.
            let warmed_for_turn = warmed
                .as_ref()
                .is_some_and(|warmed| *warmed == WarmSettings::of(&prompt));
            if warmed.is_some() && !warmed_for_turn && self.runtime.allow_cli_config_fallback {
                // The warm's flags do not match and this agent may only take
                // the turn's config as flags: start over as a cold first
                // turn would, instead of failing on the warm process.
                if let Some(relaunch) = relaunch {
                    if let Some(mut stale) = process.take() {
                        stale.terminate().await;
                    }
                    connection = AcpConnectionState::default();
                    last_sink = None;
                    self.spec = relaunch.spec;
                    self.runtime = relaunch.runtime;
                }
            }
            if let Some(started_with) = self.config_revision {
                let current = crate::agent_providers::config_revision_for(self.provider);
                if current != started_with {
                    // Turns run one at a time, so the process is idle here.
                    if let Some(mut stale) = process.take() {
                        stale.terminate().await;
                    }
                    connection = AcpConnectionState::default();
                    last_sink = None;
                    self.config_revision = Some(current);
                }
            }
            if process.is_none() {
                match JsonLineProcess::spawn(&self.spec).await {
                    Ok(spawned) => process = Some(spawned),
                    Err(error) => {
                        let _ = respond_to.send(ResidentReply::Finished(Err(error)));
                        break;
                    }
                }
            }
            let mut options = self.runtime.clone();
            // A reused process cannot apply a new CLI fallback; require a
            // protocol ACK.
            if last_sink.is_some() && !warmed_for_turn {
                options.allow_cli_config_fallback = false;
            }
            let Some(running) = process.as_mut() else {
                break;
            };
            let result = tokio::select! {
                result = run_acp_turn_controlled(running, context, prompt, &sink, &mut cancel, options, &mut connection, Some(&mut controls)) => result,
                _ = shutdown.changed() => { let _ = respond_to.send(ResidentReply::Finished(Err(AppError::TurnCancelled))); break; }
            };
            // A cancel the agent acknowledged in time left the session idle;
            // anything else may leave work running in the process.
            let clean_cancel = connection.take_clean_cancel();
            let reusable = result
                .as_ref()
                .is_ok_and(|result| !result.cancelled || clean_cancel);
            last_sink = Some(sink);
            while let Ok(control) = controls.try_recv() {
                let _ = control
                    .respond_to
                    .send(Err(AppError::InvalidRequest(format!(
                        "{label} turn already ended"
                    ))));
            }
            if !reusable {
                turns.close();
                controls.close();
            }
            let _ = respond_to.send(ResidentReply::Finished(result));
            if !reusable {
                break;
            }
            idle_deadline = tokio::time::Instant::now() + self.idle_timeout;
        }
        turns.close();
        controls.close();
        if let Some(process) = process.as_mut() {
            process.terminate().await;
        }
        // A turn queued before the close never reached the agent: hand it
        // back, after the process is gone, so the caller can reopen.
        let retry = !*shutdown.borrow();
        while let Ok(request) = turns.try_recv() {
            match request {
                ResidentRequest::Turn(mut turn) => {
                    let respond_to = std::mem::replace(&mut turn.respond_to, oneshot::channel().0);
                    let _ = respond_to.send(ResidentReply::NotStarted {
                        turn: Box::new(turn),
                        retry,
                    });
                }
                // Dropping its reply tells the prewarm the session stopped.
                ResidentRequest::Warm(_) => {}
            }
        }
        let _ = stopped.send(true);
    }
}

/// The child environment of a resident ACP CLI: `defaults`, plus every
/// allowlisted variable set in the daemon's environment. Invalid names and
/// every `TODEX_*` name are never forwarded: besides the daemon's own
/// `TODEX_AGENTD_*` settings, that prefix carries what TodeX itself sets for
/// a launch (agent MCP endpoints and tokens), which
/// must not leak in from the daemon's environment.
pub(super) fn allowlisted_environment(
    defaults: &[(&str, &str)],
    allowlist: &[String],
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = defaults
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    for key in allowlist {
        if !valid_env_name(key) || key.starts_with("TODEX_") {
            continue;
        }
        if let Ok(value) = std::env::var(key) {
            env.insert(key.clone(), value);
        }
    }
    env
}

pub(super) fn valid_env_name(value: &str) -> bool {
    let mut chars = value.chars();
    chars
        .next()
        .is_some_and(|ch| ch == '_' || ch.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

/// The ACP `initialize` handshake of a resident CLI, requiring protocol
/// version 1. `client_meta` becomes `clientCapabilities._meta`.
pub(super) async fn initialize_acp(
    process: &mut JsonLineProcess,
    peer: RpcPeer,
    client_meta: Option<Value>,
    timeout: Option<Duration>,
) -> Result<Value, AppError> {
    let mut capabilities = json!({
        "fs": {"readTextFile": false, "writeTextFile": false},
        "terminal": false,
        "session": {"configOptions": {}},
    });
    if let Some(meta) = client_meta {
        capabilities["_meta"] = meta;
    }
    let result = RpcClient::new(process, peer)
        .request(
            "initialize",
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": capabilities,
                "clientInfo": {"name": "todex-agentd", "title": "TodeX 2.0", "version": crate::version::APP_VERSION},
            }),
            timeout,
        )
        .await?;
    if result.get("protocolVersion").and_then(Value::as_u64) != Some(1) {
        return Err(AppError::Unsupported(format!(
            "{} negotiated an unsupported ACP protocol version",
            peer.name
        )));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_forwards_only_valid_allowlisted_names() {
        assert!(valid_env_name("XAI_API_KEY"));
        assert!(!valid_env_name("XAI-API-KEY"));
        assert!(!valid_env_name("1SECRET"));
        let env = allowlisted_environment(
            &[("NO_COLOR", "1")],
            &[
                "PATH".to_owned(),
                "TODEX_AGENTD_PORT".to_owned(),
                "TODEX_AGENT_MCP_TOKEN".to_owned(),
                "BAD-NAME".to_owned(),
            ],
        );
        assert_eq!(env.get("NO_COLOR").map(String::as_str), Some("1"));
        assert!(env.contains_key("PATH"));
        assert!(!env
            .keys()
            .any(|key| key.starts_with("TODEX_") || key == "BAD-NAME"));
    }
}
