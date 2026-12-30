use crate::conversation::ProviderKind;
use crate::provider::{
    AfterPlan, ConversationPrompt, PermissionDecision, PromptContentRef, PromptSkillRef, Replan,
};
use crate::workspace_store::{RejectedWorkspace, WorkspaceRecord};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

pub(super) fn prompt_skills(skills: Vec<PromptSkillRequest>) -> Vec<PromptSkillRef> {
    skills
        .into_iter()
        .map(|skill| PromptSkillRef {
            resource_id: skill.resource_id,
            name: skill.name,
        })
        .collect()
}

#[derive(Debug, Serialize)]
pub(in crate::server) struct VersionResponse {
    pub(super) name: &'static str,
    pub(super) version: &'static str,
    /// `"host"` or `"container"`; public, so a client can show how to
    /// approve pairing before it is paired.
    pub(super) deployment: &'static str,
    /// Omitted for anonymous callers.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub(super) paths: Option<VersionPaths>,
    /// History crypto version this backend speaks; clients declare theirs
    /// with `historyEncryption` on `/v2/ws` and history requests.
    #[serde(rename = "historyEncryption")]
    pub(super) history_encryption: u8,
    /// Multi-conversation `history.keys.wrapsBatch` WS command supported.
    #[serde(rename = "historyWrapsBatch")]
    pub(super) history_wraps_batch: u8,
    /// Global `conversation.list.updated` WS push events supported.
    #[serde(rename = "listEvents")]
    pub(super) list_events: u8,
    /// Terminal output carries a per-terminal `seq` and `terminal.attach`
    /// replays the retained tail; absent on backends that predate it.
    #[serde(rename = "terminalReplay")]
    pub(super) terminal_replay: u8,
    /// Attach sends a screen snapshot when it cannot continue from `since`.
    #[serde(rename = "terminalSnapshot")]
    pub(super) terminal_snapshot: u8,
    /// `terminal.pause` and the `flow` field of `terminal.start` / `.attach`.
    #[serde(rename = "terminalFlow")]
    pub(super) terminal_flow: u8,
    /// Device groups (docs/mesh-v1.md); absent without device auth.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) mesh: Option<u8>,
    /// This node's group node id, with `mesh`; a relay checks it before
    /// forwarding to an address (docs/mesh-v1.md "Relay").
    #[serde(rename = "nodeId", skip_serializing_if = "Option::is_none")]
    pub(super) node_id: Option<String>,
    /// With `mesh`: this node can be a group hub (docs/mesh-v1.md "Hub").
    #[serde(rename = "meshHub", skip_serializing_if = "Option::is_none")]
    pub(super) mesh_hub: Option<bool>,
    /// Conversations carry a shared `readSequence` moved by
    /// `conversation.read` and announced by the `conversation.read` event.
    #[serde(rename = "readSync")]
    pub(super) read_sync: u8,
    /// Workspace checkpoints are taken after each turn and can be rolled
    /// back to; absent when the server has them turned off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) checkpoints: Option<u8>,
    /// `PUT /v2/uploads?replace=true` replaces an upload's content in place.
    #[serde(rename = "uploadReplace")]
    pub(super) upload_replace: u8,
    /// This caller runs on the daemon's machine and may register its files
    /// with `POST /v2/uploads/link`; absent for any other caller.
    #[serde(rename = "uploadLink", skip_serializing_if = "Option::is_none")]
    pub(super) upload_link: Option<u8>,
    /// Voice input: `/v2/transcription/settings` and `/v2/transcriptions`.
    pub(super) transcription: u8,
    /// Automatic conversation titles: `/v2/auto-title/settings`,
    /// `POST /v2/conversations/{id}/auto-title` and `autoTitle` on create.
    #[serde(rename = "autoTitle")]
    pub(super) auto_title: u8,
}

