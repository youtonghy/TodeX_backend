//! Runs kanban task schedules: at the task's wall-clock time (backend local
//! time zone) it starts a new conversation for the task or sends to one of
//! its conversations, without any client connected.
//!
//! A run claims the schedule (`running`) before touching a conversation and
//! records the outcome on the task, which clients pick up through the
//! regular kanban sync. The prompt is added under the stable item id
//! `kanban-<scheduleId>`, so a run repeated after a crash returns the turn
//! the first attempt started instead of sending twice.

use std::{path::PathBuf, sync::Arc, time::Duration};

use jiff::{tz::TimeZone, SignedDuration, Timestamp};
use serde::Serialize;
use tokio::task::JoinHandle;

use crate::{
    app_state::AppState,
    config::Config,
    conversation::ProviderKind,
    error::AppError,
    kanban_store::{
        DueKanbanSchedule, KanbanScheduleAction, KanbanScheduleStatus, KanbanTaskRecord,
        KanbanTaskSchedule, KanbanTaskStore,
    },
    provider::{ConversationPrompt, ConversationSupervisor, FollowUpAddOutcome},
    workspace_store::WorkspaceStore,
};

/// Narrow dependency slice for the kanban scheduler instead of coupling its
/// internal logic to the full `AppState`.
#[derive(Clone)]
pub(crate) struct KanbanSchedulerDeps {
    pub(crate) config: Arc<Config>,
    pub(crate) kanban_tasks: KanbanTaskStore,
    pub(crate) workspaces: WorkspaceStore,
    pub(crate) conversations: ConversationSupervisor,
}

impl From<&AppState> for KanbanSchedulerDeps {
    fn from(state: &AppState) -> Self {
        Self {
            config: Arc::clone(&state.config),
            kanban_tasks: state.kanban_tasks.clone(),
            workspaces: state.workspaces.clone(),
            conversations: state.conversations.clone(),
        }
    }
}

/// The longest wait between looks for due schedules; the scheduler wakes
/// earlier when a schedule falls due sooner. Re-reading the wall clock on
/// every pass keeps runs on time across machine sleep, which pauses
/// monotonic timers, and picks up schedules clients added meanwhile.
const TICK: Duration = Duration::from_secs(15);
/// A schedule the backend was not running for is skipped once it is this
/// late rather than started long after the time the user picked.
const MISSED_AFTER: SignedDuration = SignedDuration::from_hours(24);
const TITLE_LIMIT: usize = 80;

/// The backend's local time zone, the zone `KanbanTaskSchedule::at` is in.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackendTimeZone {
    /// IANA name such as `Asia/Shanghai`, when the platform reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Current offset from UTC.
    pub offset_minutes: i32,
}

pub fn backend_time_zone() -> BackendTimeZone {
    BackendTimeZone {
        name: iana_time_zone::get_timezone().ok(),
        offset_minutes: Timestamp::now()
            .to_zoned(TimeZone::system())
            .offset()
            .seconds()
            / 60,
    }
}

pub fn spawn(state: AppState) -> JoinHandle<()> {
    let deps = KanbanSchedulerDeps::from(&state);
    tokio::spawn(async move {
        recover_interrupted(&deps).await;
        loop {
            let now = Timestamp::now();
            run_due_with(&deps, now).await;
            let upcoming = deps
                .kanban_tasks
                .due_schedules(now + SignedDuration::try_from(TICK).unwrap_or_default())
                .await
                .into_iter()
                .map(|due| due.due_at);
            tokio::time::sleep(next_wait(upcoming, now, Timestamp::now())).await;
        }
    })
}

/// How long to sleep after a pass at `checked_at`: until the earliest
/// schedule that was not yet due then, at most `TICK`. Schedules due at the
/// pass were already attempted and wait for the next regular pass.
fn next_wait(
    due_ats: impl IntoIterator<Item = Timestamp>,
    checked_at: Timestamp,
    now: Timestamp,
) -> Duration {
    due_ats
        .into_iter()
        .filter(|due_at| *due_at > checked_at)
        .min()
        .map_or(TICK, |due_at| {
            Duration::try_from(due_at.duration_since(now))
                .unwrap_or(Duration::ZERO)
                .min(TICK)
        })
}

