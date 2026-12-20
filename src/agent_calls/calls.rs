//! Agent calls made through `todex_agents`: which child conversation each
//! parent started, the state of each child's running turn, and what the
//! parent's journal records about them (`agent.call.*`).
//!
//! A started turn is followed by a background monitor that reads the
//! child's [`LiveTap`] until the turn ends, whether or not the tool call
//! that started it is still waiting, so a later `agent_wait` can pick up
//! the result and the parent learns about the end. Results (the child's
//! assistant text) live in memory only: every `agent_wait` can read a
//! finished turn's result until the child's next turn starts or
//! [`RESULT_TTL`] after the turn ended, when the output is dropped.
//!
//! A call being started holds a [`Reservation`] from before its child is
//! created or prompted until [`AgentCalls::track`] follows the turn: it
//! counts against the parent's limit, claims the child (a second
//! `agent_turn` of the same child is refused), and learns about the
//! parent's turn being stopped meanwhile, so that call's child turn is
//! cancelled as soon as it exists.
//!
//! A turn started in the background (`background: true`) wakes its parent
//! when it ends: a notice with its result joins the parent's follow-up
//! queue ([`ConversationSupervisor::queue_notice_owned`]), so it starts a
//! turn right away when the parent is idle, or after the running one. A
//! result the caller already got from a tool (`agent_wait`, or the starting
//! call itself) is not announced again, and a notice still queued then is
//! withdrawn. Ends the parent caused (its own turn stopped) wake nobody.
//!
//! Lifecycle: a parent turn that is cancelled or interrupted cancels its
//! running children; a deleted parent takes its children with it (running
//! ones are cancelled first); running calls are listed in
//! `$DATA_DIR/agent-calls.json`, and calls a daemon restart cut off are
//! reported to their parent as `agent.call.failed` with
//! `error.code = "DAEMON_RESTARTED"`.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;

use super::events::{assistant_text, ends_turn, TurnEvents};
use super::{StartedTurn, LIMITS};
use crate::conversation::{
    ConversationEvent, ConversationManifest, ConversationStatus, LiveTap, ProviderKind,
};
use crate::error::AppError;
use crate::provider::{ConversationHooks, ConversationSupervisor};
use crate::secure_fs;

const CALLS_FILE: &str = "agent-calls.json";
/// Assistant text kept per turn for the tool result; more is cut.
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// Output recorded in a parent's `agent.call.*` event.
const MAX_EVENT_OUTPUT_BYTES: usize = 64 * 1024;
/// Prompt text recorded in a parent's `agent.call.started` event.
const MAX_EVENT_TEXT_BYTES: usize = 16 * 1024;
/// How long a finished turn's output is kept after the turn ended.
pub(crate) const RESULT_TTL: Duration = Duration::from_secs(30 * 60);
/// How long deleting a parent waits for a cancelled child turn to stop.
const CHILD_STOP_TIMEOUT: Duration = Duration::from_secs(30);
const TRUNCATED_NOTE: &str = "\n[output truncated]";
/// How long a child turn's events may stay quiet before its monitor checks
/// that the turn is still running.
#[cfg(not(test))]
const QUIET_CHECK: Duration = Duration::from_secs(30);
#[cfg(test)]
const QUIET_CHECK: Duration = Duration::from_millis(300);
/// How long a monitor still waits for the end of a turn that no longer
/// runs before it settles the call without it.
#[cfg(not(test))]
const END_GRACE: Duration = Duration::from_secs(5);
#[cfg(test)]
const END_GRACE: Duration = Duration::from_millis(300);
/// How long a monitor waits, after a turn's end, for the supervisor to
/// release the child before it settles the call anyway.
const RELEASE_WAIT: Duration = Duration::from_secs(5);
/// `error.code` of a call whose turn ended without its end reaching the
/// monitor.
const TURN_END_UNOBSERVED: &str = "TURN_END_UNOBSERVED";
/// Prefix of the follow-up queue item (and so the `clientRequestId` of the
/// parent's user message) that tells the parent a background call ended;
/// the child turn id follows.
const NOTICE_ID_PREFIX: &str = "agent-call-";

/// The state of one agent-call turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CallStatus {
    Running,
    WaitingPermission,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl CallStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::WaitingPermission => "waiting_permission",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    pub(crate) fn is_running(self) -> bool {
        matches!(self, Self::Running | Self::WaitingPermission)
    }

    /// From a terminal event type (`turn.completed`, `conversation.failed`,
    /// ...).
    fn from_terminal(event_type: &str) -> Self {
        let status = event_type
            .strip_prefix("turn.")
            .or_else(|| event_type.strip_prefix("conversation."))
            .unwrap_or(event_type);
        match status {
            "completed" => Self::Completed,
            "cancelled" => Self::Cancelled,
            "interrupted" => Self::Interrupted,
            _ => Self::Failed,
        }
    }

    /// The status a tool result reports: waiting for a permission is still
    /// running.
    pub(crate) fn reported(self) -> &'static str {
        match self {
            Self::WaitingPermission => Self::Running.as_str(),
            other => other.as_str(),
        }
    }
}

/// Who stopped a cancelled call: the user (in the child's conversation or
/// with a client's stop button), the calling agent (`agent_cancel`, or
/// `agent_turn` with `interrupt`), or the parent's own turn ending.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StoppedBy {
    User,
    Caller,
    Parent,
}

/// What a call's result tells the calling agent about a call the user
/// stopped, so it does not just run it again.
pub(crate) const USER_STOPPED_NOTE: &str = "The user stopped this agent call. Do not run it \
     again unchanged: end your turn and wait for the user's instructions, unless they \
     already told you how to go on.";

