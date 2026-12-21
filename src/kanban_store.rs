use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use jiff::{
    civil::DateTime,
    tz::{AmbiguousOffset, TimeZone},
    SignedDuration, Timestamp,
};
use serde::{Deserialize, Serialize};

use crate::{error::AppError, secure_fs::AtomicJsonSnapshot};

const KANBAN_TASKS_FILE: &str = "kanban_tasks.json";
const KANBAN_TASK_TITLE_LIMIT: usize = 200;
const KANBAN_TASK_DESCRIPTION_LIMIT: usize = 2000;
const KANBAN_TASK_LIMIT_PER_TENANT: usize = 500;
const KANBAN_TOMBSTONE_RETENTION_MILLIS: u64 = 30 * 24 * 60 * 60 * 1000;
const KANBAN_CONVERSATION_LIMIT: usize = 100;
const KANBAN_ID_LIMIT: usize = 128;
const KANBAN_SCHEDULE_TEXT_LIMIT: usize = 20_000;
const KANBAN_SCHEDULE_FIELD_LIMIT: usize = 200;
const KANBAN_SCHEDULE_ERROR_LIMIT: usize = 500;
/// `KanbanTaskSchedule::at` layout.
pub const KANBAN_SCHEDULE_TIME_FORMAT: &str = "%Y-%m-%dT%H:%M";

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KanbanTaskSnapshot {
    pub tasks: Vec<KanbanTaskRecord>,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KanbanTaskRecord {
    pub id: String,
    #[serde(default)]
    pub tenant_id: String,
    pub workspace_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_date: Option<String>,
    /// First day of the task's date range (`YYYY-MM-DD`), ending on
    /// `dueDate`. Absent means a client predating it, which keeps the stored
    /// value; an explicit `""` clears it. Dropped when there is no `dueDate`
    /// or it does not fall before it, so an older client moving the due date
    /// cannot leave an inverted range behind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_date: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    /// Conversations started for the task, in display order; `conversationId`
    /// mirrors the first one for clients that only know the single field.
    /// Absent (not empty) from such clients, which then keep the stored list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_ids: Option<Vec<String>>,
    /// Manual order within the workspace status group; opaque to the backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_order: Option<serde_json::Number>,
    /// Parent task row (same tenant) when this row is a subtask. The backend
    /// stores it as-is: no cascade and no existence check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// One of [`VALID_PRIORITIES`]; `"none"` is kept so a client can clear a
    /// priority explicitly, while an absent field means a client predating it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    /// Timed start/send run by the backend scheduler (`kanban_scheduler`).
    /// Clients cancel it through `status` rather than dropping the field, so
    /// an absent schedule always means a client that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<KanbanTaskSchedule>,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum KanbanScheduleAction {
    /// Start a new conversation for the task and send `text` as its prompt.
    Start,
    /// Send `text` to the task's existing `conversationId`, queued behind a
    /// running turn.
    Send,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum KanbanScheduleStatus {
    Pending,
    /// Claimed by the scheduler; only the backend sets it.
    Running,
    Done,
    Failed,
    Cancelled,
}

impl KanbanScheduleStatus {
    /// States only the scheduler produces; a client write never replaces them.
    fn backend_owned(self) -> bool {
        matches!(self, Self::Running | Self::Done | Self::Failed)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KanbanTaskSchedule {
    /// Client-chosen id; also the idempotency key of the prompt it sends.
    pub id: String,
    /// Wall-clock time in the backend's local time zone, `YYYY-MM-DDTHH:MM`.
    pub at: String,
    pub action: KanbanScheduleAction,
    /// Backend conversation id the `send` action targets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_mode: Option<String>,
    pub status: KanbanScheduleStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fired_at: Option<u64>,
    /// Conversation the run started or sent to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_conversation_id: Option<String>,
    /// Turn the prompt started; absent when it was queued behind a running one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A pending schedule whose time has come, as reported by
/// [`KanbanTaskStore::due_schedules`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueKanbanSchedule {
    pub tenant_id: String,
    pub task_id: String,
    pub schedule_id: String,
    pub due_at: Timestamp,
}

#[derive(Clone)]
pub struct KanbanTaskStore {
    snapshot: AtomicJsonSnapshot<KanbanTaskSnapshot>,
}

impl KanbanTaskStore {
    pub async fn new(data_dir: PathBuf) -> Result<Self, AppError> {
        tokio::fs::create_dir_all(&data_dir).await?;
        let path = data_dir.join(KANBAN_TASKS_FILE);
        let snapshot = load_snapshot(&path).await?;
        Ok(Self {
            snapshot: AtomicJsonSnapshot::new(path, snapshot),
        })
    }

    fn filter_owned(snapshot: &KanbanTaskSnapshot, owner_id: &str) -> KanbanTaskSnapshot {
        KanbanTaskSnapshot {
            tasks: snapshot
                .tasks
                .iter()
                .filter(|task| task.tenant_id == owner_id)
                .cloned()
                .collect(),
            updated_at: snapshot.updated_at,
        }
    }

    /// Returns the tenant's records including tombstones: deletion only
    /// propagates to other devices when `deletedAt` survives the round trip.
    pub async fn snapshot_owned(&self, owner_id: &str) -> KanbanTaskSnapshot {
        let snapshot = self.snapshot.load();
        Self::filter_owned(&snapshot, owner_id)
    }

    /// Upserts records by (tenant, id), keeping the write with the newest
    /// `updatedAt`; ties resolve to the incoming record so concurrent editors
    /// converge. `tenant_id` from the client is always replaced by the
    /// authenticated owner.
    pub async fn merge_owned(
        &self,
        owner_id: &str,
        tasks: Vec<KanbanTaskRecord>,
    ) -> Result<KanbanTaskSnapshot, AppError> {
        let incoming = normalize_tasks(tasks, owner_id)?;
        let now = now_millis();
        let committed = self
            .snapshot
            .update(|current| {
                let mut by_id = current
                    .tasks
                    .iter()
                    .cloned()
                    .map(|task| ((task.tenant_id.clone(), task.id.clone()), task))
                    .collect::<HashMap<_, _>>();
                for task in incoming {
                    let key = (task.tenant_id.clone(), task.id.clone());
                    match by_id.get(&key) {
                        Some(existing) if existing.updated_at > task.updated_at => {}
                        Some(existing) => {
                            let mut merged = merge_incoming(existing, task);
                            settle_start_date(&mut merged);
                            by_id.insert(key, merged);
                        }
                        None => {
                            let mut task = task;
                            settle_start_date(&mut task);
                            by_id.insert(key, task);
                        }
                    }
                }
                let mut tasks = by_id.into_values().collect::<Vec<_>>();
                tasks.sort_by(|left, right| {
                    left.created_at
                        .cmp(&right.created_at)
                        .then_with(|| left.id.cmp(&right.id))
                });
                prune_tombstones(&mut tasks, now);
                enforce_task_limit(&tasks, owner_id)?;
                Ok(Some((
                    KanbanTaskSnapshot {
                        tasks,
                        updated_at: now,
                    },
                    (),
                )))
            })
            .await?
            .expect("merge always produces a snapshot")
            .0;
        Ok(Self::filter_owned(&committed, owner_id))
    }

    /// Pending schedules of live tasks whose time is at or before `now`.
    pub async fn due_schedules(&self, now: Timestamp) -> Vec<DueKanbanSchedule> {
        let snapshot = self.snapshot.load();
        snapshot
            .tasks
            .iter()
            .filter(|task| task.deleted_at.is_none())
            .filter_map(|task| {
                let schedule = task.schedule.as_ref()?;
                if schedule.status != KanbanScheduleStatus::Pending {
                    return None;
                }
                let due_at = schedule_instant(&schedule.at)?;
                (due_at <= now).then(|| DueKanbanSchedule {
                    tenant_id: task.tenant_id.clone(),
                    task_id: task.id.clone(),
                    schedule_id: schedule.id.clone(),
                    due_at,
                })
            })
            .collect()
    }

    /// Schedules a previous process claimed but never finished.
    pub async fn running_schedules(&self) -> Vec<(String, String, String)> {
        let snapshot = self.snapshot.load();
        snapshot
            .tasks
            .iter()
            .filter(|task| task.deleted_at.is_none())
            .filter_map(|task| {
                let schedule = task.schedule.as_ref()?;
                (schedule.status == KanbanScheduleStatus::Running)
                    .then(|| (task.tenant_id.clone(), task.id.clone(), schedule.id.clone()))
            })
            .collect()
    }

    /// Applies a scheduler-side change to the task carrying schedule
    /// `schedule_id` and persists it when `update` reports a change. The
    /// write gets an `updatedAt` newer than any copy a client could hold, so
    /// it wins the next merge. Returns the updated task, or `None` when the
    /// task is gone or carries another schedule by now.
    pub async fn update_schedule<F>(
        &self,
        tenant_id: &str,
        task_id: &str,
        schedule_id: &str,
        update: F,
    ) -> Result<Option<KanbanTaskRecord>, AppError>
    where
        F: FnOnce(&mut KanbanTaskRecord) -> bool,
    {
        let mut unchanged_task = None;
        let updated = self
            .snapshot
            .update(|current| {
                let Some(index) = current.tasks.iter().position(|task| {
                    task.tenant_id == tenant_id
                        && task.id == task_id
                        && task.deleted_at.is_none()
                        && task
                            .schedule
                            .as_ref()
                            .is_some_and(|schedule| schedule.id == schedule_id)
                }) else {
                    return Ok(None);
                };
                let mut task = current.tasks[index].clone();
                if !update(&mut task) {
                    unchanged_task = Some(task);
                    return Ok(None);
                }
                // The loader validates every record; write nothing it would reject.
                let mut task = normalize_tasks(vec![task], "")?
                    .pop()
                    .expect("one task in, one task out");
                let now = now_millis();
                task.updated_at = now.max(task.updated_at + 1);
                let mut next = current.clone();
                next.tasks[index] = task.clone();
                next.updated_at = now;
                Ok(Some((next, task)))
            })
            .await?;
        Ok(updated.map(|(_, task)| task).or(unchanged_task))
    }
}

/// The instant `at` (backend local wall time) names. A time skipped by a DST
/// jump runs an hour later; an ambiguous one at its first occurrence.
pub fn schedule_instant(at: &str) -> Option<Timestamp> {
    let naive = DateTime::strptime(KANBAN_SCHEDULE_TIME_FORMAT, at).ok()?;
    schedule_in_zone(naive, &TimeZone::system())
}

fn schedule_in_zone(at: DateTime, zone: &TimeZone) -> Option<Timestamp> {
    let local = zone.to_ambiguous_timestamp(at);
    if matches!(local.offset(), AmbiguousOffset::Gap { .. }) {
        let shifted = at.checked_add(SignedDuration::from_hours(1)).ok()?;
        let local = zone.to_ambiguous_timestamp(shifted);
        if matches!(local.offset(), AmbiguousOffset::Gap { .. }) {
            return None;
        }
        return local.earlier().ok();
    }
    local.earlier().ok()
}

/// Keeps a task's conversation list within [`KANBAN_CONVERSATION_LIMIT`]
/// by dropping the oldest links after the first (the task's main
/// conversation, `conversationId`), so a task the scheduler keeps running
/// stays valid instead of becoming a record the loader rejects. The
/// conversations themselves are untouched. Returns how many were dropped.
pub(crate) fn cap_conversation_ids(ids: &mut Vec<String>) -> usize {
    let excess = ids.len().saturating_sub(KANBAN_CONVERSATION_LIMIT);
    if excess > 0 {
        ids.drain(1..1 + excess);
    }
    excess
}

/// Merges a client write that won on `updatedAt` into the stored record.
/// Fields an older client does not know (absent conversation list, sort
/// order, parent, priority, start date, schedule) keep their stored value, and scheduler-owned schedule
/// state is never rolled back by a client copy made before the run.
fn merge_incoming(existing: &KanbanTaskRecord, mut task: KanbanTaskRecord) -> KanbanTaskRecord {
    if task.conversation_ids.is_none() {
        if let Some(stored) = &existing.conversation_ids {
            let mut ids = stored.clone();
            if let Some(id) = &task.conversation_id {
                if !ids.contains(id) {
                    ids.insert(0, id.clone());
                }
            }
            task.conversation_ids = Some(ids);
        }
    }
    if task.sort_order.is_none() {
        task.sort_order = existing.sort_order.clone();
    }
    if task.parent_id.is_none() {
        task.parent_id = existing.parent_id.clone();
    }
    if task.priority.is_none() {
        task.priority = existing.priority.clone();
    }
    if task.start_date.is_none() {
        task.start_date = existing.start_date.clone();
    }
    match (&existing.schedule, &task.schedule) {
        (Some(stored), None) => task.schedule = Some(stored.clone()),
        (Some(stored), Some(incoming))
            if stored.status.backend_owned()
                && (incoming.id == stored.id || stored.status == KanbanScheduleStatus::Running) =>
        {
            // The client never saw the run: keep its result, including the
            // conversation the run started.
            if incoming.id == stored.id && !incoming.status.backend_owned() {
                if let Some(id) = &stored.result_conversation_id {
                    let ids = task.conversation_ids.get_or_insert_with(Vec::new);
                    if !ids.contains(id) {
                        ids.push(id.clone());
                    }
                }
            }
            task.schedule = Some(stored.clone());
        }
        _ => {}
    }
    // Either addition above can take a full list past the limit.
    if let Some(ids) = &mut task.conversation_ids {
        cap_conversation_ids(ids);
        task.conversation_id = ids.first().cloned();
    }
    task
}

async fn load_snapshot(path: &Path) -> Result<KanbanTaskSnapshot, AppError> {
    let text = match tokio::fs::read_to_string(path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(KanbanTaskSnapshot::default());
        }
        Err(error) => return Err(error.into()),
    };

    if text.trim().is_empty() {
        return Ok(KanbanTaskSnapshot::default());
    }

    let mut snapshot: KanbanTaskSnapshot = serde_json::from_str(&text)?;
    let now = now_millis();
    let mut tasks = Vec::with_capacity(snapshot.tasks.len());
    for mut task in snapshot.tasks.drain(..) {
        // An older daemon's scheduler could link more conversations than the
        // limit; keep the task and drop its oldest extra links.
        if let Some(ids) = &mut task.conversation_ids {
            let mut seen = std::collections::HashSet::new();
            ids.retain(|id| seen.insert(id.trim().to_owned()));
            let dropped = cap_conversation_ids(ids);
            if dropped > 0 {
                tracing::warn!(task = %task.id, dropped, "kanban task linked too many conversations; dropped the oldest links");
            }
        }
        // A record that fails validation is skipped rather than failing the
        // whole file, so one corrupt entry cannot wedge every client's sync.
        let id = task.id.clone();
        match normalize_tasks(vec![task], "") {
            Ok(mut normalized) => tasks.append(&mut normalized),
            Err(error) => {
                tracing::warn!(task = %id, error = %error, "skipping an invalid stored kanban task");
            }
        }
    }
    tasks.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    prune_tombstones(&mut tasks, now);
    snapshot.tasks = tasks;
    Ok(snapshot)
}

const VALID_STATUSES: [&str; 3] = ["planned", "in-progress", "done"];
const VALID_PRIORITIES: [&str; 5] = ["none", "low", "medium", "high", "urgent"];

fn normalize_tasks(
    tasks: Vec<KanbanTaskRecord>,
    owner_id: &str,
) -> Result<Vec<KanbanTaskRecord>, AppError> {
    let mut normalized = Vec::with_capacity(tasks.len());
    for mut task in tasks {
        task.id = task.id.trim().to_owned();
        task.workspace_id = task.workspace_id.trim().to_owned();
        task.title = task.title.trim().to_owned();
        if task.id.is_empty() || task.workspace_id.is_empty() {
            return Err(AppError::InvalidRequest(
                "kanban task id and workspaceId are required".to_owned(),
            ));
        }
        if task.title.is_empty() || task.title.chars().count() > KANBAN_TASK_TITLE_LIMIT {
            return Err(AppError::InvalidRequest(format!(
                "kanban task title must be 1-{KANBAN_TASK_TITLE_LIMIT} characters"
            )));
        }
        task.description = task
            .description
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if task
            .description
            .as_ref()
            .is_some_and(|value| value.chars().count() > KANBAN_TASK_DESCRIPTION_LIMIT)
        {
            return Err(AppError::InvalidRequest(format!(
                "kanban task description must be at most {KANBAN_TASK_DESCRIPTION_LIMIT} characters"
            )));
        }
        if !VALID_STATUSES.contains(&task.status.as_str()) {
            return Err(AppError::InvalidRequest(format!(
                "kanban task status must be one of {VALID_STATUSES:?}"
            )));
        }
        task.due_date = task
            .due_date
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if let Some(due_date) = &task.due_date {
            if !is_valid_due_date(due_date) {
                return Err(AppError::InvalidRequest(
                    "kanban task dueDate must be YYYY-MM-DD".to_owned(),
                ));
            }
        }
        // `""` survives here as the explicit clear; `settle_start_date`
        // resolves it once the stored value has been merged in.
        task.start_date = task.start_date.map(|value| value.trim().to_owned());
        if let Some(start_date) = task.start_date.as_deref().filter(|value| !value.is_empty()) {
            if !is_valid_due_date(start_date) {
                return Err(AppError::InvalidRequest(
                    "kanban task startDate must be YYYY-MM-DD".to_owned(),
                ));
            }
        }
        task.conversation_id = task
            .conversation_id
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if let Some(ids) = task.conversation_ids.take() {
            let mut unique: Vec<String> = Vec::with_capacity(ids.len());
            for id in ids {
                let id = id.trim().to_owned();
                if !id.is_empty() && !unique.contains(&id) {
                    unique.push(id);
                }
            }
            if unique.len() > KANBAN_CONVERSATION_LIMIT
                || unique.iter().any(|id| id.len() > KANBAN_ID_LIMIT)
            {
                return Err(AppError::InvalidRequest(format!(
                    "kanban task conversationIds must hold at most {KANBAN_CONVERSATION_LIMIT} ids of at most {KANBAN_ID_LIMIT} bytes"
                )));
            }
            // An explicit empty list clears the conversations.
            task.conversation_id = unique.first().cloned();
            task.conversation_ids = Some(unique);
        }
        task.parent_id = task
            .parent_id
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if let Some(parent_id) = &task.parent_id {
            if parent_id.len() > KANBAN_ID_LIMIT || *parent_id == task.id {
                return Err(AppError::InvalidRequest(format!(
                    "kanban task parentId must be at most {KANBAN_ID_LIMIT} bytes and differ from the task id"
                )));
            }
        }
        if let Some(priority) = &task.priority {
            if !VALID_PRIORITIES.contains(&priority.as_str()) {
                return Err(AppError::InvalidRequest(format!(
                    "kanban task priority must be one of {VALID_PRIORITIES:?}"
                )));
            }
        }
        if let Some(schedule) = task.schedule.as_mut() {
            normalize_schedule(schedule)?;
        }
        if !owner_id.is_empty() {
            task.tenant_id = owner_id.to_owned();
        }
        normalized.push(task);
    }
    Ok(normalized)
}

fn normalize_schedule(schedule: &mut KanbanTaskSchedule) -> Result<(), AppError> {
    let invalid = |message: &str| {
        Err(AppError::InvalidRequest(format!(
            "kanban task schedule {message}"
        )))
    };
    schedule.id = schedule.id.trim().to_owned();
    if schedule.id.is_empty()
        || schedule.id.len() > KANBAN_ID_LIMIT
        || !schedule
            .id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return invalid("id must be 1-128 characters of [A-Za-z0-9_-]");
    }
    schedule.at = schedule.at.trim().to_owned();
    if DateTime::strptime(KANBAN_SCHEDULE_TIME_FORMAT, &schedule.at).is_err() {
        return invalid("at must be YYYY-MM-DDTHH:MM");
    }
    schedule.text = schedule.text.trim().to_owned();
    if schedule.text.is_empty() || schedule.text.chars().count() > KANBAN_SCHEDULE_TEXT_LIMIT {
        return invalid(&format!(
            "text must be 1-{KANBAN_SCHEDULE_TEXT_LIMIT} characters"
        ));
    }
    for field in [
        &mut schedule.conversation_id,
        &mut schedule.provider,
        &mut schedule.provider_profile,
        &mut schedule.model,
        &mut schedule.reasoning_effort,
        &mut schedule.permission_mode,
        &mut schedule.work_mode,
        &mut schedule.result_conversation_id,
        &mut schedule.turn_id,
    ] {
        *field = field
            .take()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if field
            .as_ref()
            .is_some_and(|value| value.chars().count() > KANBAN_SCHEDULE_FIELD_LIMIT)
        {
            return invalid(&format!(
                "fields must be at most {KANBAN_SCHEDULE_FIELD_LIMIT} characters"
            ));
        }
    }
    if schedule.action == KanbanScheduleAction::Send && schedule.conversation_id.is_none() {
        return invalid("send needs a conversationId");
    }
    schedule.error = schedule
        .error
        .take()
        .map(|value| value.chars().take(KANBAN_SCHEDULE_ERROR_LIMIT).collect());
    Ok(())
}

/// Keeps a start date only as the first day of a range that ends on a later
/// due date; `""` (cleared), a missing due date or an inverted range drop it.
fn settle_start_date(task: &mut KanbanTaskRecord) {
    let keep = match (&task.start_date, &task.due_date) {
        // Both are validated `YYYY-MM-DD`, so text order is date order.
        (Some(start), Some(due)) => !start.is_empty() && start < due,
        _ => false,
    };
    if !keep {
        task.start_date = None;
    }
}

fn is_valid_due_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
}

fn prune_tombstones(tasks: &mut Vec<KanbanTaskRecord>, now: u64) {
    tasks.retain(|task| {
        task.deleted_at.is_none_or(|deleted_at| {
            now.saturating_sub(deleted_at) <= KANBAN_TOMBSTONE_RETENTION_MILLIS
        })
    });
}

fn enforce_task_limit(tasks: &[KanbanTaskRecord], owner_id: &str) -> Result<(), AppError> {
    let active = tasks
        .iter()
        .filter(|task| task.tenant_id == owner_id && task.deleted_at.is_none())
        .count();
    if active > KANBAN_TASK_LIMIT_PER_TENANT {
        return Err(AppError::InvalidRequest(format!(
            "kanban task limit of {KANBAN_TASK_LIMIT_PER_TENANT} reached"
        )));
    }
    Ok(())
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::fs;

    fn task(id: &str, title: &str, updated_at: u64) -> KanbanTaskRecord {
        KanbanTaskRecord {
            id: id.to_owned(),
            tenant_id: String::new(),
            workspace_id: "ws_1".to_owned(),
            title: title.to_owned(),
            description: None,
            due_date: None,
            start_date: None,
            status: "planned".to_owned(),
            conversation_id: None,
            conversation_ids: None,
            sort_order: None,
            parent_id: None,
            priority: None,
            schedule: None,
            created_at: updated_at,
            updated_at,
            deleted_at: None,
        }
    }

    #[tokio::test]
    async fn kanban_store_persists_and_reloads_snapshot() {
        let root = make_temp_dir("todex-kanban-store");
        let store = KanbanTaskStore::new(root.clone()).await.unwrap();
        let snapshot = store
            .merge_owned("local", vec![task("task-1", "ship it", 10)])
            .await
            .unwrap();
        assert_eq!(snapshot.tasks.len(), 1);
        assert_eq!(snapshot.tasks[0].tenant_id, "local");

        let reloaded = KanbanTaskStore::new(root.clone())
            .await
            .unwrap()
            .snapshot_owned("local")
            .await;
        assert_eq!(reloaded.tasks.len(), 1);
        assert_eq!(reloaded.tasks[0].title, "ship it");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn kanban_store_merges_by_updated_at_and_forces_tenant() {
        let root = make_temp_dir("todex-kanban-merge");
        let store = KanbanTaskStore::new(root.clone()).await.unwrap();
        store
            .merge_owned("local", vec![task("task-1", "old", 10)])
            .await
            .unwrap();

        let mut stale = task("task-1", "stale write", 5);
        stale.status = "done".to_owned();
        store.merge_owned("local", vec![stale]).await.unwrap();
        let snapshot = store.snapshot_owned("local").await;
        assert_eq!(snapshot.tasks[0].title, "old");
        assert_eq!(snapshot.tasks[0].status, "planned");

        let mut fresh = task("task-1", "new write", 20);
        fresh.tenant_id = "spoofed".to_owned();
        fresh.status = "done".to_owned();
        let snapshot = store.merge_owned("local", vec![fresh]).await.unwrap();
        assert_eq!(snapshot.tasks[0].title, "new write");
        assert_eq!(snapshot.tasks[0].status, "done");
        assert_eq!(snapshot.tasks[0].tenant_id, "local");
        assert_eq!(store.snapshot_owned("spoofed").await.tasks.len(), 0);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn kanban_store_propagates_tombstones_and_prunes_old_ones() {
        let root = make_temp_dir("todex-kanban-tombstone");
        let store = KanbanTaskStore::new(root.clone()).await.unwrap();
        store
            .merge_owned("local", vec![task("task-1", "gone", 10)])
            .await
            .unwrap();

        let mut tombstone = task("task-1", "gone", now_millis());
        tombstone.deleted_at = Some(now_millis());
        let snapshot = store.merge_owned("local", vec![tombstone]).await.unwrap();
        assert!(snapshot.tasks[0].deleted_at.is_some());

        // An older write cannot resurrect the deleted record.
        store
            .merge_owned("local", vec![task("task-1", "revive", 10)])
            .await
            .unwrap();
        assert!(store.snapshot_owned("local").await.tasks[0]
            .deleted_at
            .is_some());

        // Tombstones older than the retention window are dropped.
        let mut expired = task("task-2", "expired", 10);
        expired.deleted_at = Some(now_millis() - KANBAN_TOMBSTONE_RETENTION_MILLIS - 1);
        store.merge_owned("local", vec![expired]).await.unwrap();
        let snapshot = store.snapshot_owned("local").await;
        assert_eq!(snapshot.tasks.len(), 1);
        assert_eq!(snapshot.tasks[0].id, "task-1");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn kanban_store_rejects_invalid_records() {
        let root = make_temp_dir("todex-kanban-invalid");
        let store = KanbanTaskStore::new(root.clone()).await.unwrap();

        let mut blank_title = task("task-1", "   ", 10);
        assert!(store
            .merge_owned("local", vec![blank_title.clone()])
            .await
            .is_err());
        blank_title.title = "x".repeat(201);
        assert!(store.merge_owned("local", vec![blank_title]).await.is_err());

        let mut bad_status = task("task-2", "ok", 10);
        bad_status.status = "archived".to_owned();
        assert!(store.merge_owned("local", vec![bad_status]).await.is_err());

        let mut bad_due_date = task("task-3", "ok", 10);
        bad_due_date.due_date = Some("13/01/2026".to_owned());
        assert!(store
            .merge_owned("local", vec![bad_due_date])
            .await
            .is_err());

        let mut bad_workspace = task("task-4", "ok", 10);
        bad_workspace.workspace_id = "  ".to_owned();
        assert!(store
            .merge_owned("local", vec![bad_workspace])
            .await
            .is_err());
        assert!(store.snapshot_owned("local").await.tasks.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn kanban_store_enforces_per_tenant_limit() {
        let root = make_temp_dir("todex-kanban-limit");
        let store = KanbanTaskStore::new(root.clone()).await.unwrap();
        let batch = (0..KANBAN_TASK_LIMIT_PER_TENANT)
            .map(|index| task(&format!("task-{index}"), "task", index as u64))
            .collect::<Vec<_>>();
        store.merge_owned("local", batch).await.unwrap();
        let overflow = task("task-overflow", "overflow", 10_000);
        assert!(store.merge_owned("local", vec![overflow]).await.is_err());
        // A rejected merge keeps every task, in memory and on disk.
        assert_eq!(
            store.snapshot_owned("local").await.tasks.len(),
            KANBAN_TASK_LIMIT_PER_TENANT
        );

        // The limit applies per tenant, not globally.
        store
            .merge_owned("other", vec![task("task-other", "ok", 1)])
            .await
            .unwrap();
        assert_eq!(store.snapshot_owned("other").await.tasks.len(), 1);
        let reloaded = KanbanTaskStore::new(root.clone()).await.unwrap();
        assert_eq!(
            reloaded.snapshot_owned("local").await.tasks.len(),
            KANBAN_TASK_LIMIT_PER_TENANT
        );
        let _ = fs::remove_dir_all(root);
    }

    fn schedule(id: &str, status: KanbanScheduleStatus) -> KanbanTaskSchedule {
        KanbanTaskSchedule {
            id: id.to_owned(),
            at: "2026-10-09T09:30".to_owned(),
            action: KanbanScheduleAction::Start,
            conversation_id: None,
            text: "do it".to_owned(),
            provider: None,
            provider_profile: None,
            model: None,
            reasoning_effort: None,
            permission_mode: None,
            work_mode: None,
            status,
            fired_at: None,
            result_conversation_id: None,
            turn_id: None,
            error: None,
        }
    }

    #[tokio::test]
    async fn kanban_store_keeps_fields_older_clients_omit() {
        let root = make_temp_dir("todex-kanban-legacy-client");
        let store = KanbanTaskStore::new(root.clone()).await.unwrap();
        let mut current = task("task-1", "t", 10);
        current.conversation_ids = Some(vec!["c1".to_owned(), "c2".to_owned()]);
        current.sort_order = Some(3.into());
        current.schedule = Some(schedule("s1", KanbanScheduleStatus::Pending));
        store.merge_owned("local", vec![current]).await.unwrap();

        // A client that knows only `conversationId` renames the task.
        let mut legacy = task("task-1", "renamed", 20);
        legacy.conversation_id = Some("c1".to_owned());
        let snapshot = store.merge_owned("local", vec![legacy]).await.unwrap();
        let merged = &snapshot.tasks[0];
        assert_eq!(merged.title, "renamed");
        assert_eq!(
            merged.conversation_ids,
            Some(vec!["c1".to_owned(), "c2".to_owned()])
        );
        assert_eq!(merged.conversation_id.as_deref(), Some("c1"));
        assert_eq!(merged.sort_order, Some(3.into()));
        assert_eq!(merged.schedule.as_ref().unwrap().id, "s1");

        // An explicit empty list clears the conversations.
        let mut cleared = merged.clone();
        cleared.updated_at = 30;
        cleared.conversation_ids = Some(Vec::new());
        let snapshot = store.merge_owned("local", vec![cleared]).await.unwrap();
        assert_eq!(snapshot.tasks[0].conversation_ids, Some(Vec::new()));
        assert_eq!(snapshot.tasks[0].conversation_id, None);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn kanban_store_keeps_start_date_older_clients_omit() {
        let root = make_temp_dir("todex-kanban-start-date");
        let start_of = |snapshot: &KanbanTaskSnapshot, id: &str| {
            snapshot
                .tasks
                .iter()
                .find(|task| task.id == id)
                .and_then(|task| task.start_date.clone())
        };
        let store = KanbanTaskStore::new(root.clone()).await.unwrap();
        let mut ranged = task("task-1", "t", 10);
        ranged.due_date = Some("2026-10-05".to_owned());
        ranged.start_date = Some(" 2026-10-01 ".to_owned());
        let snapshot = store.merge_owned("local", vec![ranged]).await.unwrap();
        assert_eq!(start_of(&snapshot, "task-1").as_deref(), Some("2026-10-01"));

        // An older client omits the field: the stored start stays.
        let mut legacy = task("task-1", "t2", 11);
        legacy.due_date = Some("2026-10-06".to_owned());
        let snapshot = store.merge_owned("local", vec![legacy]).await.unwrap();
        assert_eq!(start_of(&snapshot, "task-1").as_deref(), Some("2026-10-01"));

        // Moving the due date to or before the start drops the start.
        let mut inverted = task("task-1", "t3", 12);
        inverted.due_date = Some("2026-10-01".to_owned());
        let snapshot = store.merge_owned("local", vec![inverted]).await.unwrap();
        assert_eq!(start_of(&snapshot, "task-1"), None);

        // An explicit "" clears it; a missing due date never keeps one.
        let mut again = task("task-1", "t4", 13);
        again.due_date = Some("2026-10-09".to_owned());
        again.start_date = Some("2026-10-02".to_owned());
        store.merge_owned("local", vec![again]).await.unwrap();
        let mut cleared = task("task-1", "t5", 14);
        cleared.due_date = Some("2026-10-09".to_owned());
        cleared.start_date = Some(String::new());
        let snapshot = store.merge_owned("local", vec![cleared]).await.unwrap();
        assert_eq!(start_of(&snapshot, "task-1"), None);
        let mut no_due = task("task-2", "t", 10);
        no_due.start_date = Some("2026-10-02".to_owned());
        let snapshot = store.merge_owned("local", vec![no_due]).await.unwrap();
        assert_eq!(start_of(&snapshot, "task-2"), None);

        let mut bad = task("task-3", "t", 10);
        bad.due_date = Some("2026-10-09".to_owned());
        bad.start_date = Some("10/02/2026".to_owned());
        assert!(store.merge_owned("local", vec![bad]).await.is_err());

        let reloaded = KanbanTaskStore::new(root.clone()).await.unwrap();
        assert_eq!(
            start_of(&reloaded.snapshot_owned("local").await, "task-1"),
            None
        );
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn kanban_store_keeps_parent_and_priority_older_clients_omit() {
        let root = make_temp_dir("todex-kanban-subtask");
        let store = KanbanTaskStore::new(root.clone()).await.unwrap();
        let mut subtask = task("task-2", "sub", 10);
        subtask.parent_id = Some(" task-1 ".to_owned());
        subtask.priority = Some("high".to_owned());
        let snapshot = store.merge_owned("local", vec![subtask]).await.unwrap();
        assert_eq!(snapshot.tasks[0].parent_id.as_deref(), Some("task-1"));

        // A client that predates both fields renames the subtask.
        let snapshot = store
            .merge_owned("local", vec![task("task-2", "renamed", 20)])
            .await
            .unwrap();
        let merged = &snapshot.tasks[0];
        assert_eq!(merged.title, "renamed");
        assert_eq!(merged.parent_id.as_deref(), Some("task-1"));
        assert_eq!(merged.priority.as_deref(), Some("high"));

        // An explicit "none" clears the priority and is stored as sent.
        let mut cleared = merged.clone();
        cleared.updated_at = 30;
        cleared.priority = Some("none".to_owned());
        let snapshot = store.merge_owned("local", vec![cleared]).await.unwrap();
        assert_eq!(snapshot.tasks[0].priority.as_deref(), Some("none"));

        let mut bad_priority = task("task-3", "t", 10);
        bad_priority.priority = Some("critical".to_owned());
        assert!(store
            .merge_owned("local", vec![bad_priority])
            .await
            .is_err());
        let mut own_parent = task("task-3", "t", 10);
        own_parent.parent_id = Some("task-3".to_owned());
        assert!(store.merge_owned("local", vec![own_parent]).await.is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn kanban_store_never_rolls_back_a_schedule_run() {
        let root = make_temp_dir("todex-kanban-schedule-merge");
        let store = KanbanTaskStore::new(root.clone()).await.unwrap();
        let mut pending = task("task-1", "t", 10);
        pending.schedule = Some(schedule("s1", KanbanScheduleStatus::Pending));
        store
            .merge_owned("local", vec![pending.clone()])
            .await
            .unwrap();

        store
            .update_schedule("local", "task-1", "s1", |task| {
                let schedule = task.schedule.as_mut().unwrap();
                schedule.status = KanbanScheduleStatus::Done;
                schedule.result_conversation_id = Some("conv_new".to_owned());
                task.conversation_ids = Some(vec!["conv_new".to_owned()]);
                true
            })
            .await
            .unwrap()
            .unwrap();

        // A client edit made before it saw the run, stamped later than it.
        let mut stale = pending.clone();
        stale.title = "edited".to_owned();
        stale.updated_at = u64::MAX / 2;
        let snapshot = store.merge_owned("local", vec![stale]).await.unwrap();
        let merged = &snapshot.tasks[0];
        assert_eq!(merged.title, "edited");
        let kept = merged.schedule.as_ref().unwrap();
        assert_eq!(kept.status, KanbanScheduleStatus::Done);
        assert_eq!(kept.result_conversation_id.as_deref(), Some("conv_new"));
        assert_eq!(merged.conversation_ids, Some(vec!["conv_new".to_owned()]));

        // A new schedule replaces a finished one.
        let mut next = merged.clone();
        next.updated_at = u64::MAX / 2 + 1;
        next.schedule = Some(schedule("s2", KanbanScheduleStatus::Pending));
        let snapshot = store.merge_owned("local", vec![next]).await.unwrap();
        assert_eq!(snapshot.tasks[0].schedule.as_ref().unwrap().id, "s2");
        let _ = fs::remove_dir_all(root);
    }

    /// A task linked to the limit of conversations keeps running on its
    /// schedule: each run drops the oldest extra link (never the main
    /// conversation), and the record survives a restart. A file an older
    /// daemon wrote past the limit loads with its extra links dropped.
    #[tokio::test]
    async fn a_full_conversation_list_stays_loadable() {
        let root = make_temp_dir("todex-kanban-conversation-cap");
        let store = KanbanTaskStore::new(root.clone()).await.unwrap();
        let ids = (0..KANBAN_CONVERSATION_LIMIT)
            .map(|index| format!("conv_{index}"))
            .collect::<Vec<_>>();
        let mut full = task("task-1", "t", 10);
        full.conversation_ids = Some(ids.clone());
        full.schedule = Some(schedule("s1", KanbanScheduleStatus::Pending));
        store.merge_owned("local", vec![full]).await.unwrap();
        store
            .update_schedule("local", "task-1", "s1", |task| {
                crate::kanban_scheduler::tests::link(task, "conv_new");
                true
            })
            .await
            .unwrap()
            .unwrap();
        let reloaded = KanbanTaskStore::new(root.clone()).await.unwrap();
        let tasks = reloaded.snapshot_owned("local").await.tasks;
        assert_eq!(tasks.len(), 1);
        let linked = tasks[0].conversation_ids.clone().unwrap();
        assert_eq!(linked.len(), KANBAN_CONVERSATION_LIMIT);
        assert_eq!(linked[0], "conv_0");
        assert_eq!(linked[1], "conv_2");
        assert_eq!(linked.last().map(String::as_str), Some("conv_new"));
        assert_eq!(tasks[0].conversation_id.as_deref(), Some("conv_0"));

        // An older client without the list adds one more conversation.
        let mut legacy = tasks[0].clone();
        legacy.conversation_ids = None;
        legacy.conversation_id = Some("conv_legacy".to_owned());
        legacy.updated_at = u64::MAX / 2;
        let merged = reloaded.merge_owned("local", vec![legacy]).await.unwrap();
        assert_eq!(
            merged.tasks[0].conversation_ids.as_ref().unwrap().len(),
            KANBAN_CONVERSATION_LIMIT
        );

        // A record written past the limit before this fix still loads.
        let path = root.join(KANBAN_TASKS_FILE);
        let mut raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let mut over = ids.clone();
        over.push("conv_extra".to_owned());
        raw["tasks"][0]["conversationIds"] = json!(over);
        fs::write(&path, raw.to_string()).unwrap();
        let reloaded = KanbanTaskStore::new(root.clone()).await.unwrap();
        let tasks = reloaded.snapshot_owned("local").await.tasks;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].title, "t");
        assert_eq!(
            tasks[0].conversation_ids.as_ref().unwrap().len(),
            KANBAN_CONVERSATION_LIMIT
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn schedule_preserves_gap_retry_and_earliest_fold() {
        for (zone, wall, expected) in [
            (
                "America/New_York",
                "2026-03-08T02:30",
                Some("2026-03-08T07:30:00Z"),
            ),
            (
                "America/New_York",
                "2026-11-01T01:30",
                Some("2026-11-01T05:30:00Z"),
            ),
            (
                "Australia/Lord_Howe",
                "2026-10-04T02:15",
                Some("2026-10-03T16:15:00Z"),
            ),
            ("Pacific/Apia", "2011-12-30T10:00", None),
        ] {
            let zone = TimeZone::get(zone).unwrap();
            let wall = DateTime::strptime(KANBAN_SCHEDULE_TIME_FORMAT, wall).unwrap();
            assert_eq!(
                schedule_in_zone(wall, &zone),
                expected.map(|at| at.parse().unwrap())
            );
        }
    }

    #[tokio::test]
    async fn kanban_store_reports_due_schedules_and_validates_them() {
        let root = make_temp_dir("todex-kanban-due");
        let store = KanbanTaskStore::new(root.clone()).await.unwrap();
        let mut past = task("task-past", "t", 10);
        past.schedule = Some(schedule("s-past", KanbanScheduleStatus::Pending));
        let mut future = task("task-future", "t", 10);
        let mut later = schedule("s-future", KanbanScheduleStatus::Pending);
        later.at = "2999-01-01T00:00".to_owned();
        future.schedule = Some(later);
        let mut cancelled = task("task-cancelled", "t", 10);
        cancelled.schedule = Some(schedule("s-cancelled", KanbanScheduleStatus::Cancelled));
        store
            .merge_owned("local", vec![past, future, cancelled])
            .await
            .unwrap();
        let due = store.due_schedules(Timestamp::now()).await;
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].schedule_id, "s-past");

        for broken in [
            KanbanTaskSchedule {
                at: "2026-10-09 09:30".to_owned(),
                ..schedule("s", KanbanScheduleStatus::Pending)
            },
            KanbanTaskSchedule {
                id: "bad id".to_owned(),
                ..schedule("s", KanbanScheduleStatus::Pending)
            },
            KanbanTaskSchedule {
                text: "  ".to_owned(),
                ..schedule("s", KanbanScheduleStatus::Pending)
            },
            KanbanTaskSchedule {
                action: KanbanScheduleAction::Send,
                ..schedule("s", KanbanScheduleStatus::Pending)
            },
        ] {
            let mut record = task("task-broken", "t", 10);
            record.schedule = Some(broken);
            assert!(store.merge_owned("local", vec![record]).await.is_err());
        }
        let _ = fs::remove_dir_all(root);
    }

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let nonce = now_millis();
        let path = std::env::temp_dir().join(format!("{prefix}-{nonce}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        path
    }
}
