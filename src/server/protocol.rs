use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    codex_gateway::{CodexGatewayCursor, CodexGatewayEventRecord},
    event::EventRecord,
};

pub type CodexSessionId = String;

/// Mutating operations exposed by the HTTP Git API. The enum is deliberately
/// closed so callers cannot provide arbitrary Git subcommands or arguments.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum GitAction {
    Commit,
    CommitPush,
    Push,
    Initial,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl GitAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::CommitPush => "commit-push",
            Self::Push => "push",
            Self::Initial => "initial",
        }
    }

    pub fn is_push(&self) -> bool {
        matches!(self, Self::Push | Self::CommitPush)
    }
}

fn default_git_include_unstaged() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(not(unix), allow(dead_code))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitRunRequest {
    pub workspace_path: String,
    pub action: GitAction,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default = "default_git_include_unstaged")]
    pub include_unstaged: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitScanQuery {
    pub workspace_path: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitLogQuery {
    pub workspace_path: String,
    #[serde(default)]
    pub skip: u32,
    #[serde(default = "default_git_log_limit")]
    pub limit: u32,
}

fn default_git_log_limit() -> u32 {
    5
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitDiffQuery {
    pub workspace_path: String,
    /// One repository-relative file; absent for the whole-repository diff.
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitDiffResponse {
    pub repository_path: String,
    pub path: String,
    pub diff: String,
    pub truncated: bool,
    pub untracked: bool,
    /// Whole-repository diff only: the commit (or empty tree) compared against.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Whole-repository diff only: where [`Self::base`] came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<GitDiffBaseRef>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum GitDiffBaseRef {
    /// `git merge-base HEAD @{upstream}`: includes commits not yet pushed.
    Upstream,
    /// `HEAD`, when the branch has no upstream (or shares no history with it).
    Head,
    /// The empty tree, before the first commit.
    Empty,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitFileChange {
    pub path: String,
    pub status: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitRepositorySummary {
    pub path: String,
    pub name: String,
    pub branch: String,
    pub files: Vec<GitFileChange>,
    pub additions: u64,
    pub deletions: u64,
    pub initial_eligible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub files_truncated: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct GitScanResponse {
    pub repositories: Vec<GitRepositorySummary>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitRunResponse {
    pub repository_path: String,
    pub action: GitAction,
    pub output: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitOperationRequest {
    pub workspace_path: String,
    pub operation: GitOperation,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum GitOperation {
    CreatePr {
        title: String,
        body: String,
        base_branch: String,
        draft: bool,
        repository: String,
    },
    Init {},
    Push {},
    CreateBranch {
        branch_name: String,
        start_point: Option<String>,
    },
    SwitchBranch {
        branch_name: String,
    },
    CreateWorktree {
        path: String,
        branch_name: String,
        start_point: Option<String>,
    },
    RemoveWorktree {
        path: String,
    },
    ClosePr {},
    ReopenPr {},
    DraftPr {},
    ReadyPr {},
    MergePr {
        method: String,
        head_sha: String,
    },
    EnablePrAutoMerge {
        method: String,
    },
    DisablePrAutoMerge {},
}

impl GitOperation {
    pub fn action(&self) -> &'static str {
        match self {
            Self::CreatePr { .. } => "create-pr",
            Self::Init {} => "init",
            Self::Push {} => "push",
            Self::CreateBranch { .. } => "create-branch",
            Self::SwitchBranch { .. } => "switch-branch",
            Self::CreateWorktree { .. } => "create-worktree",
            Self::RemoveWorktree { .. } => "remove-worktree",
            Self::ClosePr {} => "close-pr",
            Self::ReopenPr {} => "reopen-pr",
            Self::DraftPr {} => "draft-pr",
            Self::ReadyPr {} => "ready-pr",
            Self::MergePr { .. } => "merge-pr",
            Self::EnablePrAutoMerge { .. } => "enable-pr-auto-merge",
            Self::DisablePrAutoMerge {} => "disable-pr-auto-merge",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStatusResponse {
    pub repository_path: String,
    pub initialized: bool,
    pub branch: Option<String>,
    pub worktree_kind: Option<GitWorktreeKind>,
    pub changed_files: u64,
    pub additions: u64,
    pub deletions: u64,
    pub stats_truncated: bool,
    /// Upstream of the current branch (e.g. `origin/main`); null when the
    /// branch has none or HEAD is detached.
    pub upstream: Option<String>,
    /// Commits not on the upstream, or on no remote when there is no upstream;
    /// null without remotes or before the first commit.
    pub ahead: Option<u64>,
    /// Upstream commits missing locally; null without an upstream.
    pub behind: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitLogResponse {
    pub repository_path: String,
    pub initialized: bool,
    pub commits: Vec<GitLogCommit>,
    pub has_more: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitLogCommit {
    pub sha: String,
    pub subject: String,
    pub author_name: String,
    /// Unix seconds.
    pub authored_at: i64,
    /// False when the commit is not on the push base yet; null when there is
    /// no remote to compare with or the unpushed set was too large to list.
    pub pushed: Option<bool>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GitWorktreeKind {
    Main,
    Linked,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitWorkspaceResponse {
    pub repository_path: String,
    pub initialized: bool,
    pub current_branch: String,
    pub branches: Vec<GitBranch>,
    pub worktrees: Vec<GitWorktree>,
    pub dirty: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitBranch {
    pub name: String,
    pub current: bool,
    pub remote: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitWorktree {
    pub path: String,
    pub branch: String,
    pub current: bool,
    pub main: bool,
    pub locked: bool,
    pub dirty: bool,
    pub accessible: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitOperationResponse {
    pub repository_path: String,
    pub action: String,
    pub output: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitPullRequestResponse {
    pub repository_path: String,
    pub initialized: bool,
    pub branch: String,
    pub pull_request: Option<GitPullRequest>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitPullRequest {
    pub number: u64,
    pub title: String,
    pub url: String,
    /// `open`, `closed`, or `merged`.
    pub state: String,
    pub draft: bool,
    pub head_ref: String,
    pub base_ref: String,
    pub head_sha: String,
    /// `mergeable`, `unmergeable`, or `unknown` while GitHub computes it.
    pub mergeable: String,
    pub merge_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_merge_method: Option<String>,
    pub reviews: GitPullRequestReviews,
    pub checks: GitPullRequestChecks,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitPullRequestReviews {
    pub approved: u64,
    pub changes_requested: u64,
    pub commented: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitPullRequestChecks {
    pub passing: u64,
    pub failing: u64,
    pub pending: u64,
}

/// Query for the GitHub list pages (`/v2/git/pull-requests`, `/issues`, `/runs`).
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubListQuery {
    pub workspace_path: String,
    /// `open` (default), `closed` or `all`; ignored by `/runs`.
    #[serde(default)]
    pub state: Option<String>,
    /// `/runs` only: limit to one branch.
    #[serde(default)]
    pub branch: Option<String>,
    /// `/runs` only: limit to one head commit.
    #[serde(default)]
    pub head_sha: Option<String>,
    /// Opaque `nextCursor` from the previous page.
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubListResponse<T> {
    pub repository_path: String,
    pub initialized: bool,
    /// `host/owner/repo`, empty when not a repository.
    pub repository: String,
    /// Current local branch, empty when detached or not a repository.
    pub branch: String,
    pub items: Vec<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitHubLabel {
    pub name: String,
    /// Six hex digits without `#`.
    pub color: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubPullRequestItem {
    pub number: u64,
    pub title: String,
    pub url: String,
    /// `open`, `closed` or `merged`.
    pub state: String,
    pub draft: bool,
    pub author: String,
    pub head_ref: String,
    pub base_ref: String,
    pub updated_at: String,
    pub comments: u64,
    pub labels: Vec<GitHubLabel>,
    /// `approved`, `changes_requested` or `review_required`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_decision: Option<String>,
    /// Head commit check rollup: `success`, `failure`, `pending`, `error` or `expected`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubIssueItem {
    pub number: u64,
    pub title: String,
    pub url: String,
    /// `open` or `closed`.
    pub state: String,
    /// `completed`, `not_planned`, `reopened` or `duplicate`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_reason: Option<String>,
    pub author: String,
    pub updated_at: String,
    pub comments: u64,
    pub labels: Vec<GitHubLabel>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubRunItem {
    pub id: u64,
    pub run_number: u64,
    pub workflow: String,
    pub title: String,
    pub event: String,
    pub branch: String,
    pub head_sha: String,
    /// GitHub run status (`queued`, `in_progress`, `completed`, …).
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<String>,
    pub url: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ClientMessage {
    pub id: String,
    #[serde(flatten)]
    pub kind: ClientMessageKind,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ClientMessageKind {
    #[serde(rename = "codex.gateway.control")]
    CodexGatewayControl(CodexGatewayControlRequest),
    #[serde(rename = "codex.local.start")]
    CodexLocalStart(CodexLocalStartRequest),
    #[serde(rename = "codex.local.status")]
    CodexLocalStatus(CodexLocalSessionRequest),
    #[serde(rename = "codex.local.stop")]
    CodexLocalStop(CodexLocalStopRequest),
    #[serde(rename = "codex.local.turn")]
    // Boxed: by far the largest request, and every message carries the enum.
    CodexLocalTurn(Box<CodexLocalTurnRequest>),
    #[serde(rename = "codex.local.input")]
    CodexLocalInput(CodexLocalInputRequest),
    #[serde(rename = "codex.local.steer")]
    CodexLocalSteer(CodexLocalSteerRequest),
    #[serde(rename = "codex.local.interrupt")]
    CodexLocalInterrupt(CodexLocalInterruptRequest),
    #[serde(rename = "codex.local.approval.respond")]
    CodexLocalApprovalRespond(CodexLocalApprovalRespondRequest),
    #[serde(rename = "codex.local.request")]
    CodexLocalRequest(CodexLocalRequestRequest),
    #[serde(rename = "codex.local.replay")]
    CodexLocalReplay(CodexLocalReplayRequest),
    #[serde(rename = "codex.local.attach")]
    CodexLocalAttach(CodexLocalAttachRequest),
    #[serde(rename = "codex.local.snapshot")]
    CodexLocalSnapshot(CodexLocalSnapshotRequest),
    #[serde(rename = "codex.local.unsupported")]
    CodexLocalUnsupported(CodexLocalUnsupportedRequest),
    #[serde(rename = "terminal.start")]
    TerminalStart(TerminalStartRequest),
    #[serde(rename = "terminal.input")]
    TerminalInput(TerminalInputRequest),
    #[serde(rename = "terminal.stop")]
    TerminalStop(TerminalStopRequest),
    #[serde(rename = "terminal.resize")]
    TerminalResize(TerminalResizeRequest),
    #[serde(rename = "terminal.status")]
    TerminalStatus(TerminalStatusRequest),
    #[serde(rename = "terminal.attach")]
    TerminalAttach(TerminalAttachRequest),
    #[serde(rename = "terminal.clear")]
    TerminalClear(TerminalClearRequest),
    #[serde(rename = "terminal.pause")]
    TerminalPause(TerminalPauseRequest),
    #[serde(rename = "codex.thread.start")]
    CodexThreadStart(CodexLifecycleRequest),
    #[serde(rename = "codex.turn.start")]
    CodexTurnStart(CodexLifecycleRequest),
    #[serde(rename = "codex.turn.steer")]
    CodexTurnSteer(CodexLifecycleRequest),
    #[serde(rename = "codex.turn.interrupt")]
    CodexTurnInterrupt(CodexLifecycleRequest),
    #[serde(rename = "codex.mcp.server.listStatus")]
    CodexMcpServerListStatus(CodexLifecycleRequest),
    #[serde(rename = "codex.mcp.resource.read")]
    CodexMcpResourceRead(CodexLifecycleRequest),
    #[serde(rename = "codex.mcp.tool.call")]
    CodexMcpToolCall(CodexLifecycleRequest),
    #[serde(rename = "codex.mcp.server.refresh")]
    CodexMcpServerRefresh(CodexLifecycleRequest),
    #[serde(rename = "codex.mcp.oauth.login")]
    CodexMcpOauthLogin(CodexLifecycleRequest),
    #[serde(rename = "codex.mcp.elicitation.respond")]
    CodexMcpElicitationRespond(CodexLifecycleRequest),
    #[serde(rename = "codex.cloudTask.create")]
    CodexCloudTaskCreate(CodexCloudTaskCreateRequest),
    #[serde(rename = "codex.cloudTask.list")]
    CodexCloudTaskList(CodexCloudTaskListRequest),
    #[serde(rename = "codex.cloudTask.getSummary")]
    CodexCloudTaskGetSummary(CodexCloudTaskIdRequest),
    #[serde(rename = "codex.cloudTask.getDiff")]
    CodexCloudTaskGetDiff(CodexCloudTaskIdRequest),
    #[serde(rename = "codex.cloudTask.getMessages")]
    CodexCloudTaskGetMessages(CodexCloudTaskIdRequest),
    #[serde(rename = "codex.cloudTask.getText")]
    CodexCloudTaskGetText(CodexCloudTaskIdRequest),
    #[serde(rename = "codex.cloudTask.listSiblingAttempts")]
    CodexCloudTaskListSiblingAttempts(CodexCloudTaskSiblingAttemptsRequest),
    #[serde(rename = "codex.cloudTask.applyPreflight")]
    CodexCloudTaskApplyPreflight(CodexCloudTaskApplyRequest),
    #[serde(rename = "codex.cloudTask.apply")]
    CodexCloudTaskApply(CodexCloudTaskApplyRequest),
}

#[derive(Clone, Debug, Deserialize)]
pub struct CodexGatewayControlRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub action: CodexGatewayAction,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalStartRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub cwd: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub approval_policy: Option<String>,
    #[serde(default)]
    pub sandbox_mode: Option<String>,
    #[serde(default)]
    pub config_overrides: Value,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalSessionRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalStopRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalTurnRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub thread_id: String,
    pub input: Value,
    #[serde(default)]
    pub approvals_reviewer: Option<String>,
    #[serde(default)]
    pub approval_policy: Option<Value>,
    #[serde(default)]
    pub sandbox_policy: Option<Value>,
    #[serde(default)]
    pub service_tier: Option<Value>,
    #[serde(default)]
    pub collaboration_mode: Option<Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalInputRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub thread_id: String,
    pub turn_id: String,
    pub input: Value,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalSteerRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub thread_id: String,
    pub turn_id: String,
    pub input: Value,
    #[serde(default)]
    pub expected_turn_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalInterruptRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub thread_id: String,
    #[serde(default)]
    pub turn_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalApprovalRespondRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub request_id: String,
    pub response_type: String,
    pub response: Value,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalRequestRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalReplayRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    #[serde(default)]
    pub after_cursor: Option<CodexGatewayCursor>,
    #[serde(default = "default_codex_local_replay_limit")]
    pub limit: usize,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalAttachRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    #[serde(default)]
    pub after_cursor: Option<CodexGatewayCursor>,
    #[serde(default = "default_codex_local_replay_limit")]
    pub replay_limit: usize,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalSnapshotRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    #[serde(default = "default_codex_local_snapshot_max_bytes")]
    pub max_bytes: usize,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct CodexLocalUnsupportedRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub operation: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct TerminalStartRequest {
    #[serde(default)]
    pub terminal_id: Option<String>,
    pub tenant_id: String,
    #[serde(default)]
    pub workspace_id: Option<String>,
    /// Required for local shells; ignored when `ssh` is set.
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub rows: Option<u16>,
    #[serde(default)]
    pub cols: Option<u16>,
    /// Connect to a configured SSH host instead of starting a local shell.
    #[serde(default)]
    pub ssh: Option<TerminalSshTarget>,
    /// Load the TodeX shell integration into a local bash, zsh or fish.
    #[serde(default)]
    pub shell_integration: bool,
    /// `1`: this connection follows terminal flow control (`terminalFlow`)
    /// and needs no `terminal.input.accepted`.
    #[serde(default)]
    pub flow: Option<u8>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalSshTarget {
    pub host: String,
    /// Answers the host's password prompt once; never stored or logged.
    #[serde(default)]
    pub password: Option<String>,
}

impl std::fmt::Debug for TerminalSshTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalSshTarget")
            .field("host", &self.host)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct TerminalInputRequest {
    pub terminal_id: String,
    pub tenant_id: String,
    pub data: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct TerminalStopRequest {
    pub terminal_id: String,
    pub tenant_id: String,
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct TerminalResizeRequest {
    pub terminal_id: String,
    pub tenant_id: String,
    #[serde(default)]
    pub rows: Option<u16>,
    #[serde(default)]
    pub cols: Option<u16>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalAttachRequest {
    pub terminal_id: String,
    pub tenant_id: String,
    /// Last output `seq` the client holds; absent for the whole retained tail.
    #[serde(default)]
    pub since: Option<u64>,
    #[serde(default)]
    pub rows: Option<u16>,
    #[serde(default)]
    pub cols: Option<u16>,
    /// As on `terminal.start`.
    #[serde(default)]
    pub flow: Option<u8>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalClearRequest {
    pub terminal_id: String,
    pub tenant_id: String,
}

/// Stops this connection's `terminal.output` for the terminal until its next
/// `terminal.attach` (or `terminal.start`) for it: a client that fell behind
/// skips ahead to a snapshot instead of receiving what it would drop.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalPauseRequest {
    pub terminal_id: String,
    pub tenant_id: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct TerminalStatusRequest {
    pub tenant_id: String,
    #[serde(default)]
    pub terminal_id: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub struct CodexLifecycleRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub struct CodexCloudTaskCreateRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub env_id: String,
    pub prompt: String,
    pub git_ref: String,
    #[serde(default)]
    pub qa_mode: bool,
    #[serde(default = "default_best_of_n")]
    pub best_of_n: usize,
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub struct CodexCloudTaskListRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    #[serde(default)]
    pub env: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub struct CodexCloudTaskIdRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub task_id: String,
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub struct CodexCloudTaskSiblingAttemptsRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub task_id: String,
    pub turn_id: String,
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub struct CodexCloudTaskApplyRequest {
    pub codex_session_id: CodexSessionId,
    pub tenant_id: String,
    pub task_id: String,
    #[serde(default)]
    pub diff_override: Option<String>,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub attempt_placement: Option<i64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CodexGatewayAction {
    Control,
    Approval,
    Replay,
    ThreadStart,
    TurnStart,
    TurnSteer,
    TurnInterrupt,
    CloudTaskCreate,
    CloudTaskList,
    CloudTaskGetSummary,
    CloudTaskGetDiff,
    CloudTaskGetMessages,
    CloudTaskGetText,
    CloudTaskListSiblingAttempts,
    CloudTaskApplyPreflight,
    CloudTaskApply,
    McpServerListStatus,
    McpResourceRead,
    McpToolCall,
    McpServerRefresh,
    McpOauthLogin,
    McpElicitationRespond,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CodexLocalErrorCode {
    MissingBinary,
    PermissionDenied,
    InvalidCwd,
    StartupTimeout,
    MalformedEvent,
    UnsupportedAction,
    UnsupportedLocal,
    SessionBusy,
    AdapterCrash,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CodexLocalErrorPayload {
    pub code: CodexLocalErrorCode,
    pub message: String,
    pub codex_session_id: CodexSessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_request_id: Option<String>,
}

fn default_codex_local_replay_limit() -> usize {
    200
}

fn default_codex_local_snapshot_max_bytes() -> usize {
    65_536
}

fn default_best_of_n() -> usize {
    1
}

#[derive(Clone, Debug, Serialize)]
pub struct ServerEvent {
    pub event_id: String,
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<CodexGatewayCursor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    pub payload: Value,
}

impl From<EventRecord> for ServerEvent {
    fn from(record: EventRecord) -> Self {
        Self {
            event_id: record.event_id,
            event_type: record.event_type,
            cursor: None,
            codex_session_id: None,
            codex_thread_id: None,
            codex_turn_id: None,
            workspace_id: record.workspace_id,
            window_id: record.window_id,
            pane_id: record.pane_id,
            payload: record.payload,
        }
    }
}

impl From<CodexGatewayEventRecord> for ServerEvent {
    fn from(record: CodexGatewayEventRecord) -> Self {
        Self {
            event_id: record.event_id,
            event_type: record.event_type,
            cursor: Some(record.cursor),
            codex_session_id: Some(record.session_id),
            codex_thread_id: record.codex_thread_id,
            codex_turn_id: record.codex_turn_id,
            workspace_id: None,
            window_id: None,
            pane_id: None,
            payload: record.payload,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::{ClientMessage, ClientMessageKind, CodexLocalErrorCode, CodexLocalErrorPayload};

    fn parse_message(value: Value) -> ClientMessage {
        serde_json::from_value(value).expect("client message should deserialize")
    }

    #[test]
    fn codex_local_start_status_stop_json_deserializes() {
        let start = parse_message(json!({
            "id": "local-start-1",
            "type": "codex.local.start",
            "payload": {
                "codexSessionId": "cdxs_local",
                "tenantId": "local",
                "cwd": "/tmp/project",
                "model": "gpt-5.5",
                "approvalPolicy": "on-request",
                "sandboxMode": "workspace-write",
                "configOverrides": { "reasoningEffort": "high" }
            }
        }));
        match start.kind {
            ClientMessageKind::CodexLocalStart(payload) => {
                assert_eq!(payload.codex_session_id, "cdxs_local");
                assert_eq!(payload.tenant_id, "local");
                assert_eq!(payload.cwd, "/tmp/project");
                assert_eq!(payload.model.as_deref(), Some("gpt-5.5"));
                assert_eq!(payload.config_overrides["reasoningEffort"], "high");
            }
            other => panic!("unexpected message kind: {other:?}"),
        }

        let status = parse_message(json!({
            "id": "local-status-1",
            "type": "codex.local.status",
            "payload": { "codexSessionId": "cdxs_local", "tenantId": "local" }
        }));
        assert!(matches!(
            status.kind,
            ClientMessageKind::CodexLocalStatus(_)
        ));

        let stop = parse_message(json!({
            "id": "local-stop-1",
            "type": "codex.local.stop",
            "payload": { "codexSessionId": "cdxs_local", "tenantId": "local", "force": true }
        }));
        match stop.kind {
            ClientMessageKind::CodexLocalStop(payload) => assert!(payload.force),
            other => panic!("unexpected message kind: {other:?}"),
        }
    }

    #[test]
    fn codex_local_turn_input_steer_interrupt_json_deserializes() {
        let turn = parse_message(json!({
            "id": "local-turn-1",
            "type": "codex.local.turn",
            "payload": {
                "codexSessionId": "cdxs_local",
                "tenantId": "local",
                "threadId": "thread-1",
                "input": [{ "type": "text", "text": "hello" }],
                "collaborationMode": { "mode": "plan", "settings": { "model": "mock" } }
            }
        }));
        match turn.kind {
            ClientMessageKind::CodexLocalTurn(payload) => {
                assert_eq!(payload.thread_id, "thread-1");
                assert_eq!(payload.input[0]["text"], "hello");
                assert_eq!(payload.collaboration_mode.unwrap()["mode"], "plan");
            }
            other => panic!("unexpected message kind: {other:?}"),
        }

        let input = parse_message(json!({
            "id": "local-input-1",
            "type": "codex.local.input",
            "payload": {
                "codexSessionId": "cdxs_local",
                "tenantId": "local",
                "threadId": "thread-1",
                "turnId": "turn-1",
                "input": [{ "type": "text", "text": "continue" }]
            }
        }));
        assert!(matches!(input.kind, ClientMessageKind::CodexLocalInput(_)));

        let steer = parse_message(json!({
            "id": "local-steer-1",
            "type": "codex.local.steer",
            "payload": {
                "codexSessionId": "cdxs_local",
                "tenantId": "local",
                "threadId": "thread-1",
                "turnId": "turn-1",
                "expectedTurnId": "turn-1",
                "input": [{ "type": "text", "text": "adjust" }]
            }
        }));
        match steer.kind {
            ClientMessageKind::CodexLocalSteer(payload) => {
                assert_eq!(payload.turn_id, "turn-1");
                assert_eq!(payload.expected_turn_id.as_deref(), Some("turn-1"));
            }
            other => panic!("unexpected message kind: {other:?}"),
        }

        let interrupt = parse_message(json!({
            "id": "local-interrupt-1",
            "type": "codex.local.interrupt",
            "payload": {
                "codexSessionId": "cdxs_local",
                "tenantId": "local",
                "threadId": "thread-1",
                "turnId": "turn-1"
            }
        }));
        assert!(matches!(
            interrupt.kind,
            ClientMessageKind::CodexLocalInterrupt(_)
        ));
    }

    #[test]
    fn codex_local_approval_replay_attach_snapshot_and_unsupported_json_deserializes() {
        let approval = parse_message(json!({
            "id": "local-approval-1",
            "type": "codex.local.approval.respond",
            "payload": {
                "codexSessionId": "cdxs_local",
                "tenantId": "local",
                "requestId": "approval-1",
                "responseType": "codex.approval.commandExecution.respond",
                "response": { "decision": "accepted" }
            }
        }));
        match approval.kind {
            ClientMessageKind::CodexLocalApprovalRespond(payload) => {
                assert_eq!(payload.request_id, "approval-1");
                assert_eq!(payload.response["decision"], "accepted");
            }
            other => panic!("unexpected message kind: {other:?}"),
        }

        let replay = parse_message(json!({
            "id": "local-replay-1",
            "type": "codex.local.replay",
            "payload": { "codexSessionId": "cdxs_local", "tenantId": "local", "afterCursor": 7, "limit": 25 }
        }));
        match replay.kind {
            ClientMessageKind::CodexLocalReplay(payload) => {
                assert_eq!(payload.after_cursor, Some(7));
                assert_eq!(payload.limit, 25);
            }
            other => panic!("unexpected message kind: {other:?}"),
        }

        let attach = parse_message(json!({
            "id": "local-attach-1",
            "type": "codex.local.attach",
            "payload": { "codexSessionId": "cdxs_local", "tenantId": "local" }
        }));
        match attach.kind {
            ClientMessageKind::CodexLocalAttach(payload) => assert_eq!(payload.replay_limit, 200),
            other => panic!("unexpected message kind: {other:?}"),
        }

        let snapshot = parse_message(json!({
            "id": "local-snapshot-1",
            "type": "codex.local.snapshot",
            "payload": {
                "codexSessionId": "cdxs_local",
                "tenantId": "local",
                "maxBytes": 4096
            }
        }));
        match snapshot.kind {
            ClientMessageKind::CodexLocalSnapshot(payload) => {
                assert_eq!(payload.max_bytes, 4096);
            }
            other => panic!("unexpected message kind: {other:?}"),
        }

        let unsupported = parse_message(json!({
            "id": "local-unsupported-1",
            "type": "codex.local.unsupported",
            "payload": {
                "codexSessionId": "cdxs_local",
                "tenantId": "local",
                "operation": "codex.cloudTask.create",
                "reason": "cloud tasks are excluded from local Codex CLI control"
            }
        }));
        match unsupported.kind {
            ClientMessageKind::CodexLocalUnsupported(payload) => {
                assert_eq!(payload.operation, "codex.cloudTask.create");
                assert!(payload.reason.unwrap().contains("excluded"));
            }
            other => panic!("unexpected message kind: {other:?}"),
        }
    }

    #[test]
    fn codex_local_unknown_cloud_task_request_fails_closed() {
        let result = serde_json::from_value::<ClientMessage>(json!({
            "id": "local-cloud-task-1",
            "type": "codex.local.cloudTask.create",
            "payload": {
                "codexSessionId": "cdxs_local",
                "tenantId": "local",
                "prompt": "do cloud work"
            }
        }));

        assert!(result.is_err());
    }

    #[test]
    fn terminal_control_json_deserializes() {
        let start = parse_message(json!({
            "id": "terminal-start-1",
            "type": "terminal.start",
            "payload": {
                "terminalId": "term-1",
                "tenantId": "local",
                "workspaceId": "workspace-1",
                "cwd": "/tmp/project",
                "shell": "/bin/sh",
                "rows": 30,
                "cols": 100
            }
        }));
        match start.kind {
            ClientMessageKind::TerminalStart(payload) => {
                assert_eq!(payload.terminal_id.as_deref(), Some("term-1"));
                assert_eq!(payload.tenant_id, "local");
                assert_eq!(payload.workspace_id.as_deref(), Some("workspace-1"));
                assert_eq!(payload.cwd, "/tmp/project");
                assert_eq!(payload.rows, Some(30));
                assert_eq!(payload.cols, Some(100));
            }
            other => panic!("unexpected message kind: {other:?}"),
        }

        let input = parse_message(json!({
            "id": "terminal-input-1",
            "type": "terminal.input",
            "payload": {
                "terminalId": "term-1",
                "tenantId": "local",
                "data": "pwd\n"
            }
        }));
        assert!(matches!(input.kind, ClientMessageKind::TerminalInput(_)));

        let resize = parse_message(json!({
            "id": "terminal-resize-1",
            "type": "terminal.resize",
            "payload": {
                "terminalId": "term-1",
                "tenantId": "local",
                "rows": 40,
                "cols": 120
            }
        }));
        assert!(matches!(resize.kind, ClientMessageKind::TerminalResize(_)));

        let status = parse_message(json!({
            "id": "terminal-status-1",
            "type": "terminal.status",
            "payload": {
                "tenantId": "local",
                "terminalId": "term-1"
            }
        }));
        assert!(matches!(status.kind, ClientMessageKind::TerminalStatus(_)));

        let stop = parse_message(json!({
            "id": "terminal-stop-1",
            "type": "terminal.stop",
            "payload": {
                "terminalId": "term-1",
                "tenantId": "local",
                "force": true
            }
        }));
        match stop.kind {
            ClientMessageKind::TerminalStop(payload) => assert!(payload.force),
            other => panic!("unexpected message kind: {other:?}"),
        }

        let attach = parse_message(json!({
            "id": "terminal-attach-1",
            "type": "terminal.attach",
            "payload": {
                "terminalId": "term-1",
                "tenantId": "local",
                "since": 42,
                "rows": 30
            }
        }));
        match attach.kind {
            ClientMessageKind::TerminalAttach(payload) => {
                assert_eq!(payload.since, Some(42));
                assert_eq!(payload.rows, Some(30));
                assert_eq!(payload.cols, None);
            }
            other => panic!("unexpected message kind: {other:?}"),
        }

        let clear = parse_message(json!({
            "id": "terminal-clear-1",
            "type": "terminal.clear",
            "payload": { "terminalId": "term-1", "tenantId": "local" }
        }));
        assert!(matches!(clear.kind, ClientMessageKind::TerminalClear(_)));

        let pause = parse_message(json!({
            "id": "terminal-pause-1",
            "type": "terminal.pause",
            "payload": { "terminalId": "term-1", "tenantId": "local" }
        }));
        match pause.kind {
            ClientMessageKind::TerminalPause(payload) => assert_eq!(payload.terminal_id, "term-1"),
            other => panic!("unexpected message kind: {other:?}"),
        }

        let flow_attach = parse_message(json!({
            "id": "terminal-attach-2",
            "type": "terminal.attach",
            "payload": { "terminalId": "term-1", "tenantId": "local", "flow": 1 }
        }));
        match flow_attach.kind {
            ClientMessageKind::TerminalAttach(payload) => assert_eq!(payload.flow, Some(1)),
            other => panic!("unexpected message kind: {other:?}"),
        }
    }

    #[test]
    fn codex_local_external_fields_are_camel_case_only() {
        let result = serde_json::from_value::<ClientMessage>(json!({
            "id": "local-start-snake-case",
            "type": "codex.local.start",
            "payload": {
                "codex_session_id": "cdxs_local",
                "tenant_id": "local",
                "cwd": "/tmp/project"
            }
        }));

        assert!(result.is_err());
    }

    #[test]
    fn codex_local_error_payload_serializes_stable_codes_and_correlation() {
        let payload = CodexLocalErrorPayload {
            code: CodexLocalErrorCode::SessionBusy,
            message: "local Codex session already has an in-flight command".to_string(),
            codex_session_id: "cdxs_local".to_string(),
            request_id: Some("turn-2".to_string()),
            operation: Some("codex.local.turn".to_string()),
            upstream_request_id: Some("jsonrpc-42".to_string()),
        };

        let value = serde_json::to_value(payload).unwrap();

        assert_eq!(value["code"], "SESSION_BUSY");
        assert_eq!(value["codexSessionId"], "cdxs_local");
        assert_eq!(value["requestId"], "turn-2");
        assert_eq!(value["operation"], "codex.local.turn");
        assert_eq!(value["upstreamRequestId"], "jsonrpc-42");
    }
}