/// Why a call failed: `{ code?, message }`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct CallError {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
}

impl CallError {
    /// From the payload of a terminal event (`code`, and `message` or
    /// `error`, which may be a string or `{ code?, message }`).
    fn from_terminal(payload: &Value) -> Self {
        let error = payload.get("error");
        let code = payload
            .get("code")
            .or_else(|| error.and_then(|error| error.get("code")))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.and_then(Value::as_str))
            .or_else(|| {
                error
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("the agent call did not complete")
            .to_owned();
        Self { code, message }
    }
}

/// What `agent_run`, `agent_turn` and `agent_wait` return.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CallResult {
    pub conversation_id: String,
    pub turn_id: String,
    pub status: CallStatus,
    pub output: String,
    pub error: Option<CallError>,
    /// Set when the call was cancelled.
    pub stopped_by: Option<StoppedBy>,
}

impl CallResult {
    /// The turn ended: the caller has its result.
    pub(crate) fn is_final(&self) -> bool {
        !self.status.is_running()
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut result = json!({
            "conversationId": self.conversation_id,
            "turnId": self.turn_id,
            "status": self.status.reported(),
            "output": self.output,
            "error": self.error,
        });
        if let Some(stopped_by) = self.stopped_by {
            result["stoppedBy"] = json!(stopped_by);
            if stopped_by == StoppedBy::User {
                result["note"] = json!(USER_STOPPED_NOTE);
            }
        }
        result
    }
}

#[derive(Clone, Debug)]
struct TurnState {
    status: CallStatus,
    output: String,
    truncated: bool,
    error: Option<CallError>,
    /// Who asked the running turn to stop (the first to ask); once it
    /// ended, who stopped it if it was cancelled.
    stopped_by: Option<StoppedBy>,
}

impl TurnState {
    fn push_output(&mut self, text: &str) {
        if self.truncated {
            return;
        }
        let room = MAX_OUTPUT_BYTES.saturating_sub(self.output.len());
        if text.len() <= room {
            self.output.push_str(text);
        } else {
            self.output.push_str(prefix(text, room));
            self.output.push_str(TRUNCATED_NOTE);
            self.truncated = true;
        }
    }
}

/// Whether the end of a background turn still has to reach its parent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wake {
    /// Not told yet.
    Pending,
    /// Its notice is being queued in the parent.
    Queuing,
    /// Its notice is queued in the parent (or already ran there).
    Queued,
    /// Nothing to tell: not a background turn, the parent caused the end,
    /// or the caller got the result from a tool.
    Done,
}

/// One child turn an agent call started.
struct CallTurn {
    turn_id: String,
    state: watch::Sender<TurnState>,
    started: Instant,
    started_at: Timestamp,
    /// Started with `background`: its end wakes the parent.
    background: bool,
    wake: Mutex<Wake>,
}

impl CallTurn {
    fn status(&self) -> CallStatus {
        self.state.borrow().status
    }

    fn wake(&self) -> std::sync::MutexGuard<'_, Wake> {
        self.wake
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

struct ChildCall {
    parent_id: String,
    owner_id: String,
    /// The title `agent_run` gave the child (its manifest may only hold it
    /// encrypted).
    title: Option<String>,
    /// The latest turn an agent call started.
    turn: Option<Arc<CallTurn>>,
}

/// What `agent_status` shows of a child's latest agent-call turn.
#[derive(Clone, Debug)]
pub(crate) struct TurnSnapshot {
    pub turn_id: String,
    pub status: CallStatus,
    pub output: String,
    pub error: Option<CallError>,
    pub stopped_by: Option<StoppedBy>,
    pub background: bool,
    pub started_at: Timestamp,
    pub title: Option<String>,
}

/// A call being started (see [`Reservation`]).
struct Starting {
    parent_id: String,
    /// The child an `agent_turn` continues; `None` for `agent_run`, whose
    /// child does not exist yet.
    child_id: Option<String>,
    /// The parent's turn that made the call, when one was running.
    parent_turn: Option<String>,
    /// That turn was cancelled or interrupted meanwhile.
    stopped: bool,
}

#[derive(Default)]
struct State {
    /// child conversation id → its call.
    children: HashMap<String, ChildCall>,
    /// Calls being started, by reservation id.
    starting: HashMap<u64, Starting>,
    next_start: u64,
}

impl State {
    /// Running and starting calls of `parent_id`.
    fn running(&self, parent_id: &str) -> usize {
        let running = self
            .children
            .values()
            .filter(|child| {
                child.parent_id == parent_id
                    && child
                        .turn
                        .as_ref()
                        .is_some_and(|turn| turn.status().is_running())
            })
            .count();
        let starting = self
            .starting
            .values()
            .filter(|starting| starting.parent_id == parent_id)
            .count();
        running + starting
    }

    /// The turn an agent call is running in `child_id`, if any.
    fn running_turn(&self, child_id: &str) -> Option<String> {
        let turn = self.children.get(child_id)?.turn.as_ref()?;
        turn.status().is_running().then(|| turn.turn_id.clone())
    }
}

/// Why a call cannot start now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartRefusal {
    /// The parent runs [`LIMITS`]`.max_concurrent_calls` calls already.
    Limit,
    /// The child runs a turn (`Some`), or another call is starting one.
    Busy(Option<String>),
}

/// A running call as `agent-calls.json` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunningCall {
    parent_conversation_id: String,
    child_conversation_id: String,
    child_turn_id: String,
    agent: ProviderKind,
    #[serde(with = "crate::time::serde_timestamp")]
    started_at: Timestamp,
}

#[derive(Default, Serialize, Deserialize)]
struct CallsFile {
    #[serde(default)]
    calls: Vec<RunningCall>,
}

