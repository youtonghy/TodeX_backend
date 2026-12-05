//! Backend follow-up queue: prompts submitted while a conversation is busy.
//!
//! The queue lives in daemon memory only (never written to disk) and holds
//! complete prompt requests, attachments and skills included, for every
//! provider; a restart loses it. A turn that completes starts the head item;
//! a turn that fails, is cancelled, or is interrupted pauses the queue until
//! a client resumes it, and so does the user (`pause`, or `add` with
//! `paused`). A turn that failed on an exhausted plan window instead gets a
//! continuation prompt at the head and the queue resumes on its own once the
//! window resets, at least a minute later; a continuation that keeps hitting
//! the limit backs off and gives up after [`MAX_RATE_LIMIT_CONTINUATIONS`]
//! tries. Nothing starts once the daemon is shutting down. Clients learn the
//! queue through `followups.updated` events and the list command; events
//! never carry inline image data, `take` returns an item with it.
//!
//! A scheduled conversation (`conversation.schedule`) holds its queue under
//! the `scheduled` pause until the set instant, then sends it like any other
//! queue; its prompts are just as memory-only, so a restart loses them and
//! marks the manifest's schedule `interrupted`.
//!
//! A `queue.json` left by an older daemon is imported once at startup as a
//! paused queue and deleted, so queued text is never dropped silently.

use std::time::Duration;

use jiff::Timestamp;

use crate::time::TimestampExt;
use serde_json::{json, Value};

use super::{prepare_prompt_content, ConversationPrompt, ConversationSupervisor};
use crate::conversation::ConversationSchedule;
use crate::error::AppError;