#[derive(Debug, Serialize)]
pub(in crate::server) struct VersionPaths {
    pub(super) data_dir: String,
    pub(super) workspace_root: String,
    pub(super) workspace_roots: Vec<String>,
    /// Parent of the per-conversation folders of conversations started
    /// without a workspace; usable for discovery before the first one.
    pub(super) scratch_workspace_root: String,
    /// Client paths and their backend paths (`TODEX_AGENTD_PATH_MAPPINGS`).
    #[serde(rename = "pathMappings", skip_serializing_if = "Vec::is_empty")]
    pub(super) path_mappings: Vec<crate::config::PathMapping>,
    /// Where private conversations' folders live: `"memory"` (a RAM
    /// filesystem) or `"disk"` (the temp directory fallback), so a client
    /// can warn before starting one.
    #[serde(rename = "privateConversationStorage")]
    pub(super) private_conversation_storage: &'static str,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplaceWorkspacesRequest {
    pub(super) workspaces: Vec<WorkspaceRecord>,
    #[serde(default)]
    pub(super) workspace_tree: Option<crate::workspace_store::WorkspaceTreeSnapshot>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspacesResponse {
    pub(super) workspaces: Vec<WorkspaceRecord>,
    pub(super) updated_at: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) rejected: Vec<RejectedWorkspace>,
    /// Workspaces deleted on this backend; always present (possibly empty) so
    /// clients can tell a backend that reports deletions from an older one.
    pub(super) deleted: Vec<DeletedWorkspace>,
    /// Persisted sidebar BigWorkspace tree for the current tenant; always
    /// present (possibly `null`) so clients can distinguish a backend that
    /// supports tree sync from an older one.
    pub(super) workspace_tree: Option<crate::workspace_store::WorkspaceTreeSnapshot>,
}

/// A deleted workspace as clients see it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DeletedWorkspace {
    pub(super) id: String,
    pub(super) path: String,
    pub(super) deleted_at: u64,
}