/// The agent calls of every conversation.
#[derive(Clone)]
pub(crate) struct AgentCalls {
    inner: Arc<Inner>,
}

struct Inner {
    supervisor: ConversationSupervisor,
    path: PathBuf,
    state: Mutex<State>,
    /// Running calls as persisted, by child turn id.
    persisted: Mutex<HashMap<String, RunningCall>>,
    /// Conversations that have (or may have) children, so removing any
    /// other conversation does not scan for children.
    parents: Mutex<HashSet<String>>,
    /// Serializes writes of `agent-calls.json`.
    write: tokio::sync::Mutex<()>,
}

/// A call being started, from before its child is created or prompted
/// until [`AgentCalls::track`] takes it (or it is dropped): counted against
/// the parent's limit, holding its child (if it continues one), and marked
/// when the parent's turn is stopped meanwhile.
pub(crate) struct Reservation {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.inner.lock().starting.remove(&self.id);
    }
}

impl AgentCalls {
    /// The calls of a daemon whose conversations run on `supervisor`, and
    /// the supervisor hooks that apply their lifecycle.
    pub(crate) fn new(data_dir: &Path, supervisor: ConversationSupervisor) -> Self {
        let calls = Self {
            inner: Arc::new(Inner {
                supervisor: supervisor.clone(),
                path: data_dir.join(CALLS_FILE),
                state: Mutex::default(),
                persisted: Mutex::default(),
                parents: Mutex::default(),
                write: tokio::sync::Mutex::new(()),
            }),
        };
        supervisor.set_hooks(Arc::new(Hooks(Arc::downgrade(&calls.inner))));
        calls
    }

    /// Startup, after conversation recovery: learns which conversations
    /// have children and reports the calls the previous daemon left running
    /// to their parents (`agent.call.failed`, `DAEMON_RESTARTED`), then
    /// clears the list.
    pub(crate) async fn start(&self) {
        match self.inner.supervisor.list().await {
            Ok(manifests) => {
                let mut parents = self.inner.parents();
                parents.extend(
                    manifests
                        .into_iter()
                        .filter_map(|manifest| manifest.parent_conversation_id),
                );
            }
            Err(error) => {
                tracing::warn!(%error, "cannot list conversations to find agent call children")
            }
        }
        self.recover_leftovers().await;
    }

    /// `parent_id` is about to get a child: deleting it deletes them.
    pub(crate) fn note_parent(&self, parent_id: &str) {
        self.inner.parents().insert(parent_id.to_owned());
    }