/// Items one conversation may hold, matching the clients' former local cap.
pub(super) const MAX_FOLLOW_UP_ITEMS: usize = 32;
/// Serialized size cap for one conversation's queue (inline images count).
pub(super) const MAX_FOLLOW_UP_QUEUE_BYTES: usize = 32 * 1024 * 1024;
pub(super) const FOLLOW_UP_QUEUE_EVENT: &str = "followups.updated";
/// Pause reason of a queue waiting for a provider plan window to reset.
const RATE_LIMITED: &str = "rate_limited";
/// Pause reason of a queue the user paused.
const USER_PAUSE: &str = "user";
/// Pause reason of a scheduled conversation's queue, held until `resume_at`.
const SCHEDULED: &str = "scheduled";
/// Farthest ahead a conversation may be scheduled.
const MAX_SCHEDULE_AHEAD_DAYS: i64 = 366;
/// A turn started outside the queue would bypass the hold.
const SCHEDULED_PROMPT_ERROR: &str = "conversation is scheduled; queue the prompt instead";
/// Item id prefix of the prompt that continues a rate-limited turn.
const RATE_LIMIT_CONTINUE_PREFIX: &str = "rate-limit-continue-";
/// Model-facing, so it stays English whatever the client locale: the
/// interrupted request already sits in the provider transcript, so this
/// resumes it rather than repeating it.
const RATE_LIMIT_CONTINUE_TEXT: &str = "The previous request was interrupted by a provider usage limit before it could finish. Continue where it left off and complete the task.";
/// Longest single sleep while waiting for a reset. Monotonic timers stop
/// while the machine sleeps, so the wall clock is re-read at least this often.
const RATE_LIMIT_RECHECK: Duration = Duration::from_secs(30);
/// Shortest wait before a continuation runs, whatever reset the provider
/// reported: a reset already in the past (clock skew, a rounded wall-clock
/// time) must not start a turn that fails again right away. Each further
/// consecutive continuation that hits the limit doubles it.
pub(super) const RATE_LIMIT_RETRY_FLOOR: Duration = Duration::from_secs(60);
/// Consecutive continuations that may fail on the limit before the queue
/// stops continuing on its own.
const MAX_RATE_LIMIT_CONTINUATIONS: u32 = 3;
/// Pauses a rate-limit continuation must not override: they wait for the
/// user, so the continuation joins the queue without lifting them.
const USER_HELD_PAUSES: &[&str] = &[
    USER_PAUSE,
    SCHEDULED,
    "turn_cancelled",
    "start_failed",
    "daemon_restarted",
];

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FollowUpQueue {
    #[serde(default)]
    items: Vec<FollowUpItem>,
    #[serde(default)]
    paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pause_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pause_message: Option<String>,
    /// When a `rate_limited` or `scheduled` pause lifts by itself. Also kept,
    /// for display only, when a continuation was queued under a pause the
    /// user holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(with = "crate::time::serde_optional_timestamp")]
    resume_at: Option<Timestamp>,
    /// Consecutive continuation turns that failed on an exhausted plan
    /// window; cleared when a turn completes.
    #[serde(default, skip_serializing_if = "is_zero")]
    rate_limit_failures: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FollowUpItem {
    id: String,
    #[serde(with = "crate::time::serde_timestamp")]
    queued_at: Timestamp,
    /// Carries `client_request_id == id`, so a start replayed after a crash
    /// is recognized by the prompt path instead of running twice.
    request: ConversationPrompt,
}

/// Outcome of adding to the queue: either it waits, or the conversation was
/// idle with nothing ahead of it and the prompt started right away.
#[derive(Debug, PartialEq, Eq)]
pub enum FollowUpAddOutcome {
    Queued,
    Started(String),
}

impl FollowUpQueue {
    /// Client view: no inline image bytes, only what a queue row shows.
    fn snapshot(&self) -> Value {
        let items = self
            .items
            .iter()
            .map(|item| {
                json!({
                    "id": item.id,
                    "text": item.request.text,
                    "status": "queued",
                    "queuedAt": item.queued_at.to_rfc3339_z(),
                    "contentCount": item.request.content.len(),
                    "skills": item.request.skills.iter()
                        .map(|skill| skill.name.clone().unwrap_or_else(|| skill.resource_id.clone()))
                        .collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>();
        json!({
            "items": items,
            "paused": self.paused,
            "pauseReason": self.pause_reason,
            "pauseMessage": self.pause_message,
            "resumeAt": self.resume_at.map(TimestampExt::to_rfc3339_z),
        })
    }

    fn pause(&mut self, reason: &str, message: Option<String>) {
        self.paused = true;
        self.pause_reason = Some(reason.to_owned());
        self.pause_message = message.map(|text| text.chars().take(1000).collect());
    }

    fn unpause(&mut self) {
        self.paused = false;
        self.pause_reason = None;
        self.pause_message = None;
        self.resume_at = None;
    }

    fn rate_limited(&self) -> bool {
        self.paused && self.pause_reason.as_deref() == Some(RATE_LIMITED)
    }

    fn scheduled(&self) -> bool {
        self.paused && self.pause_reason.as_deref() == Some(SCHEDULED)
    }

    /// Lifts the pause of a queue left empty; a scheduled one keeps waiting
    /// for its time.
    fn unpause_if_empty(&mut self) {
        if self.items.is_empty() && !self.scheduled() {
            self.unpause();
        }
    }

    fn held_by_user(&self) -> bool {
        self.paused
            && self
                .pause_reason
                .as_deref()
                .is_some_and(|reason| USER_HELD_PAUSES.contains(&reason))
    }

    /// Queued prompts exist, paused or not: restarting the daemon would
    /// lose them.
    pub(super) fn holds_items(&self) -> bool {
        !self.items.is_empty()
    }

    /// Nothing worth keeping: no items, no pause, no backoff count.
    fn is_idle(&self) -> bool {
        self.items.is_empty() && !self.paused && self.rate_limit_failures == 0
    }
}

/// When a continuation may run: the provider's reset, but no sooner than the
/// floor after `now`, doubled for every consecutive continuation beyond the
/// first that failed on the limit.
pub(super) fn rate_limit_resume_at(
    reset: Timestamp,
    now: Timestamp,
    failures: u32,
    floor: Duration,
) -> Timestamp {
    let factor = 1u32
        .checked_shl(failures.saturating_sub(1))
        .unwrap_or(u32::MAX);
    let wait = jiff::SignedDuration::try_from(floor.saturating_mul(factor))
        .unwrap_or(jiff::SignedDuration::MAX);
    reset.max(now.checked_add(wait).unwrap_or(Timestamp::MAX))
}

fn validate_item_id(item_id: &str) -> Result<(), AppError> {
    if item_id.is_empty() || item_id.len() > 200 {
        return Err(AppError::InvalidRequest(
            "itemId must contain 1 to 200 bytes".to_owned(),
        ));
    }
    Ok(())
}

impl ConversationSupervisor {
    fn load_follow_ups(&self, conversation_id: &str) -> FollowUpQueue {
        self.follow_up_queues
            .get(conversation_id)
            .map(|queue| queue.clone())
            .unwrap_or_default()
    }

    /// Replaces the conversation's in-memory queue. The conversation must
    /// exist, so a deleted conversation cannot get a queue back from a late
    /// write. Callers hold the conversation's request gate.
    async fn commit_follow_ups(
        &self,
        conversation_id: &str,
        queue: &FollowUpQueue,
    ) -> Result<(), AppError> {
        let bytes = serde_json::to_vec(queue)?.len();
        if bytes > MAX_FOLLOW_UP_QUEUE_BYTES {
            return Err(AppError::ResourceExhausted(format!(
                "the follow-up queue would hold {bytes} bytes, above the {MAX_FOLLOW_UP_QUEUE_BYTES} byte limit"
            )));
        }
        self.store.get(conversation_id).await?;
        if queue.is_idle() {
            self.follow_up_queues.remove(conversation_id);
        } else {
            self.follow_up_queues
                .insert(conversation_id.to_owned(), queue.clone());
        }
        Ok(())
    }

    async fn publish_follow_ups(
        &self,
        conversation_id: &str,
        queue: &FollowUpQueue,
    ) -> Result<(), AppError> {
        self.emit(conversation_id, FOLLOW_UP_QUEUE_EVENT, queue.snapshot())
            .await
    }

    /// Commits, then publishes the client snapshot.
    async fn save_follow_ups(
        &self,
        conversation_id: &str,
        queue: &FollowUpQueue,
    ) -> Result<(), AppError> {
        self.commit_follow_ups(conversation_id, queue).await?;
        self.publish_follow_ups(conversation_id, queue).await
    }

    /// Whether the journal already recorded a user message for this request.
    async fn delivered_turn(
        &self,
        conversation_id: &str,
        request_id: &str,
    ) -> Result<Option<String>, AppError> {
        // The newest such message decides, as a resubmission records anew.
        self.store
            .digest(conversation_id, |digest| {
                digest
                    .client_request(request_id)
                    .and_then(|facts| facts.last_turn_id.clone())
            })
            .await
    }

    /// Queues `prompt` behind the running turn, or starts it when the
    /// conversation is idle, not scheduled, and nothing waits ahead of it.
    /// With `paused` the
    /// item is always queued and the queue is paused by the user, so nothing
    /// starts. Re-adding an id that is queued or already delivered is a no-op
    /// reporting its state.
    pub async fn queue_add_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        item_id: &str,
        mut prompt: ConversationPrompt,
        front: bool,
        paused: bool,
    ) -> Result<FollowUpAddOutcome, AppError> {
        validate_item_id(item_id)?;
        // Legacy plaintext history is read-only: refused before the queue is
        // touched.
        let manifest = self.writable_owned(owner_id, conversation_id).await?;
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        prompt.client_request_id = Some(item_id.to_owned());
        let mut queue = self.load_follow_ups(conversation_id);
        if queue.items.iter().any(|item| item.id == item_id) {
            return Ok(FollowUpAddOutcome::Queued);
        }
        if let Some(turn_id) = self.delivered_turn(conversation_id, item_id).await? {
            return Ok(FollowUpAddOutcome::Started(turn_id));
        }
        let busy = self.active.contains_key(conversation_id);
        if !busy && !paused && queue.items.is_empty() && !queue.scheduled() {
            let queued =
                (manifest.provider == crate::conversation::ProviderKind::ClaudeCode).then(|| {
                    FollowUpItem {
                        id: item_id.to_owned(),
                        queued_at: Timestamp::now(),
                        request: prompt.clone(),
                    }
                });
            return self
                .prompt_with_queue_item(owner_id, conversation_id, prompt, queued)
                .await
                .map(FollowUpAddOutcome::Started);
        }
        if queue.items.len() >= MAX_FOLLOW_UP_ITEMS {
            return Err(AppError::ResourceExhausted(format!(
                "the follow-up queue holds at most {MAX_FOLLOW_UP_ITEMS} items"
            )));
        }
        // Reject what could never start now, rather than when it is reached.
        let text = prompt.text.trim();
        if text.is_empty() && prompt.skills.is_empty() && prompt.content.is_empty() {
            return Err(AppError::InvalidRequest(
                "prompt cannot be empty".to_owned(),
            ));
        }
        if text.len() > super::MAX_PROMPT_BYTES {
            return Err(AppError::InvalidRequest(format!(
                "prompt exceeds {} bytes",
                super::MAX_PROMPT_BYTES
            )));
        }
        if prompt.after_plan.is_some() || prompt.replan.is_some() {
            let effective = super::super::types::resolve_execution_config(
                manifest.provider,
                prompt.permission_mode.as_deref(),
                prompt.work_mode.as_deref(),
                prompt.permission_profile.as_deref(),
                prompt.sandbox_mode.as_deref(),
                prompt.approval_policy.as_deref(),
            )?;
            if let Some(after_plan) = &prompt.after_plan {
                super::super::types::validate_after_plan(
                    manifest.provider,
                    after_plan,
                    &effective,
                )?;
            }
            if let Some(replan) = &prompt.replan {
                super::super::types::validate_replan(manifest.provider, replan, &effective)?;
            }
        }
        prepare_prompt_content(
            &manifest.workspace,
            manifest.ephemeral.then_some(manifest.id.as_str()),
            prompt.content.clone(),
        )
        .await?;
        self.load_prompt_skills(&manifest, &prompt.skills).await?;
        let item = FollowUpItem {
            id: item_id.to_owned(),
            queued_at: Timestamp::now(),
            request: prompt,
        };
        if front {
            queue.items.insert(0, item);
        } else {
            queue.items.push(item);
        }
        if paused && !queue.held_by_user() {
            queue.pause(USER_PAUSE, None);
        }
        self.save_follow_ups(conversation_id, &queue).await?;
        // An idle conversation with a paused queue keeps waiting for resume;
        // an idle one that is not paused (a turn ended while this request
        // waited for the gate) starts the head now.
        if !busy && !queue.paused {
            drop(_request_guard);
            self.drain_follow_ups(conversation_id).await;
        }
        Ok(FollowUpAddOutcome::Queued)
    }

    /// Queues a prompt TodeX writes itself (the end of a background agent
    /// call), as [`Self::queue_add_owned`] does a client's: started at once
    /// when the conversation is idle, else after what is queued. It runs
    /// with the settings of the conversation's last request (model,
    /// reasoning effort, permission and work mode), or the provider
    /// defaults when those no longer validate.
    pub(crate) async fn queue_notice_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        item_id: &str,
        text: String,
    ) -> Result<FollowUpAddOutcome, AppError> {
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        let settings = self.warm_settings(&manifest).await?;
        let prompt = ConversationPrompt {
            permission_mode: settings.permission_mode,
            work_mode: settings.work_mode,
            client_request_id: None,
            text,
            model: settings.model,
            reasoning_effort: settings.reasoning_effort,
            skills: Vec::new(),
            content: Vec::new(),
            permission_profile: settings.permission_profile,
            sandbox_mode: settings.sandbox_mode,
            approval_policy: settings.approval_policy,
            after_plan: None,
            replan: None,
        };
        self.queue_add_owned(owner_id, conversation_id, item_id, prompt, false, false)
            .await
    }

    pub async fn queue_remove_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        item_id: &str,
    ) -> Result<Value, AppError> {
        validate_item_id(item_id)?;
        self.get_owned(owner_id, conversation_id).await?;
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        let mut queue = self.load_follow_ups(conversation_id);
        let before = queue.items.len();
        queue.items.retain(|item| item.id != item_id);
        if queue.items.len() == before {
            return Err(AppError::NotFound(format!("follow-up {item_id}")));
        }
        queue.unpause_if_empty();
        self.save_follow_ups(conversation_id, &queue).await?;
        Ok(queue.snapshot())
    }

    /// Removes the item and returns it whole (inline images included) with
    /// the queue as it is afterwards, so a client can edit it.
    pub async fn queue_take_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        item_id: &str,
    ) -> Result<(Value, Value), AppError> {
        validate_item_id(item_id)?;
        self.get_owned(owner_id, conversation_id).await?;
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        let mut queue = self.load_follow_ups(conversation_id);
        let Some(index) = queue.items.iter().position(|item| item.id == item_id) else {
            return Err(AppError::NotFound(format!("follow-up {item_id}")));
        };
        let item = queue.items.remove(index);
        queue.unpause_if_empty();
        let content = serde_json::to_value(&item.request.content)?;
        self.commit_follow_ups(conversation_id, &queue).await?;
        // The item left the queue; failing to announce that must not lose it.
        if let Err(error) = self.publish_follow_ups(conversation_id, &queue).await {
            tracing::error!(conversation_id, item_id, error = %error, "failed to publish the follow-up queue after take");
        }
        let skills = item
            .request
            .skills
            .iter()
            .map(|skill| json!({ "resourceId": skill.resource_id, "name": skill.name }))
            .collect::<Vec<_>>();
        Ok((
            json!({
                "id": item.id,
                "text": item.request.text,
                "content": content,
                "skills": skills,
            }),
            queue.snapshot(),
        ))
    }

    /// Holds the queue until `resume` or `clear`: neither a completed turn
    /// nor a rate-limit reset lifts it. An empty queue shows no pause.
    pub async fn queue_pause_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Value, AppError> {
        self.get_owned(owner_id, conversation_id).await?;
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        let mut queue = self.load_follow_ups(conversation_id);
        if queue.items.is_empty() || queue.held_by_user() {
            return Ok(queue.snapshot());
        }
        queue.pause(USER_PAUSE, None);
        self.save_follow_ups(conversation_id, &queue).await?;
        Ok(queue.snapshot())
    }

    pub async fn queue_clear_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Value, AppError> {
        self.get_owned(owner_id, conversation_id).await?;
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        let mut queue = self.load_follow_ups(conversation_id);
        queue.items.clear();
        queue.unpause_if_empty();
        self.save_follow_ups(conversation_id, &queue).await?;
        Ok(queue.snapshot())
    }

    /// Lifts a pause; an idle conversation starts its head item right away.
    /// A scheduled queue is sent now, ending the schedule.
    pub async fn queue_resume_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Value, AppError> {
        self.writable_owned(owner_id, conversation_id).await?;
        let snapshot = {
            let _request_guard = self.request_gate(conversation_id).lock_owned().await;
            let mut queue = self.load_follow_ups(conversation_id);
            if queue.paused {
                if queue.scheduled() {
                    self.store.set_schedule(conversation_id, None).await?;
                }
                queue.unpause();
                self.save_follow_ups(conversation_id, &queue).await?;
            }
            queue.snapshot()
        };
        self.drain_follow_ups(conversation_id).await;
        Ok(snapshot)
    }

    /// `conversation.schedule`. With `at` the queue is held under the
    /// `scheduled` pause until then (replacing a user pause; scheduling again
    /// just moves the time) and the manifest records the schedule; a
    /// conversation running a turn cannot be scheduled. Without `at` the
    /// schedule ends, an interrupted one included: held items stay queued
    /// under a user pause, so nothing is sent. Returns the queue snapshot
    /// and the schedule now in effect.
    pub async fn schedule_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        at: Option<Timestamp>,
    ) -> Result<(Value, Option<ConversationSchedule>), AppError> {
        let Some(at) = at else {
            self.get_owned(owner_id, conversation_id).await?;
            let snapshot = self.cancel_schedule(conversation_id).await?;
            return Ok((snapshot, None));
        };
        let manifest = self.writable_owned(owner_id, conversation_id).await?;
        // A schedule outlives the client session that set it, which a
        // private conversation is not meant to.
        super::refuse_private(&manifest, "scheduled")?;
        let now = Timestamp::now();
        if at <= now {
            return Err(AppError::InvalidRequest(
                "at must be in the future".to_owned(),
            ));
        }
        if at > now + jiff::SignedDuration::from_hours(24 * MAX_SCHEDULE_AHEAD_DAYS) {
            return Err(AppError::InvalidRequest(format!(
                "at must be at most {MAX_SCHEDULE_AHEAD_DAYS} days ahead"
            )));
        }
        let schedule = ConversationSchedule {
            at,
            interrupted: false,
        };
        let snapshot = {
            let _request_guard = self.request_gate(conversation_id).lock_owned().await;
            if self.active.contains_key(conversation_id) {
                return Err(AppError::Conflict(
                    "a running conversation cannot be scheduled".to_owned(),
                ));
            }
            let mut queue = self.load_follow_ups(conversation_id);
            self.store
                .set_schedule(conversation_id, Some(schedule.clone()))
                .await?;
            queue.pause(SCHEDULED, None);
            queue.resume_at = Some(at);
            self.save_follow_ups(conversation_id, &queue).await?;
            queue.snapshot()
        };
        self.spawn_schedule_timer(conversation_id, at);
        Ok((snapshot, Some(schedule)))
    }

    /// Ends the conversation's schedule. Archiving a conversation does too,
    /// so its queue is not sent later.
    pub(super) async fn cancel_schedule(&self, conversation_id: &str) -> Result<Value, AppError> {
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        self.store.set_schedule(conversation_id, None).await?;
        let mut queue = self.load_follow_ups(conversation_id);
        if queue.scheduled() {
            queue.unpause();
            if queue.holds_items() {
                queue.pause(USER_PAUSE, None);
            }
            self.save_follow_ups(conversation_id, &queue).await?;
        }
        Ok(queue.snapshot())
    }

    /// Refuses a turn started outside the queue while the conversation is
    /// scheduled. Callers hold the conversation's request gate.
    pub(super) async fn ensure_not_scheduled(&self, conversation_id: &str) -> Result<(), AppError> {
        let manifest = self.store.get(conversation_id).await?;
        if manifest
            .schedule
            .as_ref()
            .is_some_and(ConversationSchedule::is_active)
        {
            return Err(AppError::InvalidRequest(SCHEDULED_PROMPT_ERROR.to_owned()));
        }
        Ok(())
    }

    /// The queue lives in memory, so a schedule found at startup lost what it
    /// held: it is marked interrupted, with no timer, until the client
    /// schedules again or cancels.
    pub(super) async fn interrupt_schedule(&self, conversation_id: &str) {
        let result = async {
            let manifest = self.store.get(conversation_id).await?;
            let Some(schedule) = manifest.schedule.filter(ConversationSchedule::is_active) else {
                return Ok(());
            };
            self.store
                .set_schedule(
                    conversation_id,
                    Some(ConversationSchedule {
                        interrupted: true,
                        ..schedule
                    }),
                )
                .await
                .map(drop)
        }
        .await;
        if let Err(error) = result {
            tracing::error!(conversation_id, error = %error, "failed to mark the schedule interrupted");
        }
    }

    pub async fn queue_list_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Value, AppError> {
        self.get_owned(owner_id, conversation_id).await?;
        Ok(self.load_follow_ups(conversation_id).snapshot())
    }

    /// Runs [`Self::after_turn`] on its own task. Turn tasks call this
    /// rather than awaiting it: the next prompt spawns another turn task, and
    /// awaiting it inline would make the turn future's type recursive.
    pub(super) fn schedule_after_turn(
        &self,
        conversation_id: String,
        turn_id: Option<String>,
        terminal: &'static str,
    ) {
        let supervisor = self.clone();
        tokio::spawn(async move {
            supervisor
                .after_turn(&conversation_id, turn_id.as_deref(), terminal)
                .await
        });
    }

    /// Called once a turn or operation released the conversation. A
    /// completed turn or finished compaction advances the queue; a turn that
    /// failed on an exhausted plan window waits for its reset; other turn
    /// endings pause it.
    async fn after_turn(&self, conversation_id: &str, turn_id: Option<&str>, terminal: &str) {
        if let Some(hooks) = self.hooks() {
            hooks.turn_ended(conversation_id, terminal);
        }
        let exhausted_until = turn_id.and_then(|turn_id| self.quota.take_turn_exhaustion(turn_id));
        if matches!(terminal, "turn.completed" | "compaction.finished") {
            if terminal == "turn.completed" {
                self.settle_rate_limit_after_completion(conversation_id)
                    .await;
            }
            self.drain_follow_ups(conversation_id).await;
            return;
        }
        if let (Some(turn_id), Some(until), "turn.failed") = (turn_id, exhausted_until, terminal) {
            self.wait_for_rate_limit_reset(conversation_id, turn_id, until)
                .await;
            return;
        }
        let reason = match terminal {
            "turn.cancelled" => "turn_cancelled",
            "turn.interrupted" => "turn_interrupted",
            _ => "turn_failed",
        };
        self.pause_follow_ups(conversation_id, reason, None).await;
    }

    async fn pause_follow_ups(&self, conversation_id: &str, reason: &str, message: Option<String>) {
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        let result = async {
            let mut queue = self.load_follow_ups(conversation_id);
            if queue.items.is_empty() || queue.paused {
                return Ok(());
            }
            queue.pause(reason, message);
            self.save_follow_ups(conversation_id, &queue).await
        }
        .await;
        if let Err(error) = result {
            tracing::error!(conversation_id, reason, error = %error, "failed to pause follow-up queue");
        }
    }

    /// Starts the head item when the conversation is idle and the queue is
    /// not paused. A start that fails keeps the item at the head and pauses
    /// the queue with the reason, so nothing is dropped silently.
    pub(super) async fn drain_follow_ups(&self, conversation_id: &str) {
        if self.is_shutting_down() {
            return;
        }
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        // Checked again under the gate: shutdown may have begun while this
        // waited for it.
        if self.is_shutting_down() || self.active.contains_key(conversation_id) {
            return;
        }
        let result = async {
            let mut queue = self.load_follow_ups(conversation_id);
            let Some(head) = queue.items.first().cloned() else {
                return Ok(());
            };
            if queue.paused {
                return Ok(());
            }
            let manifest = self.store.get(conversation_id).await?;
            let queued = (manifest.provider == crate::conversation::ProviderKind::ClaudeCode).then(|| head.clone());
            match self
                .prompt_with_queue_item(&manifest.owner_id, conversation_id, head.request, queued)
                .await
            {
                Ok(_) => {
                    queue.items.retain(|item| item.id != head.id);
                    self.save_follow_ups(conversation_id, &queue).await
                }
                Err(error) => {
                    tracing::warn!(conversation_id, item_id = %head.id, error = %error, "queued follow-up could not start");
                    queue.pause("start_failed", Some(error.to_string()));
                    self.save_follow_ups(conversation_id, &queue).await
                }
            }
        }
        .await;
        if let Err(error) = result {
            tracing::error!(conversation_id, error = %error, "failed to advance follow-up queue");
        }
    }

    /// The journal already reserved the first request id. Explicitly resuming
    /// the paused item needs a fresh id, or deduplication would skip the retry.
    pub(super) async fn restore_region_blocked_follow_up(
        &self,
        conversation_id: &str,
        mut item: FollowUpItem,
        message: String,
    ) {
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        let mut queue = self.load_follow_ups(conversation_id);
        queue.items.retain(|queued| queued.id != item.id);
        item.id = format!("claude-region-retry-{}", uuid::Uuid::new_v4().simple());
        item.request.client_request_id = Some(item.id.clone());
        queue.items.insert(0, item);
        if !queue.held_by_user() {
            queue.pause("turn_failed", Some(message));
            queue.resume_at = None;
        }
        if let Err(error) = self.save_follow_ups(conversation_id, &queue).await {
            tracing::error!(conversation_id, error = %error, "failed to keep the Claude follow-up that region preflight blocked");
        }
    }

    /// Imports a `queue.json` an older daemon left behind: its items become a
    /// queue paused as `daemon_restarted`, waiting for an explicit resume
    /// (their turn did not survive the restart), and the file is deleted. A
    /// file that cannot be read stays for inspection.
    pub(super) async fn import_legacy_follow_ups(&self, conversation_id: &str) {
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        let result = async {
            let Some(value) = self.store.legacy_follow_up_queue(conversation_id).await? else {
                return Ok(None);
            };
            let mut queue: FollowUpQueue = serde_json::from_value(value)?;
            let imported = queue.holds_items();
            if imported {
                queue.pause("daemon_restarted", None);
                queue.resume_at = None;
                self.commit_follow_ups(conversation_id, &queue).await?;
            }
            self.store
                .remove_legacy_follow_up_queue(conversation_id)
                .await?;
            Ok::<_, AppError>(imported.then_some(queue))
        }
        .await;
        match result {
            Ok(Some(queue)) => {
                if let Err(error) = self.publish_follow_ups(conversation_id, &queue).await {
                    tracing::error!(conversation_id, error = %error, "failed to publish the imported follow-up queue");
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::error!(conversation_id, error = %error, "failed to import the legacy follow-up queue");
            }
        }
    }

    /// `turn_id` failed because its provider plan window is exhausted until
    /// `until`. A continuation prompt joins the head of the queue (once,
    /// however often the limit is hit before the reset) and the queue pauses
    /// until it may run, when it resumes by itself. A pause the user holds
    /// (cancel, failed start, restart) stays: the continuation waits behind
    /// it with `resumeAt` shown but no timer. After
    /// [`MAX_RATE_LIMIT_CONTINUATIONS`] consecutive continuations hit the
    /// limit, no further one is queued and the queue pauses as failed.
    async fn wait_for_rate_limit_reset(
        &self,
        conversation_id: &str,
        turn_id: &str,
        until: Timestamp,
    ) {
        let result = async {
            let _request_guard = self.request_gate(conversation_id).lock_owned().await;
            let mut queue = self.load_follow_ups(conversation_id);
            let failed_request = self.turn_request(conversation_id, turn_id).await?;
            let was_continuation = failed_request
                .as_ref()
                .and_then(|request| request.client_request_id.as_deref())
                .is_some_and(|id| id.starts_with(RATE_LIMIT_CONTINUE_PREFIX));
            queue.rate_limit_failures = if was_continuation {
                queue.rate_limit_failures.saturating_add(1)
            } else {
                0
            };
            let held = queue.held_by_user();
            if queue.rate_limit_failures >= MAX_RATE_LIMIT_CONTINUATIONS {
                if !held {
                    queue.pause(
                        "turn_failed",
                        Some(format!(
                            "The provider usage limit was still reached after {MAX_RATE_LIMIT_CONTINUATIONS} automatic continuations, so TodeX stopped continuing on its own. Resume the queue or send a message to try again."
                        )),
                    );
                    queue.resume_at = None;
                }
                self.save_follow_ups(conversation_id, &queue).await?;
                return Ok(None);
            }
            let resume_at = rate_limit_resume_at(
                until,
                Timestamp::now(),
                queue.rate_limit_failures,
                self.rate_limit_retry_floor,
            );
            if !queue
                .items
                .iter()
                .any(|item| item.id.starts_with(RATE_LIMIT_CONTINUE_PREFIX))
            {
                let item_id = format!("{RATE_LIMIT_CONTINUE_PREFIX}{turn_id}");
                let request = continuation_prompt(failed_request, &item_id);
                // The cap bounds client additions; this item replaces the
                // failed turn rather than adding work, so it may exceed it.
                queue.items.insert(
                    0,
                    FollowUpItem {
                        id: item_id,
                        queued_at: Timestamp::now(),
                        request,
                    },
                );
            }
            if !held {
                queue.pause(RATE_LIMITED, None);
            }
            queue.resume_at = Some(resume_at);
            self.save_follow_ups(conversation_id, &queue).await?;
            Ok::<_, AppError>((!held).then_some(resume_at))
        }
        .await;
        match result {
            Ok(Some(resume_at)) => self.spawn_rate_limit_timer(conversation_id, resume_at),
            Ok(None) => {}
            Err(error) => {
                tracing::error!(conversation_id, turn_id, error = %error, "failed to queue the rate-limit continuation");
                self.pause_follow_ups(conversation_id, "turn_failed", None)
                    .await;
            }
        }
    }

    /// The request that started `turn_id`, when it is the conversation's
    /// latest one.
    async fn turn_request(
        &self,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<Option<ConversationPrompt>, AppError> {
        let snapshot = self
            .store
            .last_request(conversation_id)
            .await?
            .filter(|snapshot| snapshot.get("turnId").and_then(Value::as_str) == Some(turn_id));
        match snapshot {
            Some(mut snapshot) => Ok(Some(serde_json::from_value(snapshot["request"].take())?)),
            None => Ok(None),
        }
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Marks the daemon as shutting down (or not) without stopping anything.
    #[cfg(all(test, unix))]
    pub(crate) fn set_shutting_down_for_tests(&self, shutting_down: bool) {
        self.shutting_down
            .store(shutting_down, std::sync::atomic::Ordering::SeqCst);
    }

    fn spawn_rate_limit_timer(&self, conversation_id: &str, until: Timestamp) {
        let supervisor = self.clone();
        let conversation_id = conversation_id.to_owned();
        tokio::spawn(async move {
            sleep_until_wall_clock(until).await;
            supervisor
                .resume_after_rate_limit(&conversation_id, until)
                .await;
        });
    }

    /// Lifts the pause armed for `until`. A queue that was resumed, cleared or
    /// re-armed for a later reset in the meantime is left alone.
    async fn resume_after_rate_limit(&self, conversation_id: &str, until: Timestamp) {
        // A shutdown ends the wait with the process: the queue is gone.
        if self.is_shutting_down() {
            return;
        }
        let result = async {
            let _request_guard = self.request_gate(conversation_id).lock_owned().await;
            let mut queue = self.load_follow_ups(conversation_id);
            if !queue.rate_limited() || queue.resume_at != Some(until) {
                return Ok(false);
            }
            queue.unpause();
            self.save_follow_ups(conversation_id, &queue).await?;
            Ok::<_, AppError>(true)
        }
        .await;
        match result {
            Ok(true) => self.drain_follow_ups(conversation_id).await,
            Ok(false) => {}
            Err(error) => {
                tracing::error!(conversation_id, error = %error, "failed to resume the follow-up queue after a rate limit");
            }
        }
    }

    fn spawn_schedule_timer(&self, conversation_id: &str, at: Timestamp) {
        let supervisor = self.clone();
        let conversation_id = conversation_id.to_owned();
        tokio::spawn(async move {
            sleep_until_wall_clock(at).await;
            supervisor.send_scheduled(&conversation_id, at).await;
        });
    }

    /// The schedule for `at` is due: it ends and the queue is sent. A queue
    /// that was rescheduled, cancelled, sent early or deleted in the meantime
    /// is left alone.
    async fn send_scheduled(&self, conversation_id: &str, at: Timestamp) {
        if self.is_shutting_down() {
            return;
        }
        let result = async {
            let _request_guard = self.request_gate(conversation_id).lock_owned().await;
            let mut queue = self.load_follow_ups(conversation_id);
            if !queue.scheduled() || queue.resume_at != Some(at) {
                return Ok(false);
            }
            self.store.set_schedule(conversation_id, None).await?;
            queue.unpause();
            self.save_follow_ups(conversation_id, &queue).await?;
            Ok::<_, AppError>(true)
        }
        .await;
        match result {
            Ok(true) => self.drain_follow_ups(conversation_id).await,
            Ok(false) => {}
            Err(error) => {
                tracing::error!(conversation_id, error = %error, "failed to send the scheduled queue");
            }
        }
    }

    /// A turn completed, so the plan window is open again. A pending
    /// continuation would repeat work the user already went on with by hand:
    /// drop it and lift the wait. The pause left when continuations were
    /// given up is lifted too, and the continuation count starts over.
    async fn settle_rate_limit_after_completion(&self, conversation_id: &str) {
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        let result = async {
            let mut queue = self.load_follow_ups(conversation_id);
            let mut changed = false;
            let gave_up = queue.rate_limit_failures >= MAX_RATE_LIMIT_CONTINUATIONS
                && queue.paused
                && queue.pause_reason.as_deref() == Some("turn_failed");
            if queue.rate_limited() || gave_up {
                queue
                    .items
                    .retain(|item| !item.id.starts_with(RATE_LIMIT_CONTINUE_PREFIX));
                queue.unpause();
                changed = true;
            }
            if queue.rate_limit_failures != 0 {
                queue.rate_limit_failures = 0;
                changed = true;
            }
            if !changed {
                return Ok(());
            }
            self.save_follow_ups(conversation_id, &queue).await
        }
        .await;
        if let Err(error) = result {
            tracing::error!(conversation_id, error = %error, "failed to settle the rate-limit wait");
        }
    }
}

/// Sleeps until the wall clock reaches `until`, re-reading it at least every
/// [`RATE_LIMIT_RECHECK`] because monotonic timers stop while the machine
/// sleeps.
async fn sleep_until_wall_clock(until: Timestamp) {
    // `to_std` fails once `until` is in the past.
    while let Ok(remaining) = Duration::try_from(until.duration_since(Timestamp::now())) {
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(remaining.min(RATE_LIMIT_RECHECK)).await;
    }
}

/// The failed turn's settings (model, effort, permissions) with its text
/// replaced by the continuation instruction. Attachments and skills are
/// already part of the provider transcript, so they are not sent again.
fn continuation_prompt(failed: Option<ConversationPrompt>, item_id: &str) -> ConversationPrompt {
    let mut prompt = failed.unwrap_or_else(|| ConversationPrompt {
        permission_mode: None,
        work_mode: None,
        client_request_id: None,
        text: String::new(),
        model: None,
        reasoning_effort: None,
        skills: Vec::new(),
        content: Vec::new(),
        permission_profile: None,
        sandbox_mode: None,
        approval_policy: None,
        after_plan: None,
        replan: None,
    });
    prompt.client_request_id = Some(item_id.to_owned());
    RATE_LIMIT_CONTINUE_TEXT.clone_into(&mut prompt.text);
    prompt.skills.clear();
    prompt.content.clear();
    prompt
}