pub(super) fn deleted_workspaces(
    tombstones: Vec<crate::workspace_store::WorkspaceTombstone>,
) -> Vec<DeletedWorkspace> {
    tombstones
        .into_iter()
        .map(|tombstone| DeletedWorkspace {
            id: tombstone.id,
            path: tombstone.path,
            deleted_at: tombstone.deleted_at,
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplaceKanbanTasksRequest {
    pub(super) tasks: Vec<crate::kanban_store::KanbanTaskRecord>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct KanbanTasksResponse {
    pub(super) tasks: Vec<crate::kanban_store::KanbanTaskRecord>,
    pub(super) updated_at: u64,
    /// Zone task schedules' wall-clock `at` is interpreted in.
    pub(super) time_zone: crate::kanban_scheduler::BackendTimeZone,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceEntriesQuery {
    pub(super) cwd: String,
    #[serde(default)]
    pub(super) query: Option<String>,
    #[serde(default)]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceDirectoriesQuery {
    #[serde(default)]
    pub(super) path: Option<String>,
    #[serde(default)]
    pub(super) limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CreateWorkspaceDirectoryRequest {
    pub(super) parent: String,
    pub(super) name: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkspaceFileQuery {
    pub(super) path: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SaveWorkspaceFileRequest {
    pub(super) path: String,
    pub(super) text: String,
    pub(super) expected_text: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceFileResponse {
    pub(super) name: String,
    pub(super) path: String,
    pub(super) mime_type: String,
    pub(super) size_bytes: u64,
    pub(super) text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) data_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct BrowserFetchRequest {
    pub(super) url: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BrowserFetchResponse {
    pub(super) url: String,
    pub(super) status: u16,
    pub(super) content_type: String,
    pub(super) body: String,
}

#[derive(Debug, Serialize)]
pub(super) struct WorkspaceEntriesResponse {
    pub(super) entries: Vec<WorkspaceEntry>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceDirectoriesResponse {
    pub(super) root: String,
    pub(super) roots: Vec<String>,
    pub(super) current: String,
    pub(super) parent: Option<String>,
    pub(super) entries: Vec<WorkspaceDirectory>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum WorkspaceEntryKind {
    Directory,
    File,
}

#[derive(Debug, Serialize)]
pub(super) struct WorkspaceEntry {
    pub(super) name: String,
    pub(super) path: String,
    pub(super) kind: WorkspaceEntryKind,
}

#[derive(Debug, Serialize)]
pub(super) struct WorkspaceDirectory {
    pub(super) name: String,
    pub(super) path: String,
    pub(super) kind: WorkspaceEntryKind,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateConversationRequest {
    #[serde(default)]
    pub(super) provider: Option<ProviderKind>,
    #[serde(default)]
    pub(super) workspace: Option<PathBuf>,
    /// Start without a workspace: the daemon creates a folder for the
    /// conversation under `<data_dir>/workspace`. Excludes `workspace`.
    #[serde(default)]
    pub(super) scratch_workspace: bool,
    #[serde(default)]
    pub(super) title: Option<String>,
    #[serde(default)]
    pub(super) provider_profile: Option<String>,
    /// Private (RAM-only) conversation; needs `workspace` and a provider
    /// listing `privateConversations`.
    #[serde(default)]
    pub(super) ephemeral: bool,
    /// When `true`, the initial title is a placeholder that may be replaced
    /// automatically by a provider-native or model-generated title.
    #[serde(default)]
    pub(super) auto_title: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct UpdateConversationRequest {
    #[serde(default)]
    pub(super) title: Option<String>,
    #[serde(default)]
    pub(super) archived: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplayQuery {
    #[serde(default)]
    pub(super) after_sequence: Option<u64>,
    /// Inclusive upper bound for reverse pagination: returns the newest events
    /// with `sequence <= beforeSequence`. Wins over `afterSequence`.
    #[serde(default)]
    pub(super) before_sequence: Option<u64>,
    #[serde(default)]
    pub(super) limit: Option<usize>,
    /// `summary` folds process-only events (tool calls, reasoning, status and
    /// progress chatter) down to classification metadata; clients fetch the
    /// full payloads for a sequence range on demand.
    #[serde(default)]
    pub(super) detail: Option<String>,
    /// History crypto version the client can decrypt (spec §5.4).
    #[serde(default)]
    pub(super) history_encryption: Option<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PromptSkillRequest {
    pub(super) resource_id: String,
    #[serde(default)]
    pub(super) name: Option<String>,
}

/// Prompt options shared across REST `POST /v2/conversations/{id}/prompts`,
/// WS `conversation.prompt`/`conversation.followUp`, and WS
/// `conversation.queue.add`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PromptOptions {
    #[serde(default)]
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) reasoning_effort: Option<String>,
    #[serde(default)]
    pub(super) skills: Vec<PromptSkillRequest>,
    #[serde(default)]
    pub(super) content: Vec<PromptContentRef>,
    #[serde(default)]
    pub(super) permission_mode: Option<String>,
    #[serde(default)]
    pub(super) work_mode: Option<String>,
    #[serde(default)]
    pub(super) permission_profile: Option<String>,
    #[serde(default)]
    pub(super) sandbox_mode: Option<String>,
    #[serde(default)]
    pub(super) approval_policy: Option<String>,
    /// Plan-mode Claude and Pi prompts: the settings to switch to once the plan is approved.
    #[serde(default)]
    pub(super) after_plan: Option<AfterPlan>,
    /// Implement-mode Claude prompts: the plan settings Claude switches to if
    /// it enters Plan mode on its own.
    #[serde(default)]
    pub(super) replan: Option<Replan>,
}

impl PromptOptions {
    pub(super) fn into_prompt(
        self,
        client_request_id: Option<String>,
        text: String,
    ) -> ConversationPrompt {
        ConversationPrompt {
            client_request_id,
            text,
            model: self.model,
            reasoning_effort: self.reasoning_effort,
            permission_mode: self.permission_mode,
            work_mode: self.work_mode,
            permission_profile: self.permission_profile,
            sandbox_mode: self.sandbox_mode,
            approval_policy: self.approval_policy,
            skills: prompt_skills(self.skills),
            content: self.content,
            after_plan: self.after_plan,
            replan: self.replan,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PromptRequest {
    #[serde(default)]
    pub(super) client_request_id: Option<String>,
    #[serde(default)]
    pub(super) text: String,
    #[serde(flatten)]
    pub(super) options: PromptOptions,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CatalogQuery {
    pub(super) provider: ProviderKind,
    pub(super) workspace: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateMcpRequest {
    pub(super) scope: crate::catalog::CatalogScope,
    pub(super) name: String,
    pub(super) config: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UpdateMcpRequest {
    pub(super) name: String,
    pub(super) config: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateSkillRequest {
    pub(super) source: String,
    pub(super) name: String,
    pub(super) content: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UpdateSkillRequest {
    pub(super) content: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplaceSkillBundleRequest {
    pub(super) files: Vec<crate::catalog::SkillBundleFile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateSkillBundleRequest {
    pub(super) source: String,
    pub(super) name: String,
    pub(super) files: Vec<crate::catalog::SkillBundleFile>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct V2Command {
    pub(super) id: String,
    #[serde(rename = "type")]
    pub(super) command_type: String,
    #[serde(default)]
    pub(super) payload: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SubscribeRequest {
    pub(super) conversation_id: String,
    #[serde(default)]
    pub(super) after_sequence: Option<u64>,
    /// Replay page size, not a cap.
    #[serde(default)]
    pub(super) limit: Option<usize>,
    /// `full` (default) or `summary`, folding backfilled process events like
    /// the HTTP `detail=summary`. Live events and gap recovery stay full.
    #[serde(default)]
    pub(super) detail: Option<String>,
    /// Maximum number of backfilled events. Omitted replays through the
    /// high-water mark.
    #[serde(default)]
    pub(super) backfill_limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UnsubscribeRequest {
    pub(super) conversation_id: String,
}

/// `conversation.schedule`: `at` is an RFC 3339 instant, or `null` to cancel.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ScheduleRequest {
    pub(super) conversation_id: String,
    pub(super) at: Option<jiff::Timestamp>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionResumeRequest {
    #[serde(default)]
    pub(super) session_cursors: std::collections::BTreeMap<String, u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WsConversationRequest {
    pub(super) conversation_id: String,
    #[serde(default)]
    pub(super) title: Option<String>,
    #[serde(default)]
    pub(super) text: Option<String>,
    #[serde(flatten)]
    pub(super) options: PromptOptions,
    /// Follow-up queue item id (`conversation.queue.*`); defaults to the command id.
    #[serde(default)]
    pub(super) item_id: Option<String>,
    /// `conversation.queue.add`: place the item ahead of the others.
    #[serde(default)]
    pub(super) front: bool,
    /// `conversation.queue.add`: queue the item and pause the queue (reason
    /// `user`) instead of starting it.
    #[serde(default)]
    pub(super) paused: bool,
    /// `conversation.retry` under history encryption: the decrypted text of
    /// the request being retried.
    #[serde(default)]
    pub(super) prompt: Option<String>,
    /// `conversation.cancel` / `interrupt` / `stop`: stop only this turn.
    #[serde(default)]
    pub(super) turn_id: Option<String>,
    /// `conversation.fork`: keep only the history through this finished
    /// turn, where the provider's `forkAt` control action allows it.
    #[serde(default)]
    pub(super) through_turn_id: Option<String>,
    /// `conversation.compact`: instructions for the summary, where the
    /// provider's `compactInstructions` capability allows them.
    #[serde(default)]
    pub(super) instructions: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WsMcpRequest {
    pub(super) conversation_id: String,
    #[serde(default)]
    pub(super) resource_id: Option<String>,
    #[serde(default)]
    pub(super) tool_name: Option<String>,
    #[serde(default)]
    pub(super) arguments: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WsPermissionRequest {
    pub(super) conversation_id: String,
    pub(super) permission_id: String,
    pub(super) decision: PermissionDecision,
}