/// Finishes runs a previous process claimed. One that already recorded its
/// conversation is repeated (idempotent through the item id); one that may
/// or may not have created its conversation is failed instead of risking a
/// duplicate.
async fn recover_interrupted(deps: &KanbanSchedulerDeps) {
    for (tenant_id, task_id, schedule_id) in deps.kanban_tasks.running_schedules().await {
        let task = deps
            .kanban_tasks
            .snapshot_owned(&tenant_id)
            .await
            .tasks
            .into_iter()
            .find(|task| task.id == task_id);
        let Some((task, schedule)) = task.and_then(|task| {
            let schedule = task.schedule.clone()?;
            Some((task, schedule))
        }) else {
            continue;
        };
        if schedule.action == KanbanScheduleAction::Start
            && schedule.result_conversation_id.is_none()
        {
            finish(
                deps,
                &tenant_id,
                &task_id,
                &schedule_id,
                Err("interrupted by a backend restart".to_owned()),
            )
            .await;
            continue;
        }
        let outcome = execute(deps, &tenant_id, &task, &schedule).await;
        finish(deps, &tenant_id, &task_id, &schedule_id, outcome).await;
    }
}

#[cfg(test)]
pub(crate) async fn run_due(state: &AppState, now: Timestamp) {
    let deps = KanbanSchedulerDeps::from(state);
    run_due_with(&deps, now).await;
}

pub(crate) async fn run_due_with(deps: &KanbanSchedulerDeps, now: Timestamp) {
    for due in deps.kanban_tasks.due_schedules(now).await {
        if deps.conversations.is_shutting_down() {
            return;
        }
        run_one(deps, &due, now).await;
    }
}

async fn run_one(deps: &KanbanSchedulerDeps, due: &DueKanbanSchedule, now: Timestamp) {
    let missed = now.duration_since(due.due_at) > MISSED_AFTER;
    let fired_at = now.as_millisecond().max(0) as u64;
    let claimed = deps
        .kanban_tasks
        .update_schedule(&due.tenant_id, &due.task_id, &due.schedule_id, |task| {
            let Some(schedule) = task.schedule.as_mut() else {
                return false;
            };
            if schedule.status != KanbanScheduleStatus::Pending {
                return false;
            }
            schedule.fired_at = Some(fired_at);
            if missed {
                schedule.status = KanbanScheduleStatus::Failed;
                schedule.error =
                    Some("missed: the backend was not running at the scheduled time".to_owned());
            } else {
                schedule.status = KanbanScheduleStatus::Running;
            }
            true
        })
        .await;
    let task = match claimed {
        Ok(Some(task)) => task,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(task = %due.task_id, error = %error, "failed to claim kanban schedule");
            return;
        }
    };
    let Some(schedule) = task.schedule.clone() else {
        return;
    };
    if schedule.status != KanbanScheduleStatus::Running {
        if missed {
            tracing::info!(task = %due.task_id, "kanban schedule missed");
        }
        return;
    }
    let outcome = execute(deps, &due.tenant_id, &task, &schedule).await;
    finish(
        deps,
        &due.tenant_id,
        &due.task_id,
        &due.schedule_id,
        outcome,
    )
    .await;
}

struct RunOutcome {
    conversation_id: String,
    turn_id: Option<String>,
}