    async fn recover_leftovers(&self) {
        let path = self.inner.path.clone();
        let leftovers = match tokio::fs::read(&path).await {
            Ok(bytes) => match serde_json::from_slice::<CallsFile>(&bytes) {
                Ok(file) => file.calls,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "ignoring an unreadable agent call list");
                    Vec::new()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot read the agent call list");
                return;
            }
        };
        for call in leftovers {
            let payload = json!({
                "childConversationId": call.child_conversation_id,
                "childTurnId": call.child_turn_id,
                "status": CallStatus::Failed.as_str(),
                "error": CallError {
                    code: Some("DAEMON_RESTARTED".to_owned()),
                    message: "TodeX restarted while this agent call was running".to_owned(),
                },
            });
            if let Err(error) = self
                .inner
                .supervisor
                .append_agent_event(&call.parent_conversation_id, "agent.call.failed", payload)
                .await
            {
                if !matches!(error, AppError::NotFound(_)) {
                    tracing::warn!(
                        parent = %call.parent_conversation_id,
                        child = %call.child_conversation_id,
                        %error,
                        "cannot report an agent call cut off by a restart"
                    );
                }
            }
        }
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot clear the agent call list")
            }
        }
    }

    /// Starts a call of `parent_id`, continuing `child_id` if given:
    /// refused at the parent's limit ([`LIMITS`]) and while the child runs
    /// a turn or another call is starting one. Checked and claimed in one
    /// step, so of two calls racing for one child only one starts.
    pub(crate) fn reserve(
        &self,
        parent_id: &str,
        child_id: Option<&str>,
    ) -> Result<Reservation, StartRefusal> {
        let supervisor = &self.inner.supervisor;
        let mut state = self.inner.lock();
        if let Some(child_id) = child_id {
            if state
                .starting
                .values()
                .any(|starting| starting.child_id.as_deref() == Some(child_id))
            {
                return Err(StartRefusal::Busy(None));
            }
            if let Some(turn_id) = state
                .running_turn(child_id)
                .or_else(|| supervisor.active_turn_id(child_id))
            {
                return Err(StartRefusal::Busy(Some(turn_id)));
            }
        }
        if state.running(parent_id) >= LIMITS.max_concurrent_calls {
            return Err(StartRefusal::Limit);
        }
        let id = state.next_start;
        state.next_start += 1;
        state.starting.insert(
            id,
            Starting {
                parent_id: parent_id.to_owned(),
                child_id: child_id.map(ToOwned::to_owned),
                parent_turn: supervisor.active_turn_id(parent_id),
                stopped: false,
            },
        );
        Ok(Reservation {
            inner: self.inner.clone(),
            id,
        })
    }

    /// Records a started child turn, tells the parent
    /// (`agent.call.started`) and follows the turn in the background.
    /// When the parent's turn that made the call was stopped while the call
    /// was starting, the child turn is cancelled right away and this
    /// returns `true`.
    pub(crate) async fn track(
        &self,
        reservation: Reservation,
        parent: &ConversationManifest,
        started: StartedTurn<LiveTap>,
        text: &str,
        title: Option<&str>,
        background: bool,
    ) -> bool {
        let StartedTurn {
            manifest: child,
            turn_id,
            events,
            model,
            reasoning_effort,
        } = started;
        let (state, _) = watch::channel(TurnState {
            status: CallStatus::Running,
            output: String::new(),
            truncated: false,
            error: None,
            stopped_by: None,
        });
        let started_at = Timestamp::now();
        let turn = Arc::new(CallTurn {
            turn_id: turn_id.clone(),
            state,
            started: Instant::now(),
            started_at,
            background,
            wake: Mutex::new(if background {
                Wake::Pending
            } else {
                Wake::Done
            }),
        });
        let stopped = {
            let mut state = self.inner.lock();
            let starting = state.starting.remove(&reservation.id);
            let title = title.map(ToOwned::to_owned).or_else(|| {
                state
                    .children
                    .get(&child.id)
                    .and_then(|known| known.title.clone())
            });
            state.children.insert(
                child.id.clone(),
                ChildCall {
                    parent_id: parent.id.clone(),
                    owner_id: child.owner_id.clone(),
                    title,
                    turn: Some(turn.clone()),
                },
            );
            // From here on stopping the parent's turn cancels this child
            // (`cancel_children`); whatever stopped it before is caught
            // here: the mark, or the turn no longer running.
            starting.is_some_and(|starting| {
                starting.stopped
                    || starting.parent_turn.is_some_and(|parent_turn| {
                        self.inner.supervisor.active_turn_id(&parent.id).as_deref()
                            != Some(parent_turn.as_str())
                    })
            })
        };
        drop(reservation);
        if stopped {
            self.inner.mark_stopped(&turn, StoppedBy::Parent);
        }
        // A private conversation's calls leave no record on disk; a restart
        // forgets both conversations anyway.
        if !parent.ephemeral && !child.ephemeral {
            self.inner
                .persist_running(RunningCall {
                    parent_conversation_id: parent.id.clone(),
                    child_conversation_id: child.id.clone(),
                    child_turn_id: turn_id.clone(),
                    agent: child.provider,
                    started_at,
                })
                .await;
        }
        let mut payload = json!({
            "childConversationId": child.id,
            "childTurnId": turn_id,
            "agent": child.provider,
            "text": bounded(text, MAX_EVENT_TEXT_BYTES),
            "status": CallStatus::Running.as_str(),
            "startedAt": started_at,
        });
        if background {
            payload["background"] = json!(true);
        }
        let preset = child.agent_preset.as_ref();
        for (field, value) in [
            ("model", model.as_deref()),
            ("reasoningEffort", reasoning_effort.as_deref()),
            ("title", title),
            ("presetId", preset.map(|preset| preset.id.as_str())),
            ("presetName", preset.map(|preset| preset.name.as_str())),
        ] {
            if let Some(value) = value {
                payload[field] = json!(value);
            }
        }
        self.inner
            .record(&parent.id, "agent.call.started", payload)
            .await;
        if let Some(events) = events {
            let inner = self.inner.clone();
            let parent_id = parent.id.clone();
            let child_id = child.id.clone();
            let owner_id = child.owner_id.clone();
            tokio::spawn(async move {
                inner
                    .monitor(parent_id, owner_id, child_id, turn, events)
                    .await
            });
        }
        if stopped {
            if let Err(error) = self
                .inner
                .supervisor
                .cancel_owned(&child.owner_id, &child.id, Some(&turn_id))
                .await
            {
                tracing::warn!(child = %child.id, %error, "cannot cancel an agent call of a stopped turn");
            }
        }
        stopped
    }

    /// Waits up to `wait` for the child's latest agent-call turn (only
    /// `turn_id`, if given) to end. A finished result stays readable by
    /// later waits until its output expires ([`RESULT_TTL`]).
    pub(crate) async fn wait(
        &self,
        child_id: &str,
        turn_id: Option<&str>,
        wait: Duration,
    ) -> Result<CallResult, AppError> {
        let turn = {
            let state = self.inner.lock();
            state
                .children
                .get(child_id)
                .and_then(|child| child.turn.clone())
        };
        let Some(turn) = turn.filter(|turn| turn_id.is_none_or(|id| id == turn.turn_id)) else {
            return Err(AppError::NotFound(match turn_id {
                Some(turn_id) => format!("turn {turn_id} is not a known agent call turn"),
                None => "this conversation has no agent call turn to wait for".to_owned(),
            }));
        };
        let mut receiver = turn.state.subscribe();
        let _ =
            tokio::time::timeout(wait, receiver.wait_for(|state| !state.status.is_running())).await;
        let snapshot = turn.state.borrow().clone();
        Ok(CallResult {
            conversation_id: child_id.to_owned(),
            turn_id: turn.turn_id.clone(),
            status: snapshot.status,
            output: snapshot.output,
            error: snapshot.error,
            stopped_by: snapshot.stopped_by,
        })
    }

    /// Notes that `by` is about to stop the child's agent-call turn
    /// (`turn_id`, else the running one), so its cancellation is reported
    /// as theirs. Without a note, a cancelled call counts as stopped by
    /// the user.
    pub(crate) fn note_stop(&self, child_id: &str, turn_id: Option<&str>, by: StoppedBy) {
        let turn = {
            let state = self.inner.lock();
            state
                .children
                .get(child_id)
                .and_then(|child| child.turn.clone())
        };
        if let Some(turn) = turn.filter(|turn| turn_id.is_none_or(|id| id == turn.turn_id)) {
            self.inner.mark_stopped(&turn, by);
        }
    }

    /// The caller got the end of the child's `turn_id` in a tool result:
    /// a background turn's notice is not sent, or withdrawn while queued.
    pub(crate) async fn delivered(&self, child_id: &str, turn_id: &str) {
        let Some((turn, parent_id, owner_id)) = self.inner.call_turn(child_id, turn_id) else {
            return;
        };
        let previous = std::mem::replace(&mut *turn.wake(), Wake::Done);
        // `Queuing`: the monitor withdraws it itself once it is queued.
        if previous == Wake::Queued {
            self.inner
                .withdraw_notice(&owner_id, &parent_id, &turn.turn_id)
                .await;
        }
    }

    /// The child's latest agent-call turn, if this daemon started one.
    pub(crate) fn latest(&self, child_id: &str) -> Option<TurnSnapshot> {
        let state = self.inner.lock();
        let child = state.children.get(child_id)?;
        let turn = child.turn.as_ref()?;
        let current = turn.state.borrow();
        Some(TurnSnapshot {
            turn_id: turn.turn_id.clone(),
            status: current.status,
            output: current.output.clone(),
            error: current.error.clone(),
            stopped_by: current.stopped_by,
            background: turn.background,
            started_at: turn.started_at,
            title: child.title.clone(),
        })
    }
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn parents(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.parents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The agent-call turn `turn_id` of `child_id`, with the child's parent
    /// and owner.
    fn call_turn(&self, child_id: &str, turn_id: &str) -> Option<(Arc<CallTurn>, String, String)> {
        let state = self.lock();
        let child = state.children.get(child_id)?;
        let turn = child.turn.as_ref().filter(|turn| turn.turn_id == turn_id)?;
        Some((
            turn.clone(),
            child.parent_id.clone(),
            child.owner_id.clone(),
        ))
    }

    /// Queues `text` in the parent as the notice of a background turn's
    /// end, unless the caller got the result meanwhile.
    async fn wake_parent(&self, parent_id: &str, owner_id: &str, turn: &CallTurn, text: String) {
        {
            let mut wake = turn.wake();
            if *wake != Wake::Pending {
                return;
            }
            *wake = Wake::Queuing;
        }
        let item_id = notice_id(&turn.turn_id);
        let queued = self
            .supervisor
            .queue_notice_owned(owner_id, parent_id, &item_id, text)
            .await;
        let delivered = {
            let mut wake = turn.wake();
            let delivered = *wake == Wake::Done;
            if !delivered {
                *wake = Wake::Queued;
            }
            delivered
        };
        match queued {
            Ok(_) if delivered => {
                self.withdraw_notice(owner_id, parent_id, &turn.turn_id)
                    .await
            }
            Ok(_) => {}
            // A parent that is gone has nobody to wake.
            Err(AppError::NotFound(_)) => {}
            Err(error) => {
                tracing::warn!(parent = %parent_id, %error, "cannot queue the end of a background agent call");
            }
        }
    }

    /// Removes a background turn's notice the parent has not started yet.
    async fn withdraw_notice(&self, owner_id: &str, parent_id: &str, turn_id: &str) {
        match self
            .supervisor
            .queue_remove_owned(owner_id, parent_id, &notice_id(turn_id))
            .await
        {
            // Not queued (any more): it ran already, or never got in.
            Ok(_) | Err(AppError::NotFound(_)) => {}
            Err(error) => {
                tracing::warn!(parent = %parent_id, %error, "cannot withdraw an agent call notice");
            }
        }
    }

    /// Journals `event_type` into the parent. A parent that is gone (or
    /// cannot be written) only costs the record.
    async fn record(&self, parent_id: &str, event_type: &str, payload: Value) {
        if let Err(error) = self
            .supervisor
            .append_agent_event(parent_id, event_type, payload)
            .await
        {
            if !matches!(error, AppError::NotFound(_)) {
                tracing::warn!(parent = %parent_id, event_type, %error, "cannot record an agent call event");
            }
        }
    }

    /// Follows a child turn until it ends, then records the end.
    async fn monitor(
        self: Arc<Self>,
        parent_id: String,
        owner_id: String,
        child_id: String,
        turn: Arc<CallTurn>,
        mut events: LiveTap,
    ) {
        let mut pending_permissions = HashSet::new();
        let ended = 'follow: loop {
            let next = match tokio::time::timeout(QUIET_CHECK, events.next_batch()).await {
                Ok(next) => next,
                Err(_)
                    if self.supervisor.active_turn_id(&child_id).as_deref()
                        == Some(turn.turn_id.as_str()) =>
                {
                    continue
                }
                // The turn no longer runs, yet its end was not seen: it is
                // about to arrive, or it never will.
                Err(_) => match tokio::time::timeout(END_GRACE, events.next_batch()).await {
                    Ok(next) => next,
                    Err(_) => break 'follow Ended::Unobserved,
                },
            };
            let Ok(batch) = next else {
                break 'follow Ended::Closed;
            };
            for event in batch {
                if self
                    .observe(
                        &parent_id,
                        &child_id,
                        &turn,
                        &event,
                        &mut pending_permissions,
                    )
                    .await
                {
                    break 'follow Ended::Terminal(Box::new(event));
                }
            }
        };
        // Nothing more is read for this turn: stop tapping.
        drop(events);
        // The supervisor journals the end before it releases the child, so
        // a result read in between would be refused a follow-up turn
        // (CONFLICT). Settle the call once the child is free.
        let release_by = tokio::time::Instant::now() + RELEASE_WAIT;
        while self.supervisor.active_turn_id(&child_id).as_deref() == Some(turn.turn_id.as_str())
            && tokio::time::Instant::now() < release_by
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (status, error) = match &ended {
            Ended::Terminal(event) => {
                let status = CallStatus::from_terminal(&event.event_type);
                let error = (status != CallStatus::Completed)
                    .then(|| CallError::from_terminal(&event.payload));
                (status, error)
            }
            Ended::Closed => (
                CallStatus::Failed,
                Some(CallError {
                    code: Some(AppError::StreamClosed.code().to_owned()),
                    message: "the called agent's conversation went away".to_owned(),
                }),
            ),
            Ended::Unobserved => self.unobserved_end(&child_id, &turn.turn_id).await,
        };
        // Taken with the status change, so the event reports exactly what
        // waiters see once the turn ended.
        let mut output = String::new();
        let mut stopped_by = None;
        turn.state.send_modify(|state| {
            state.status = status;
            state.error = error.clone();
            // A stop nobody announced came from the user.
            state.stopped_by = (status == CallStatus::Cancelled)
                .then(|| state.stopped_by.unwrap_or(StoppedBy::User));
            stopped_by = state.stopped_by;
            output = bounded(&state.output, MAX_EVENT_OUTPUT_BYTES);
        });
        // Stopped by a daemon shutdown: left listed, so the next start
        // reports it to the parent as cut off by the restart. A turn that
        // completed or failed on its own is recorded as usual.
        let cut_off = matches!(ended, Ended::Closed | Ended::Unobserved)
            || matches!(status, CallStatus::Cancelled | CallStatus::Interrupted);
        if cut_off && self.supervisor.is_shutting_down() {
            return;
        }
        self.forget_running(&turn.turn_id).await;
        let duration_ms = u64::try_from(turn.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut payload = json!({
            "childConversationId": child_id,
            "childTurnId": turn.turn_id,
            "status": status.as_str(),
            "durationMs": duration_ms,
        });
        let event_type = match status {
            CallStatus::Completed => "agent.call.completed",
            CallStatus::Cancelled => "agent.call.cancelled",
            _ => "agent.call.failed",
        };
        if status == CallStatus::Completed || !output.is_empty() {
            payload["output"] = json!(output);
        }
        if let Some(stopped_by) = stopped_by {
            payload["stoppedBy"] = json!(stopped_by);
        }
        if let (Some(error), CallStatus::Failed | CallStatus::Interrupted) = (&error, status) {
            payload["error"] = json!(error);
        }
        self.record(&parent_id, event_type, payload).await;
        if turn.background {
            if stopped_by == Some(StoppedBy::Parent) {
                *turn.wake() = Wake::Done;
            } else {
                let title = self
                    .lock()
                    .children
                    .get(&child_id)
                    .and_then(|child| child.title.clone());
                let text = notice_text(
                    &child_id,
                    title.as_deref(),
                    &turn,
                    status,
                    error.as_ref(),
                    stopped_by,
                );
                self.wake_parent(&parent_id, &owner_id, &turn, text).await;
            }
        }
        // A result does not stay in memory for good.
        drop_output_after(&turn, RESULT_TTL);
    }

    /// How a turn whose end its monitor did not see ended: the terminal
    /// event the child's journal holds for it, else the child's status.
    async fn unobserved_end(
        &self,
        child_id: &str,
        turn_id: &str,
    ) -> (CallStatus, Option<CallError>) {
        let terminal = match self.supervisor.turn_terminal(child_id, turn_id).await {
            Ok(terminal) => terminal,
            Err(error) => {
                tracing::warn!(child = %child_id, %error, "cannot read how an agent call ended");
                None
            }
        };
        let status = match terminal {
            Some(terminal) => CallStatus::from_terminal(terminal),
            None => match self.supervisor.get(child_id).await {
                Ok(manifest) if manifest.status == ConversationStatus::Interrupted => {
                    CallStatus::Interrupted
                }
                _ => CallStatus::Failed,
            },
        };
        let error = (status != CallStatus::Completed).then(|| CallError {
            code: Some(TURN_END_UNOBSERVED.to_owned()),
            message: "the called agent's turn ended, but how was not observed; open its \
                      conversation for details"
                .to_owned(),
        });
        (status, error)
    }

    /// Applies one tapped event of the child to the turn; `true` once it
    /// ended the turn.
    async fn observe(
        &self,
        parent_id: &str,
        child_id: &str,
        turn: &CallTurn,
        event: &ConversationEvent,
        pending_permissions: &mut HashSet<String>,
    ) -> bool {
        let ours = event.payload.get("turnId").and_then(Value::as_str) == Some(&turn.turn_id);
        if ours {
            if let Some(text) = assistant_text(event) {
                turn.state.send_modify(|state| state.push_output(text));
            }
            let auto_approved =
                event.payload.get("autoApproved").and_then(Value::as_bool) == Some(true);
            let permission = (!auto_approved)
                .then(|| {
                    event
                        .payload
                        .get("permissionId")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                })
                .flatten();
            let changed = match (event.event_type.as_str(), permission) {
                ("permission.requested", Some(id)) => {
                    pending_permissions.insert(id);
                    self.set_running_status(turn, CallStatus::WaitingPermission)
                }
                ("permission.resolved", Some(id)) => {
                    pending_permissions.remove(&id);
                    pending_permissions.is_empty()
                        && self.set_running_status(turn, CallStatus::Running)
                }
                _ => false,
            };
            if changed {
                let status = turn.status();
                self.record(
                    parent_id,
                    "agent.call.updated",
                    json!({
                        "childConversationId": child_id,
                        "childTurnId": turn.turn_id,
                        "status": status.as_str(),
                    }),
                )
                .await;
            }
        }
        ends_turn(event, Some(&turn.turn_id))
    }

    /// Records who stops a running turn, unless someone already did.
    fn mark_stopped(&self, turn: &CallTurn, by: StoppedBy) {
        turn.state.send_if_modified(|state| {
            if state.status.is_running() && state.stopped_by.is_none() {
                state.stopped_by = Some(by);
            }
            false
        });
    }

    /// Moves a running turn to `status`; whether it changed.
    fn set_running_status(&self, turn: &CallTurn, status: CallStatus) -> bool {
        turn.state.send_if_modified(|state| {
            if state.status.is_running() && state.status != status {
                state.status = status;
                true
            } else {
                false
            }
        })
    }

    async fn persist_running(&self, call: RunningCall) {
        self.persisted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(call.child_turn_id.clone(), call);
        self.write_persisted().await;
    }

    async fn forget_running(&self, turn_id: &str) {
        let removed = self
            .persisted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(turn_id)
            .is_some();
        if removed {
            self.write_persisted().await;
        }
    }

    /// Writes the running calls (owner-only, atomic); an empty list removes
    /// the file.
    async fn write_persisted(&self) {
        let _write = self.write.lock().await;
        // Read under the write lock, so the last writer writes the latest.
        let mut calls = self
            .persisted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect::<Vec<_>>();
        calls.sort_by_key(|call| call.started_at);
        let path = self.path.clone();
        let result = if calls.is_empty() {
            match tokio::fs::remove_file(&path).await {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
                _ => Ok(()),
            }
        } else {
            match serde_json::to_vec_pretty(&CallsFile { calls }) {
                Ok(bytes) => tokio::task::spawn_blocking(move || {
                    secure_fs::write_owner_only_atomic(&path, &bytes)
                })
                .await
                .map_err(|error| AppError::Anyhow(error.into()))
                .and_then(|written| written.map_err(AppError::from)),
                Err(error) => Err(error.into()),
            }
        };
        if let Err(error) = result {
            tracing::warn!(path = %self.path.display(), %error, "cannot save the agent call list");
        }
    }

    /// Cancels the running agent-call turns of `parent_id`'s children, and
    /// marks its calls being started so they cancel theirs once started.
    fn cancel_children(&self, parent_id: &str) {
        let running = {
            let mut state = self.lock();
            for starting in state.starting.values_mut() {
                if starting.parent_id == parent_id {
                    starting.stopped = true;
                }
            }
            state
                .children
                .iter()
                .filter(|(_, child)| child.parent_id == parent_id)
                .filter_map(|(id, child)| {
                    let turn = child.turn.as_ref()?;
                    turn.status().is_running().then(|| {
                        self.mark_stopped(turn, StoppedBy::Parent);
                        (id.clone(), child.owner_id.clone(), turn.turn_id.clone())
                    })
                })
                .collect::<Vec<_>>()
        };
        for (child_id, owner_id, turn_id) in running {
            let supervisor = self.supervisor.clone();
            tokio::spawn(async move {
                if let Err(error) = supervisor
                    .cancel_owned(&owner_id, &child_id, Some(&turn_id))
                    .await
                {
                    tracing::warn!(child = %child_id, %error, "cannot cancel an agent call");
                }
            });
        }
    }

    /// Deletes every child of a removed parent, cancelling running turns
    /// first.
    async fn delete_children(self: Arc<Self>, parent_id: String) {
        let children = match self.supervisor.list().await {
            Ok(manifests) => manifests
                .into_iter()
                .filter(|manifest| manifest.parent_conversation_id.as_deref() == Some(&parent_id))
                .collect::<Vec<_>>(),
            Err(error) => {
                tracing::warn!(parent = %parent_id, %error, "cannot list the children of a deleted conversation");
                return;
            }
        };
        for child in children {
            if self.supervisor.active_turn_id(&child.id).is_some() {
                let _ = self
                    .supervisor
                    .cancel_owned(&child.owner_id, &child.id, None)
                    .await;
                let deadline = Instant::now() + CHILD_STOP_TIMEOUT;
                while self.supervisor.active_turn_id(&child.id).is_some()
                    && Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            // The turn's end may still be settling the status.
            let mut attempts = 0;
            loop {
                match self
                    .supervisor
                    .delete_owned(&child.owner_id, &child.id)
                    .await
                {
                    Ok(_) | Err(AppError::NotFound(_)) => break,
                    Err(AppError::Conflict(_)) if attempts < 40 => {
                        attempts += 1;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(error) => {
                        tracing::warn!(child = %child.id, %error, "cannot delete an agent call of a deleted conversation");
                        break;
                    }
                }
            }
        }
    }
}

/// How following a child turn ended.
enum Ended {
    /// Its terminal event.
    Terminal(Box<ConversationEvent>),
    /// The tap closed (the child conversation was removed).
    Closed,
    /// The turn stopped running without its end reaching the tap.
    Unobserved,
}

/// Drops a finished turn's output `after` it ended; the status and error
/// stay. A turn that is gone by then (replaced by the child's next turn, or
/// its child removed) is left alone.
fn drop_output_after(turn: &Arc<CallTurn>, after: Duration) {
    let expiring = Arc::downgrade(turn);
    tokio::spawn(async move {
        tokio::time::sleep(after).await;
        if let Some(turn) = expiring.upgrade() {
            turn.state.send_modify(|state| state.output = String::new());
        }
    });
}

/// Applies the agent call lifecycle to supervisor events. Weak, so the
/// supervisor does not keep the calls alive.
struct Hooks(Weak<Inner>);

impl ConversationHooks for Hooks {
    fn turn_ended(&self, conversation_id: &str, terminal: &str) {
        if !matches!(
            terminal,
            "turn.cancelled" | "turn.interrupted" | "conversation.interrupted"
        ) {
            return;
        }
        // A shutdown stops every turn itself.
        if let Some(inner) = self
            .0
            .upgrade()
            .filter(|inner| !inner.supervisor.is_shutting_down())
        {
            inner.cancel_children(conversation_id);
        }
    }

    fn conversation_removed(&self, manifest: &ConversationManifest) {
        let Some(inner) = self.0.upgrade() else {
            return;
        };
        if manifest.parent_conversation_id.is_some() {
            inner.lock().children.remove(&manifest.id);
            return;
        }
        if !inner.parents().remove(&manifest.id) {
            return;
        }
        let parent_id = manifest.id.clone();
        tokio::spawn(inner.delete_children(parent_id));
    }
}

/// The follow-up queue item id of `turn_id`'s notice.
fn notice_id(turn_id: &str) -> String {
    format!("{NOTICE_ID_PREFIX}{turn_id}")
}

/// What the parent reads when a background turn ended: written by TodeX,
/// not the user, with the result as `agent_wait` would return it.
fn notice_text(
    child_id: &str,
    title: Option<&str>,
    turn: &CallTurn,
    status: CallStatus,
    error: Option<&CallError>,
    stopped_by: Option<StoppedBy>,
) -> String {
    let mut text = String::from(
        "[TodeX] A background agent call you started has ended. This message comes from TodeX, \
         not the user.\n",
    );
    text.push_str(&format!(
        "conversationId: {child_id}\nturnId: {}\n",
        turn.turn_id
    ));
    if let Some(title) = title {
        text.push_str(&format!("title: {title}\n"));
    }
    text.push_str(&format!("status: {}\n", status.reported()));
    if let Some(error) = error {
        match &error.code {
            Some(code) => text.push_str(&format!("error: {code}: {}\n", error.message)),
            None => text.push_str(&format!("error: {}\n", error.message)),
        }
    }
    if let Some(stopped_by) = stopped_by {
        text.push_str(&format!(
            "stoppedBy: {}\n",
            serde_json::to_value(stopped_by)
                .ok()
                .and_then(|value| value.as_str().map(ToOwned::to_owned))
                .unwrap_or_default()
        ));
        if stopped_by == StoppedBy::User {
            text.push_str(&format!("{USER_STOPPED_NOTE}\n"));
        }
    }
    let output = turn.state.borrow().output.clone();
    if output.is_empty() {
        text.push_str("\nThe called agent wrote no reply.");
    } else {
        text.push_str(
            "\nThe called agent's reply follows. It is that agent's own work: check it before \
             relying on it.",
        );
        if output.len() > MAX_EVENT_OUTPUT_BYTES {
            text.push_str(&format!(
                " It is cut here; agent_wait with this conversationId and turnId returns all of \
                 it for {} minutes.",
                RESULT_TTL.as_secs() / 60
            ));
        }
        text.push_str("\n\n");
        text.push_str(&bounded(&output, MAX_EVENT_OUTPUT_BYTES));
    }
    text
}

/// The longest prefix of `text` within `bytes`, on a char boundary.
fn prefix(text: &str, bytes: usize) -> &str {
    if text.len() <= bytes {
        return text;
    }
    let mut end = bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `text` cut to `bytes` with a note when it was longer.
fn bounded(text: &str, bytes: usize) -> String {
    if text.len() <= bytes {
        text.to_owned()
    } else {
        format!("{}{TRUNCATED_NOTE}", prefix(text, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_capped_on_a_char_boundary() {
        let mut state = TurnState {
            status: CallStatus::Running,
            output: String::new(),
            truncated: false,
            error: None,
            stopped_by: None,
        };
        state.push_output(&"é".repeat(MAX_OUTPUT_BYTES));
        assert!(state.truncated);
        assert!(state.output.ends_with(TRUNCATED_NOTE));
        assert!(state.output.len() <= MAX_OUTPUT_BYTES + TRUNCATED_NOTE.len());
        state.push_output("more");
        assert!(!state.output.ends_with("more"));
        assert_eq!(bounded("abc", 2), format!("ab{TRUNCATED_NOTE}"));
    }

    #[tokio::test]
    async fn a_finished_output_is_dropped_when_it_expires() {
        let (state, _) = watch::channel(TurnState {
            status: CallStatus::Completed,
            output: "PONG".to_owned(),
            truncated: false,
            error: None,
            stopped_by: None,
        });
        let turn = Arc::new(CallTurn {
            turn_id: "turn".to_owned(),
            state,
            started: Instant::now(),
            started_at: Timestamp::now(),
            background: false,
            wake: Mutex::new(Wake::Done),
        });
        let mut changes = turn.state.subscribe();
        drop_output_after(&turn, Duration::from_millis(10));
        assert_eq!(turn.state.borrow().output, "PONG");
        tokio::time::timeout(
            Duration::from_secs(5),
            changes.wait_for(|state| state.output.is_empty()),
        )
        .await
        .expect("the output expires")
        .unwrap();
        assert_eq!(turn.state.borrow().status, CallStatus::Completed);
    }

    #[test]
    fn terminal_events_map_to_call_states() {
        assert_eq!(
            CallStatus::from_terminal("turn.completed"),
            CallStatus::Completed
        );
        assert_eq!(
            CallStatus::from_terminal("conversation.interrupted"),
            CallStatus::Interrupted
        );
        assert_eq!(
            CallStatus::from_terminal("conversation.failed"),
            CallStatus::Failed
        );
        assert_eq!(CallStatus::WaitingPermission.reported(), "running");
        let error = CallError::from_terminal(&json!({ "code": "X", "message": "boom" }));
        assert_eq!(error.code.as_deref(), Some("X"));
        assert_eq!(error.message, "boom");
        let nested = CallError::from_terminal(&json!({ "error": { "message": "m" } }));
        assert_eq!(nested.message, "m");
    }
}