async fn execute(
    deps: &KanbanSchedulerDeps,
    tenant_id: &str,
    task: &KanbanTaskRecord,
    schedule: &KanbanTaskSchedule,
) -> Result<RunOutcome, String> {
    let conversation_id = match (schedule.action, &schedule.result_conversation_id) {
        (KanbanScheduleAction::Send, _) => schedule
            .conversation_id
            .clone()
            .ok_or_else(|| "send needs a conversation".to_owned())?,
        (KanbanScheduleAction::Start, Some(id)) => id.clone(),
        (KanbanScheduleAction::Start, None) => {
            let id = start_conversation(deps, tenant_id, task, schedule)
                .await
                .map_err(|error| error.to_string())?;
            // Recorded before the prompt so a restart repeats the send into
            // this conversation instead of creating another.
            let recorded = deps
                .kanban_tasks
                .update_schedule(tenant_id, &task.id, &schedule.id, |task| {
                    let Some(schedule) = task.schedule.as_mut() else {
                        return false;
                    };
                    schedule.result_conversation_id = Some(id.clone());
                    add_conversation(task, &id);
                    true
                })
                .await;
            if let Err(error) = recorded {
                tracing::warn!(task = %task.id, error = %error, "failed to record scheduled conversation");
            }
            id
        }
    };
    // A schedule is a record on disk that outlives the client session; a
    // private conversation must not be driven by one.
    let manifest = deps
        .conversations
        .get_owned(tenant_id, &conversation_id)
        .await
        .map_err(|error| error.to_string())?;
    crate::provider::refuse_private(&manifest, "used by kanban schedules")
        .map_err(|error| error.to_string())?;
    let prompt = ConversationPrompt {
        permission_mode: schedule.permission_mode.clone(),
        work_mode: schedule.work_mode.clone(),
        client_request_id: None,
        text: schedule.text.clone(),
        model: schedule.model.clone(),
        reasoning_effort: schedule.reasoning_effort.clone(),
        skills: Vec::new(),
        content: Vec::new(),
        permission_profile: None,
        sandbox_mode: None,
        approval_policy: None,
        after_plan: None,
        replan: None,
    };
    let outcome = deps
        .conversations
        .queue_add_owned(
            tenant_id,
            &conversation_id,
            &format!("kanban-{}", schedule.id),
            prompt,
            false,
            false,
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok(RunOutcome {
        conversation_id,
        turn_id: match outcome {
            FollowUpAddOutcome::Started(turn_id) => Some(turn_id),
            FollowUpAddOutcome::Queued => None,
        },
    })
}

async fn start_conversation(
    deps: &KanbanSchedulerDeps,
    tenant_id: &str,
    task: &KanbanTaskRecord,
    schedule: &KanbanTaskSchedule,
) -> Result<String, AppError> {
    let workspace = deps
        .workspaces
        .get_owned(tenant_id, &task.workspace_id)
        .await?;
    let provider = schedule
        .provider
        .as_deref()
        .unwrap_or(&deps.config.agent.default_agent)
        .parse::<ProviderKind>()
        .map_err(AppError::InvalidRequest)?;
    let title = task.title.chars().take(TITLE_LIMIT).collect::<String>();
    let manifest = deps
        .conversations
        .create_owned(
            tenant_id,
            provider,
            PathBuf::from(workspace.path),
            Some(title),
            schedule.provider_profile.clone(),
        )
        .await?;
    Ok(manifest.id)
}

async fn finish(
    deps: &KanbanSchedulerDeps,
    tenant_id: &str,
    task_id: &str,
    schedule_id: &str,
    outcome: Result<RunOutcome, String>,
) {
    if let Err(error) = &outcome {
        tracing::warn!(task = %task_id, error = %error, "kanban schedule failed");
    }
    let result = deps
        .kanban_tasks
        .update_schedule(tenant_id, task_id, schedule_id, |task| {
            let Some(schedule) = task.schedule.as_mut() else {
                return false;
            };
            match outcome {
                Ok(run) => {
                    schedule.status = KanbanScheduleStatus::Done;
                    schedule.result_conversation_id = Some(run.conversation_id.clone());
                    schedule.turn_id = run.turn_id;
                    schedule.error = None;
                    add_conversation(task, &run.conversation_id);
                }
                Err(error) => {
                    schedule.status = KanbanScheduleStatus::Failed;
                    schedule.error = Some(error.chars().take(500).collect());
                }
            }
            true
        })
        .await;
    if let Err(error) = result {
        tracing::warn!(task = %task_id, error = %error, "failed to record kanban schedule outcome");
    }
}

fn add_conversation(task: &mut KanbanTaskRecord, conversation_id: &str) {
    let ids = task
        .conversation_ids
        .get_or_insert_with(|| task.conversation_id.iter().cloned().collect());
    if !ids.iter().any(|id| id == conversation_id) {
        ids.push(conversation_id.to_owned());
        crate::kanban_store::cap_conversation_ids(ids);
    }
    task.conversation_id = ids.first().cloned();
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{collections::BTreeMap, fs, path::Path};

    use super::*;

    /// What a schedule run does to its task's conversation list.
    pub(crate) fn link(task: &mut KanbanTaskRecord, conversation_id: &str) {
        add_conversation(task, conversation_id);
    }

    #[test]
    fn scheduler_sleeps_until_the_next_schedule_at_most_a_tick() {
        let checked = Timestamp::now();
        let seconds = SignedDuration::from_secs;
        assert_eq!(next_wait([], checked, checked), TICK);
        // Due at or before the pass: attempted already, not a reason to spin.
        assert_eq!(
            next_wait([checked, checked - seconds(5)], checked, checked),
            TICK
        );
        assert_eq!(
            next_wait(
                [checked + seconds(9), checked + seconds(3)],
                checked,
                checked
            ),
            Duration::from_secs(3)
        );
        assert_eq!(next_wait([checked + seconds(60)], checked, checked), TICK);
        // The pass itself took longer than the wait.
        assert_eq!(
            next_wait([checked + seconds(1)], checked, checked + seconds(2)),
            Duration::ZERO
        );
    }
    use crate::{
        config::{AgentConfig, Config, PairingEncryption, SecurityConfig},
        kanban_store::KANBAN_SCHEDULE_TIME_FORMAT,
    };

    fn config(root: &Path) -> Config {
        let workspace_root = root.join("workspaces");
        fs::create_dir_all(workspace_root.join("project")).unwrap();
        Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            pairing_encryption: PairingEncryption::None,
            data_dir: root.join("data"),
            workspace_roots: vec![workspace_root],
            history_retention_days: None,
            history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            keep_awake: false,
            agent: AgentConfig {
                default_agent: "codex".to_owned(),
                codex_bin: "codex".to_owned(),
                claude_bin: "claude".to_owned(),
                pi_bin: "pi".to_owned(),
                grok_bin: "grok".to_owned(),
                grok_auth_method: None,
                grok_env_allowlist: Vec::new(),
                devin_bin: "devin".to_owned(),
                devin_auth_method: None,
                devin_api_key_env: None,
                devin_env_allowlist: Vec::new(),
                opencode_bin: "opencode".to_owned(),
                opencode_env_allowlist: Vec::new(),
                dsh_bin: "dsh".to_owned(),
                dsh_env_allowlist: Vec::new(),
                omp_bin: "omp".to_owned(),
                omp_env_allowlist: Vec::new(),
                antigravity_bin: "agy".to_owned(),
                antigravity_env_allowlist: Vec::new(),
                acp_profiles: BTreeMap::new(),
                ssh_bin: "ssh".to_owned(),
                provider_idle_timeout_minutes: 0,
                provider_keepalive_seconds: 300,
                provider_prewarm: true,
                legacy_codex_gateway: false,
            },
            security: SecurityConfig {
                enable_auth: true,
                enable_tls: false,
                ..Default::default()
            },
            api: Default::default(),
            deployment: Default::default(),
            ipc: Default::default(),
            update: Default::default(),
            checkpoints: Default::default(),
        }
    }

    fn scheduled_task(id: &str, action: KanbanScheduleAction, at: Timestamp) -> KanbanTaskRecord {
        KanbanTaskRecord {
            id: id.to_owned(),
            tenant_id: String::new(),
            workspace_id: "ws_missing".to_owned(),
            title: "task".to_owned(),
            description: None,
            due_date: None,
            start_date: None,
            status: "planned".to_owned(),
            conversation_id: None,
            conversation_ids: None,
            sort_order: None,
            parent_id: None,
            priority: None,
            schedule: Some(KanbanTaskSchedule {
                id: format!("{id}-schedule"),
                at: at
                    .to_zoned(TimeZone::system())
                    .strftime(KANBAN_SCHEDULE_TIME_FORMAT)
                    .to_string(),
                action,
                conversation_id: (action == KanbanScheduleAction::Send)
                    .then(|| "conv_missing".to_owned()),
                text: "go".to_owned(),
                provider: None,
                provider_profile: None,
                model: None,
                reasoning_effort: None,
                permission_mode: None,
                work_mode: None,
                status: KanbanScheduleStatus::Pending,
                fired_at: None,
                result_conversation_id: None,
                turn_id: None,
                error: None,
            }),
            created_at: 1,
            updated_at: 1,
            deleted_at: None,
        }
    }

    #[tokio::test]
    async fn due_schedules_run_once_and_record_failures() {
        let root =
            std::env::temp_dir().join(format!("todex-kanban-scheduler-{}", uuid::Uuid::new_v4()));
        let state = AppState::new_for_tests(config(&root)).await.unwrap();
        let now = Timestamp::now();
        state
            .kanban_tasks
            .merge_owned(
                "local",
                vec![
                    scheduled_task(
                        "start",
                        KanbanScheduleAction::Start,
                        now - SignedDuration::from_mins(1),
                    ),
                    scheduled_task(
                        "send",
                        KanbanScheduleAction::Send,
                        now - SignedDuration::from_mins(1),
                    ),
                    scheduled_task(
                        "missed",
                        KanbanScheduleAction::Start,
                        now - SignedDuration::from_hours(25),
                    ),
                    scheduled_task(
                        "later",
                        KanbanScheduleAction::Start,
                        now + SignedDuration::from_hours(1),
                    ),
                ],
            )
            .await
            .unwrap();

        run_due(&state, now).await;
        let tasks = state.kanban_tasks.snapshot_owned("local").await.tasks;
        let schedule = |id: &str| {
            tasks
                .iter()
                .find(|task| task.id == id)
                .and_then(|task| task.schedule.clone())
                .unwrap()
        };
        for id in ["start", "send", "missed"] {
            let run = schedule(id);
            assert_eq!(run.status, KanbanScheduleStatus::Failed, "{id}");
            assert!(run.fired_at.is_some(), "{id}");
            assert!(run.error.is_some(), "{id}");
        }
        assert!(schedule("missed").error.unwrap().starts_with("missed"));
        assert_eq!(schedule("later").status, KanbanScheduleStatus::Pending);
        assert!(state.kanban_tasks.due_schedules(now).await.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn backend_time_zone_reports_an_offset() {
        let zone = backend_time_zone();
        assert!(zone.offset_minutes.abs() <= 14 * 60);
    }
}
