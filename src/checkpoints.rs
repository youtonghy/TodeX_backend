//! Per-turn workspace checkpoints (docs/API.md, "Checkpoints").
//!
//! After each turn the conversation's workspace is snapshotted into a shadow
//! Git repository under `<data_dir>/checkpoints/<workspace id>.git`, never
//! into the user's own `.git`. The shadow repository's work tree is the
//! workspace (`GIT_DIR` + `GIT_WORK_TREE`) and its index persists between
//! snapshots, so after the first one only changed files are hashed.
//!
//! Each snapshot is a parentless commit whose tree is the workspace at that
//! moment, kept by a hidden ref:
//!
//! - `refs/todex/checkpoints/<conversation>/base`: before the first turn;
//! - `refs/todex/checkpoints/<conversation>/turn/<turn id>`: after a turn;
//! - `refs/todex/checkpoints/<conversation>/undo/<undo id>`: before a rollback.
//!
//! The commit message is one line of JSON ([`CommitMeta`]).
//!
//! Git runs without system or global configuration, hooks, filters or line
//! ending conversion (`info/attributes` unsets them), so a restore writes
//! back exactly the bytes that were snapshotted. Ignored files (`.gitignore`
//! and [`BUILTIN_EXCLUDES`]), files over the size limit and nested
//! repositories are left out of snapshots, and a restore never touches them.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use uuid::Uuid;

use crate::{
    config::{CheckpointConfig, Config},
    error::AppError,
    external_command::{self, CommandLimits, ExternalCommandError},
    time::TimestampExt,
};

const REF_ROOT: &str = "refs/todex/checkpoints";
/// Per git command after a turn, on rollback and in maintenance.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// Per git command of the snapshot taken before a conversation's first turn,
/// which delays that turn.
const BASELINE_TIMEOUT: Duration = Duration::from_secs(15);
const GIT_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;
/// Changed paths one snapshot may stage; a larger change set (usually an
/// unignored dependency or build tree) gives up the snapshot.
const MAX_SNAPSHOT_FILES: usize = 50_000;
/// Bytes of changed files one snapshot may stage.
const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;
/// Undo checkpoints kept per conversation.
const KEEP_UNDO: usize = 5;
/// Skipped paths recorded in a checkpoint and returned by a preview.
const SKIPPED_LISTED: usize = 200;
/// Changed paths returned by a preview.
const PREVIEW_CHANGES: usize = 500;
/// How often idle shadow repositories are compacted and orphans removed.
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// Left out of every snapshot, on top of the workspace's own `.gitignore`.
const BUILTIN_EXCLUDES: &str = "\
node_modules/
.venv/
venv/
__pycache__/
.mypy_cache/
.pytest_cache/
.tox/
target/
dist/
.next/
.nuxt/
.turbo/
.gradle/
.cache/
.DS_Store
*.gguf
*.safetensors
*.onnx
*.ckpt
*.pth
";
/// Highest-precedence attributes: no filter, conversion or keyword expansion.
const NEUTRAL_ATTRIBUTES: &str =
    "* -text -ident -filter -working-tree-encoding -export-subst -crlf\n";
/// Path of the workspace a shadow repository belongs to, inside it.
const WORKSPACE_FILE: &str = "todex-workspace";

/// What a checkpoint id names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CheckpointId {
    Base,
    Turn(String),
    Undo(String),
}

impl CheckpointId {
    /// `base`, a turn id (`turn_…`) or an undo id (`undo_…`).
    pub(crate) fn parse(id: &str) -> Result<Self, AppError> {
        if id == "base" {
            return Ok(Self::Base);
        }
        if !valid_segment(id) {
            return Err(AppError::InvalidRequest(format!(
                "invalid checkpoint id: {id}"
            )));
        }
        if id.starts_with("undo_") {
            Ok(Self::Undo(id.to_owned()))
        } else if id.starts_with("turn_") {
            Ok(Self::Turn(id.to_owned()))
        } else {
            Err(AppError::InvalidRequest(format!(
                "invalid checkpoint id: {id}"
            )))
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Base => "base",
            Self::Turn(id) | Self::Undo(id) => id,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Turn(_) => "turn",
            Self::Undo(_) => "undo",
        }
    }

    fn ref_name(&self, conversation_id: &str) -> String {
        match self {
            Self::Base => format!("{REF_ROOT}/{conversation_id}/base"),
            Self::Turn(id) => format!("{REF_ROOT}/{conversation_id}/turn/{id}"),
            Self::Undo(id) => format!("{REF_ROOT}/{conversation_id}/undo/{id}"),
        }
    }

    fn from_ref(conversation_id: &str, name: &str) -> Option<Self> {
        let rest = name.strip_prefix(&format!("{REF_ROOT}/{conversation_id}/"))?;
        match rest.split_once('/') {
            None if rest == "base" => Some(Self::Base),
            Some(("turn", id)) if valid_segment(id) => Some(Self::Turn(id.to_owned())),
            Some(("undo", id)) if valid_segment(id) => Some(Self::Undo(id.to_owned())),
            _ => None,
        }
    }
}

/// Ids are used in ref names: ASCII letters, digits, `_` and `-` only.
fn valid_segment(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// A file a snapshot left out.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SkippedFile {
    pub path: String,
    /// `tooLarge` or `nestedRepository`.
    pub reason: String,
}

/// The one-line JSON message of a checkpoint commit.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CommitMeta {
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal: Option<String>,
    #[serde(default)]
    skipped: Vec<SkippedFile>,
    #[serde(default)]
    skipped_count: usize,
}

/// A checkpoint as listed by `GET /v2/conversations/{id}/checkpoints`.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckpointInfo {
    pub checkpoint_id: String,
    /// `base`, `turn` or `undo`.
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub created_at: String,
    /// Terminal event of the turn (`turn.completed`, …), for turn checkpoints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    pub skipped_count: usize,
    #[serde(skip)]
    created_at_ms: i64,
}

/// One path a rollback changes.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileChange {
    pub path: String,
    /// `restore` (missing now), `modify` or `delete` (absent at the checkpoint).
    pub change: &'static str,
}

/// What rolling back to a checkpoint would change.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChangeSet {
    pub changes: Vec<FileChange>,
    pub total_changes: usize,
    /// Files present now that are not in snapshots: a rollback leaves them.
    pub skipped: Vec<SkippedFile>,
    pub skipped_count: usize,
}

/// A rollback whose current state is saved (as the undo checkpoint) and
/// whose changes are known, holding the workspace's checkpoint lock until
/// it is applied or dropped.
pub(crate) struct PreparedRestore {
    _guard: tokio::sync::OwnedMutexGuard<()>,
    repo: PathBuf,
    workspace: PathBuf,
    conversation_id: String,
    target_tree: String,
    pub undo_id: String,
    pub changes: ChangeSet,
}

/// The tree of the workspace as it is now, and what was left out of it.
struct SnapshotTree {
    tree: String,
    skipped: Vec<SkippedFile>,
}

#[derive(Clone)]
pub(crate) struct Checkpoints {
    inner: Arc<Inner>,
}

struct Inner {
    root: PathBuf,
    settings: CheckpointConfig,
    /// One lock per shadow repository: its index is shared by every
    /// conversation in the workspace.
    locks: DashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>,
}

impl Checkpoints {
    pub(crate) fn new(config: &Config) -> Self {
        Self::with_settings(
            config.data_dir.join("checkpoints"),
            config.checkpoints.clone(),
        )
    }

    pub(crate) fn with_settings(root: PathBuf, settings: CheckpointConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                root,
                settings,
                locks: DashMap::new(),
            }),
        }
    }

    /// Whether checkpoints are taken at all: configured on, and a Unix host
    /// (git process cleanup on timeout needs process groups, as for the
    /// daemon's other git writes).
    pub(crate) fn available(&self) -> bool {
        cfg!(unix) && self.inner.settings.enabled
    }

    fn repo_for(&self, workspace: &Path) -> PathBuf {
        self.inner.root.join(format!(
            "{}.git",
            crate::workspace_store::stable_workspace_id(workspace)
        ))
    }

    async fn lock(&self, repo: &Path) -> tokio::sync::OwnedMutexGuard<()> {
        // Drop the DashMap shard guard before awaiting the async mutex. Holding
        // it across await blocks any worker entering the same shard and can
        // stall the runtime's I/O/timer driver when concurrent turns start in
        // the same workspace.
        let lock = self
            .inner
            .locks
            .entry(repo.to_path_buf())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        lock.lock_owned().await
    }

    /// Snapshots `workspace` as `id` of `conversation_id`. Older turn
    /// checkpoints beyond the configured number are dropped.
    pub(crate) async fn record(
        &self,
        workspace: &Path,
        conversation_id: &str,
        id: &CheckpointId,
        terminal: Option<&str>,
    ) -> Result<CheckpointInfo, AppError> {
        self.ensure_available()?;
        check_conversation_id(conversation_id)?;
        let repo = self.repo_for(workspace);
        let _guard = self.lock(&repo).await;
        let timeout = match id {
            CheckpointId::Base => BASELINE_TIMEOUT,
            _ => GIT_TIMEOUT,
        };
        let git = Git::new(&repo, Some(workspace), timeout);
        self.ensure_repo(&git, &repo, workspace).await?;
        let snapshot = self.snapshot_tree(&git, workspace).await?;
        let info = commit_checkpoint(&git, conversation_id, id, &snapshot, terminal).await?;
        if let CheckpointId::Turn(_) = id {
            self.prune(
                &git,
                conversation_id,
                "turn",
                self.inner.settings.keep_turns,
            )
            .await?;
        }
        Ok(info)
    }

    /// Whether `conversation_id` has a checkpoint of any kind.
    pub(crate) async fn has_any(
        &self,
        workspace: &Path,
        conversation_id: &str,
    ) -> Result<bool, AppError> {
        Ok(!self.list(workspace, conversation_id).await?.is_empty())
    }

    /// `conversation_id`'s checkpoints, oldest first.
    pub(crate) async fn list(
        &self,
        workspace: &Path,
        conversation_id: &str,
    ) -> Result<Vec<CheckpointInfo>, AppError> {
        check_conversation_id(conversation_id)?;
        let repo = self.repo_for(workspace);
        if !repo.is_dir() {
            return Ok(Vec::new());
        }
        let git = Git::new(&repo, None, GIT_TIMEOUT);
        list_refs(&git, conversation_id).await
    }

    /// What rolling back `conversation_id` to `id` would change now.
    pub(crate) async fn preview(
        &self,
        workspace: &Path,
        conversation_id: &str,
        id: &CheckpointId,
    ) -> Result<ChangeSet, AppError> {
        self.ensure_available()?;
        check_conversation_id(conversation_id)?;
        let repo = self.repo_for(workspace);
        let _guard = self.lock(&repo).await;
        let git = Git::new(&repo, Some(workspace), GIT_TIMEOUT);
        let target = checkpoint_tree(&git, &repo, conversation_id, id).await?;
        self.ensure_repo(&git, &repo, workspace).await?;
        let current = self.snapshot_tree(&git, workspace).await?;
        change_set(&git, &current, &target).await
    }

    /// Saves the workspace as an undo checkpoint and works out what rolling
    /// back to `id` changes; [`Self::apply`] then writes the files.
    pub(crate) async fn prepare_restore(
        &self,
        workspace: &Path,
        conversation_id: &str,
        id: &CheckpointId,
    ) -> Result<PreparedRestore, AppError> {
        self.ensure_available()?;
        check_conversation_id(conversation_id)?;
        let repo = self.repo_for(workspace);
        let guard = self.lock(&repo).await;
        let git = Git::new(&repo, Some(workspace), GIT_TIMEOUT);
        let target_tree = checkpoint_tree(&git, &repo, conversation_id, id).await?;
        self.ensure_repo(&git, &repo, workspace).await?;
        let current = self.snapshot_tree(&git, workspace).await?;
        let undo = CheckpointId::Undo(format!("undo_{}", Uuid::new_v4().simple()));
        commit_checkpoint(&git, conversation_id, &undo, &current, None).await?;
        let changes = change_set(&git, &current, &target_tree).await?;
        Ok(PreparedRestore {
            _guard: guard,
            repo,
            workspace: workspace.to_path_buf(),
            conversation_id: conversation_id.to_owned(),
            target_tree,
            undo_id: undo.as_str().to_owned(),
            changes,
        })
    }

    /// Writes the checkpoint's files into the workspace. The index holds
    /// the workspace as it was just snapshotted, so Git removes exactly the
    /// snapshotted files the checkpoint lacks and leaves everything outside
    /// snapshots alone.
    pub(crate) async fn apply(&self, prepared: PreparedRestore) -> Result<(), AppError> {
        let git = Git::new(&prepared.repo, Some(&prepared.workspace), GIT_TIMEOUT);
        git.run(
            "read-tree",
            &["read-tree", "--reset", "-u", &prepared.target_tree],
            None,
        )
        .await?;
        self.prune(&git, &prepared.conversation_id, "undo", KEEP_UNDO)
            .await
    }

    /// Gives conversation `to` (a fork of `from`) the checkpoints of `from`
    /// that `keep` accepts.
    pub(crate) async fn copy(
        &self,
        workspace: &Path,
        from: &str,
        to: &str,
        keep: impl Fn(&CheckpointId) -> bool,
    ) -> Result<usize, AppError> {
        check_conversation_id(from)?;
        check_conversation_id(to)?;
        let repo = self.repo_for(workspace);
        if !repo.is_dir() {
            return Ok(0);
        }
        let _guard = self.lock(&repo).await;
        let git = Git::new(&repo, None, GIT_TIMEOUT);
        let mut commands = String::new();
        let mut copied = 0;
        for (name, object) in refs(&git, from).await? {
            let Some(id) = CheckpointId::from_ref(from, &name) else {
                continue;
            };
            if matches!(id, CheckpointId::Undo(_)) || !keep(&id) {
                continue;
            }
            commands.push_str(&format!("update {} {object}\n", id.ref_name(to)));
            copied += 1;
        }
        if copied > 0 {
            git.run(
                "update-ref",
                &["update-ref", "--stdin"],
                Some(commands.into_bytes()),
            )
            .await?;
        }
        Ok(copied)
    }

    /// Drops every checkpoint of a removed conversation, and the shadow
    /// repository once no conversation has one.
    pub(crate) async fn remove_conversation(
        &self,
        workspace: &Path,
        conversation_id: &str,
    ) -> Result<(), AppError> {
        check_conversation_id(conversation_id)?;
        let repo = self.repo_for(workspace);
        if !repo.is_dir() {
            return Ok(());
        }
        let _guard = self.lock(&repo).await;
        let git = Git::new(&repo, None, GIT_TIMEOUT);
        delete_refs(
            &git,
            refs(&git, conversation_id)
                .await?
                .into_iter()
                .map(|(name, _)| name),
        )
        .await?;
        if all_refs(&git).await?.is_empty() {
            remove_repo(&repo).await;
        }
        Ok(())
    }

    /// One maintenance pass: compacts shadow repositories and removes
    /// those without checkpoints.
    pub(crate) async fn maintain(&self) {
        let Ok(mut entries) = tokio::fs::read_dir(&self.inner.root).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let repo = entry.path();
            if repo.extension().and_then(|ext| ext.to_str()) != Some("git") || !repo.is_dir() {
                continue;
            }
            let _guard = self.lock(&repo).await;
            let git = Git::new(&repo, None, GIT_TIMEOUT);
            match all_refs(&git).await {
                Ok(refs) if refs.is_empty() => remove_repo(&repo).await,
                Ok(_) => {
                    for args in [
                        &["-c", "gc.auto=6700", "gc", "--auto", "--quiet"][..],
                        &["prune", "--expire=1.hour.ago"][..],
                    ] {
                        if let Err(error) = git.run("maintenance", args, None).await {
                            tracing::warn!(repo = %repo.display(), %error, "checkpoint repository maintenance failed");
                            break;
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(repo = %repo.display(), %error, "cannot list checkpoint refs")
                }
            }
        }
    }

    /// Runs [`Self::maintain`] periodically, first after an hour.
    pub(crate) fn spawn_maintenance(&self) -> tokio::task::JoinHandle<()> {
        let checkpoints = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(60 * 60),
                MAINTENANCE_INTERVAL,
            );
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                checkpoints.maintain().await;
            }
        })
    }

    fn ensure_available(&self) -> Result<(), AppError> {
        if self.available() {
            Ok(())
        } else {
            Err(AppError::Unsupported(
                "Workspace checkpoints are turned off on this server.".to_owned(),
            ))
        }
    }

    /// Creates the shadow repository on first use and (re)writes the files
    /// that keep Git's behavior fixed.
    async fn ensure_repo(&self, git: &Git, repo: &Path, workspace: &Path) -> Result<(), AppError> {
        if !repo.join("HEAD").is_file() {
            crate::secure_fs::ensure_owner_only_dir(&self.inner.root)
                .map_err(|error| AppError::GitProcess(error.to_string()))?;
            let target = repo.to_string_lossy().into_owned();
            Git::new(&self.inner.root, None, GIT_TIMEOUT)
                .run_plain(&["init", "--quiet", "--bare", "--template=", &target])
                .await?;
            git.run("config", &["config", "core.bare", "false"], None)
                .await?;
        }
        let info = repo.join("info");
        let files = [
            (info.join("attributes"), NEUTRAL_ATTRIBUTES.to_owned()),
            (info.join("exclude"), BUILTIN_EXCLUDES.to_owned()),
            (
                repo.join(WORKSPACE_FILE),
                workspace.to_string_lossy().into_owned(),
            ),
        ];
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&info)?;
            for (path, contents) in files {
                if std::fs::read_to_string(&path).ok().as_deref() != Some(contents.as_str()) {
                    std::fs::write(&path, contents)?;
                }
            }
            Ok(())
        })
        .await
        .map_err(|error| AppError::GitProcess(error.to_string()))?
        .map_err(|error| AppError::GitProcess(error.to_string()))?;
        // A git killed on timeout leaves its lock behind; no other git uses
        // this repository while the lock above is held.
        let _ = tokio::fs::remove_file(repo.join("index.lock")).await;
        Ok(())
    }

    /// Brings the shadow index up to date with the workspace and writes its
    /// tree. Fails, staging nothing, when the change set is over the limits.
    async fn snapshot_tree(&self, git: &Git, workspace: &Path) -> Result<SnapshotTree, AppError> {
        let listed = git
            .run(
                "ls-files",
                &[
                    "ls-files",
                    "-z",
                    "--others",
                    "--modified",
                    "--deleted",
                    "--exclude-standard",
                ],
                None,
            )
            .await?;
        let paths = listed
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .collect::<BTreeSet<_>>();
        let max_file_bytes = self.inner.settings.max_file_bytes;
        let workspace = workspace.to_path_buf();
        let paths = paths.into_iter().map(<[u8]>::to_vec).collect::<Vec<_>>();
        let plan =
            tokio::task::spawn_blocking(move || plan_staging(&workspace, paths, max_file_bytes))
                .await
                .map_err(|error| AppError::GitProcess(error.to_string()))?;
        if plan.update.len() > MAX_SNAPSHOT_FILES || plan.bytes > MAX_SNAPSHOT_BYTES {
            return Err(AppError::ResourceExhausted(format!(
                "the workspace changed {} files ({} bytes) since its last checkpoint, over the snapshot limit",
                plan.update.len(),
                plan.bytes
            )));
        }
        if !plan.update.is_empty() {
            git.run(
                "update-index",
                &["update-index", "-z", "--add", "--remove", "--stdin"],
                Some(nul_joined(&plan.update)),
            )
            .await?;
        }
        if !plan.drop.is_empty() {
            git.run(
                "update-index",
                &["update-index", "-z", "--force-remove", "--stdin"],
                Some(nul_joined(&plan.drop)),
            )
            .await?;
        }
        let tree = git.run("write-tree", &["write-tree"], None).await?;
        Ok(SnapshotTree {
            tree: object_id(&tree)?,
            skipped: plan.skipped,
        })
    }

    /// Keeps the newest `keep` checkpoints of `kind`.
    async fn prune(
        &self,
        git: &Git,
        conversation_id: &str,
        kind: &str,
        keep: usize,
    ) -> Result<(), AppError> {
        let mut listed = list_refs(git, conversation_id)
            .await?
            .into_iter()
            .filter(|info| info.kind == kind)
            .collect::<Vec<_>>();
        if listed.len() <= keep {
            return Ok(());
        }
        let excess = listed.len() - keep;
        // Oldest first.
        listed.truncate(excess);
        let names = listed
            .iter()
            .filter_map(|info| CheckpointId::parse(&info.checkpoint_id).ok())
            .map(|id| id.ref_name(conversation_id));
        delete_refs(git, names).await
    }
}

fn check_conversation_id(conversation_id: &str) -> Result<(), AppError> {
    if valid_segment(conversation_id) {
        Ok(())
    } else {
        Err(AppError::InvalidRequest(
            "invalid conversation id".to_owned(),
        ))
    }
}

/// Paths to stage, split by what is on disk now.
#[derive(Debug, Default)]
struct StagingPlan {
    /// Added, changed or deleted files (`update-index --add --remove`).
    update: Vec<Vec<u8>>,
    /// Paths to drop from the index although they exist: over the size
    /// limit, or no longer a file.
    drop: Vec<Vec<u8>>,
    skipped: Vec<SkippedFile>,
    bytes: u64,
}

fn plan_staging(workspace: &Path, paths: Vec<Vec<u8>>, max_file_bytes: u64) -> StagingPlan {
    let mut plan = StagingPlan::default();
    for path in paths {
        // `ls-files --others` lists a nested repository as its directory.
        if path.ends_with(b"/") {
            plan.skipped.push(SkippedFile {
                path: String::from_utf8_lossy(&path[..path.len() - 1]).into_owned(),
                reason: "nestedRepository".to_owned(),
            });
            continue;
        }
        match std::fs::symlink_metadata(workspace.join(path_from_bytes(&path))) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => plan.update.push(path),
            Err(_) => plan.drop.push(path),
            Ok(metadata) if metadata.is_dir() => plan.drop.push(path),
            Ok(metadata) if metadata.is_file() && metadata.len() > max_file_bytes => {
                plan.skipped.push(SkippedFile {
                    path: String::from_utf8_lossy(&path).into_owned(),
                    reason: "tooLarge".to_owned(),
                });
                plan.drop.push(path);
            }
            Ok(metadata) => {
                plan.bytes = plan.bytes.saturating_add(metadata.len());
                plan.update.push(path);
            }
        }
    }
    plan
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

fn nul_joined(paths: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(paths.iter().map(|path| path.len() + 1).sum());
    for path in paths {
        out.extend_from_slice(path);
        out.push(0);
    }
    out
}

fn object_id(output: &[u8]) -> Result<String, AppError> {
    let id = String::from_utf8_lossy(output).trim().to_owned();
    if (id.len() == 40 || id.len() == 64) && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(id)
    } else {
        Err(AppError::GitCommandFailed {
            operation: "checkpoint".to_owned(),
            detail: "git returned no object id".to_owned(),
        })
    }
}

async fn commit_checkpoint(
    git: &Git,
    conversation_id: &str,
    id: &CheckpointId,
    snapshot: &SnapshotTree,
    terminal: Option<&str>,
) -> Result<CheckpointInfo, AppError> {
    let now = jiff::Timestamp::now();
    let meta = CommitMeta {
        created_at: now.to_rfc3339_millis(),
        created_at_ms: now.as_millisecond(),
        terminal: terminal.map(ToOwned::to_owned),
        skipped: snapshot
            .skipped
            .iter()
            .take(SKIPPED_LISTED)
            .cloned()
            .collect(),
        skipped_count: snapshot.skipped.len(),
    };
    let message = serde_json::to_string(&meta)?;
    let commit = git
        .run(
            "commit-tree",
            &["commit-tree", &snapshot.tree, "-m", &message],
            None,
        )
        .await?;
    let commit = object_id(&commit)?;
    git.run(
        "update-ref",
        &["update-ref", &id.ref_name(conversation_id), &commit],
        None,
    )
    .await?;
    Ok(info_of(id, meta))
}

fn info_of(id: &CheckpointId, meta: CommitMeta) -> CheckpointInfo {
    CheckpointInfo {
        checkpoint_id: id.as_str().to_owned(),
        kind: id.kind(),
        turn_id: match id {
            CheckpointId::Turn(turn) => Some(turn.clone()),
            _ => None,
        },
        created_at: meta.created_at,
        terminal: meta.terminal,
        skipped_count: meta.skipped_count,
        created_at_ms: meta.created_at_ms,
    }
}

/// The tree of checkpoint `id`, or `NOT_FOUND`.
async fn checkpoint_tree(
    git: &Git,
    repo: &Path,
    conversation_id: &str,
    id: &CheckpointId,
) -> Result<String, AppError> {
    let missing = || AppError::NotFound(format!("checkpoint {} of this conversation", id.as_str()));
    if !repo.join("HEAD").is_file() {
        return Err(missing());
    }
    let spec = format!("{}^{{tree}}", id.ref_name(conversation_id));
    match git
        .run(
            "rev-parse",
            &["rev-parse", "--verify", "--quiet", &spec],
            None,
        )
        .await
    {
        Ok(output) => object_id(&output),
        Err(AppError::GitCommandFailed { .. }) => Err(missing()),
        Err(error) => Err(error),
    }
}

/// What reading `target` over `current` changes, plus what `current` left out.
async fn change_set(
    git: &Git,
    current: &SnapshotTree,
    target: &str,
) -> Result<ChangeSet, AppError> {
    let output = git
        .run(
            "diff-tree",
            &[
                "diff-tree",
                "-r",
                "-z",
                "--name-status",
                "--no-renames",
                &current.tree,
                target,
            ],
            None,
        )
        .await?;
    let mut fields = output
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty());
    let mut changes = Vec::new();
    let mut total = 0;
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        let change = match status.first() {
            Some(b'A') => "restore",
            Some(b'D') => "delete",
            _ => "modify",
        };
        total += 1;
        if changes.len() < PREVIEW_CHANGES {
            changes.push(FileChange {
                path: String::from_utf8_lossy(path).into_owned(),
                change,
            });
        }
    }
    Ok(ChangeSet {
        changes,
        total_changes: total,
        skipped: current
            .skipped
            .iter()
            .take(SKIPPED_LISTED)
            .cloned()
            .collect(),
        skipped_count: current.skipped.len(),
    })
}

/// `(ref name, object id)` of every checkpoint ref of `conversation_id`.
async fn refs(git: &Git, conversation_id: &str) -> Result<Vec<(String, String)>, AppError> {
    let prefix = format!("{REF_ROOT}/{conversation_id}/");
    let output = git
        .run(
            "for-each-ref",
            &["for-each-ref", "--format=%(refname) %(objectname)", &prefix],
            None,
        )
        .await?;
    Ok(String::from_utf8_lossy(&output)
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(name, object)| (name.to_owned(), object.to_owned()))
        .collect())
}

async fn all_refs(git: &Git) -> Result<Vec<String>, AppError> {
    let output = git
        .run(
            "for-each-ref",
            &["for-each-ref", "--format=%(refname)", REF_ROOT],
            None,
        )
        .await?;
    Ok(String::from_utf8_lossy(&output)
        .lines()
        .map(ToOwned::to_owned)
        .collect())
}

async fn list_refs(git: &Git, conversation_id: &str) -> Result<Vec<CheckpointInfo>, AppError> {
    let prefix = format!("{REF_ROOT}/{conversation_id}/");
    let output = git
        .run(
            "for-each-ref",
            &[
                "for-each-ref",
                "--format=%(refname)%00%(contents:subject)",
                &prefix,
            ],
            None,
        )
        .await?;
    let mut listed = String::from_utf8_lossy(&output)
        .lines()
        .filter_map(|line| {
            let (name, subject) = line.split_once('\0')?;
            let id = CheckpointId::from_ref(conversation_id, name)?;
            let meta = serde_json::from_str::<CommitMeta>(subject).unwrap_or_default();
            Some(info_of(&id, meta))
        })
        .collect::<Vec<_>>();
    listed.sort_by(|a, b| {
        a.created_at_ms
            .cmp(&b.created_at_ms)
            .then_with(|| a.checkpoint_id.cmp(&b.checkpoint_id))
    });
    Ok(listed)
}

async fn delete_refs(git: &Git, names: impl IntoIterator<Item = String>) -> Result<(), AppError> {
    let commands = names
        .into_iter()
        .map(|name| format!("delete {name}\n"))
        .collect::<String>();
    if commands.is_empty() {
        return Ok(());
    }
    git.run(
        "update-ref",
        &["update-ref", "--stdin"],
        Some(commands.into_bytes()),
    )
    .await?;
    Ok(())
}

async fn remove_repo(repo: &Path) {
    if let Err(error) = tokio::fs::remove_dir_all(repo).await {
        tracing::warn!(repo = %repo.display(), %error, "cannot remove an unused checkpoint repository");
    }
}

/// Git pointed at a shadow repository, isolated from the user's Git setup.
struct Git {
    repo: PathBuf,
    workspace: Option<PathBuf>,
    timeout: Duration,
}

impl Git {
    fn new(repo: &Path, workspace: Option<&Path>, timeout: Duration) -> Self {
        Self {
            repo: repo.to_path_buf(),
            workspace: workspace.map(Path::to_path_buf),
            timeout,
        }
    }

    fn command(&self, with_repo: bool) -> Command {
        let mut command = external_command::secure_command("git");
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", null_device())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "TodeX")
            .env("GIT_AUTHOR_EMAIL", "checkpoints@todex.invalid")
            .env("GIT_COMMITTER_NAME", "TodeX")
            .env("GIT_COMMITTER_EMAIL", "checkpoints@todex.invalid");
        if with_repo {
            command.env("GIT_DIR", &self.repo);
        }
        match &self.workspace {
            Some(workspace) if with_repo => {
                command
                    .env("GIT_WORK_TREE", workspace)
                    .current_dir(workspace);
            }
            _ => {
                command.current_dir(&self.repo);
            }
        }
        let hooks = self.repo.join("hooks-disabled");
        command.args([
            "-c",
            &format!("core.hooksPath={}", hooks.display()),
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.safecrlf=false",
            "-c",
            "core.symlinks=true",
            "-c",
            "core.quotePath=false",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "commit.gpgSign=false",
        ]);
        command
    }

    /// Runs git in the shadow repository; non-zero exit is an error.
    async fn run(
        &self,
        operation: &str,
        args: &[&str],
        stdin: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, AppError> {
        let mut command = self.command(true);
        command.args(args);
        self.finish(command, operation, stdin).await
    }

    /// Runs git without `GIT_DIR` (`git init`), in [`Self::repo`] as cwd.
    async fn run_plain(&self, args: &[&str]) -> Result<Vec<u8>, AppError> {
        let mut command = self.command(false);
        command.args(args);
        self.finish(command, "init", None).await
    }

    async fn finish(
        &self,
        mut command: Command,
        operation: &str,
        stdin: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, AppError> {
        external_command::prepare_captured(&mut command, stdin.is_some());
        let output = external_command::run(
            command,
            stdin,
            CommandLimits {
                timeout: self.timeout,
                output_limit: GIT_OUTPUT_LIMIT,
            },
        )
        .await
        .map_err(|error| match error {
            ExternalCommandError::NotFound => AppError::GitUnavailable,
            ExternalCommandError::TimedOut => AppError::GitCommandTimedOut(operation.to_owned()),
            ExternalCommandError::OutputLimit(limit) => AppError::GitOutputLimitExceeded(limit),
            other => AppError::GitProcess(other.to_string()),
        })?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(AppError::GitCommandFailed {
                operation: operation.to_owned(),
                detail: external_command::bounded_text(&output.stderr, 2000),
            })
        }
    }
}

fn null_device() -> &'static str {
    if cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
        workspace: PathBuf,
        checkpoints: Checkpoints,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "todex-checkpoints-{label}-{}",
                Uuid::new_v4().simple()
            ));
            let workspace = root.join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            let checkpoints = Checkpoints::with_settings(
                root.join("data/checkpoints"),
                CheckpointConfig {
                    enabled: true,
                    max_file_bytes: 1024,
                    keep_turns: 3,
                },
            );
            Self {
                root,
                workspace,
                checkpoints,
            }
        }

        fn write(&self, path: &str, contents: &[u8]) {
            let path = self.workspace.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }

        fn read(&self, path: &str) -> Option<Vec<u8>> {
            std::fs::read(self.workspace.join(path)).ok()
        }

        async fn turn(&self, conversation: &str, turn: &str) -> CheckpointInfo {
            self.checkpoints
                .record(
                    &self.workspace,
                    conversation,
                    &CheckpointId::Turn(turn.to_owned()),
                    Some("turn.completed"),
                )
                .await
                .unwrap()
        }

        async fn restore(&self, conversation: &str, id: &str) -> PreparedRestoreSummary {
            let prepared = self
                .checkpoints
                .prepare_restore(
                    &self.workspace,
                    conversation,
                    &CheckpointId::parse(id).unwrap(),
                )
                .await
                .unwrap();
            let summary = PreparedRestoreSummary {
                undo_id: prepared.undo_id.clone(),
                changes: prepared
                    .changes
                    .changes
                    .iter()
                    .map(|change| (change.path.clone(), change.change))
                    .collect(),
                skipped: prepared.changes.skipped.clone(),
            };
            self.checkpoints.apply(prepared).await.unwrap();
            summary
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    struct PreparedRestoreSummary {
        undo_id: String,
        changes: Vec<(String, &'static str)>,
        skipped: Vec<SkippedFile>,
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args([
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[tokio::test]
    async fn restores_files_byte_for_byte_and_leaves_unsnapshotted_ones() {
        let fixture = Fixture::new("restore");
        fixture.write("a.txt", b"one\r\nline\n");
        fixture.write("keep/b.txt", b"b");
        fixture.write(".gitattributes", b"*.txt text eol=crlf\n");
        fixture.turn("conv", "turn_1").await;

        fixture.write("a.txt", b"changed");
        std::fs::remove_file(fixture.workspace.join("keep/b.txt")).unwrap();
        fixture.write("new.txt", b"new");
        fixture.write("node_modules/dep.js", b"dep");
        fixture.write("big.bin", &[7; 2048]);
        fixture.turn("conv", "turn_2").await;

        let restored = fixture.restore("conv", "turn_1").await;
        let mut changes = restored.changes.clone();
        changes.sort();
        assert_eq!(
            changes,
            vec![
                ("a.txt".to_owned(), "modify"),
                ("keep/b.txt".to_owned(), "restore"),
                ("new.txt".to_owned(), "delete"),
            ]
        );
        assert_eq!(
            restored.skipped,
            vec![SkippedFile {
                path: "big.bin".to_owned(),
                reason: "tooLarge".to_owned()
            }]
        );
        assert_eq!(fixture.read("a.txt").unwrap(), b"one\r\nline\n");
        assert_eq!(fixture.read("keep/b.txt").unwrap(), b"b");
        assert_eq!(fixture.read("new.txt"), None);
        // Ignored and oversized files are never touched.
        assert_eq!(fixture.read("node_modules/dep.js").unwrap(), b"dep");
        assert_eq!(fixture.read("big.bin").unwrap(), vec![7; 2048]);

        // The undo checkpoint brings the rolled-back state back.
        fixture.restore("conv", &restored.undo_id).await;
        assert_eq!(fixture.read("a.txt").unwrap(), b"changed");
        assert_eq!(fixture.read("new.txt").unwrap(), b"new");
        assert_eq!(fixture.read("keep/b.txt"), None);
    }

    #[tokio::test]
    async fn never_writes_the_users_repository() {
        let fixture = Fixture::new("user-repo");
        git_in(&fixture.workspace, &["init", "--quiet", "--template="]);
        fixture.write("tracked.txt", b"v1");
        git_in(&fixture.workspace, &["add", "tracked.txt"]);
        git_in(&fixture.workspace, &["commit", "--quiet", "-m", "init"]);
        fixture.write("staged.txt", b"half");
        git_in(&fixture.workspace, &["add", "staged.txt"]);
        let nested = fixture.workspace.join("vendor/lib");
        std::fs::create_dir_all(&nested).unwrap();
        git_in(&nested, &["init", "--quiet", "--template="]);
        fixture.write("vendor/lib/x.txt", b"x");

        let snapshot = |dir: &Path| {
            let mut entries = Vec::new();
            for entry in walk(dir) {
                let bytes = std::fs::read(&entry).unwrap_or_default();
                entries.push((entry, bytes));
            }
            entries
        };
        let before = snapshot(&fixture.workspace.join(".git"));
        let info = fixture.turn("conv", "turn_1").await;
        assert_eq!(info.skipped_count, 1);
        fixture.write("tracked.txt", b"v2");
        fixture.restore("conv", "turn_1").await;
        assert_eq!(fixture.read("tracked.txt").unwrap(), b"v1");
        assert_eq!(snapshot(&fixture.workspace.join(".git")), before);
        assert_eq!(fixture.read("vendor/lib/x.txt").unwrap(), b"x");
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(path);
                }
            }
        }
        out.sort();
        out
    }

    #[tokio::test]
    async fn keeps_the_newest_turns_and_copies_and_removes_by_conversation() {
        let fixture = Fixture::new("prune");
        for turn in 1..=5 {
            fixture.write("f.txt", turn.to_string().as_bytes());
            fixture.turn("conv", &format!("turn_{turn}")).await;
        }
        let ids = |listed: Vec<CheckpointInfo>| {
            listed
                .into_iter()
                .map(|info| info.checkpoint_id)
                .collect::<Vec<_>>()
        };
        let listed = fixture
            .checkpoints
            .list(&fixture.workspace, "conv")
            .await
            .unwrap();
        assert_eq!(ids(listed), ["turn_3", "turn_4", "turn_5"]);

        let copied = fixture
            .checkpoints
            .copy(&fixture.workspace, "conv", "fork", |id| {
                id.as_str() != "turn_5"
            })
            .await
            .unwrap();
        assert_eq!(copied, 2);
        let fork = fixture
            .checkpoints
            .list(&fixture.workspace, "fork")
            .await
            .unwrap();
        assert_eq!(ids(fork), ["turn_3", "turn_4"]);

        let repo = fixture.checkpoints.repo_for(&fixture.workspace);
        fixture
            .checkpoints
            .remove_conversation(&fixture.workspace, "conv")
            .await
            .unwrap();
        assert!(repo.is_dir(), "the fork still has checkpoints");
        fixture
            .checkpoints
            .remove_conversation(&fixture.workspace, "fork")
            .await
            .unwrap();
        assert!(!repo.exists());
    }

    #[tokio::test]
    async fn a_change_set_over_the_limit_stages_nothing() {
        let fixture = Fixture::new("limit");
        let checkpoints = Checkpoints::with_settings(
            fixture.root.join("data/checkpoints"),
            CheckpointConfig {
                enabled: true,
                max_file_bytes: u64::MAX,
                keep_turns: 3,
            },
        );
        fixture.write("small.txt", b"s");
        checkpoints
            .record(
                &fixture.workspace,
                "conv",
                &CheckpointId::Turn("turn_1".to_owned()),
                None,
            )
            .await
            .unwrap();
        let file = std::fs::File::create(fixture.workspace.join("huge.dat")).unwrap();
        file.set_len(MAX_SNAPSHOT_BYTES + 1).unwrap();
        let error = checkpoints
            .record(
                &fixture.workspace,
                "conv",
                &CheckpointId::Turn("turn_2".to_owned()),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::ResourceExhausted(_)), "{error}");
        let listed = checkpoints.list(&fixture.workspace, "conv").await.unwrap();
        assert_eq!(listed.len(), 1);
    }

    #[test]
    fn checkpoint_ids_are_validated() {
        assert_eq!(CheckpointId::parse("base").unwrap(), CheckpointId::Base);
        assert!(matches!(
            CheckpointId::parse("turn_abc").unwrap(),
            CheckpointId::Turn(_)
        ));
        assert!(matches!(
            CheckpointId::parse("undo_abc").unwrap(),
            CheckpointId::Undo(_)
        ));
        for bad in ["", "turn_../x", "other", "turn_a b", "undo_x/y"] {
            assert!(CheckpointId::parse(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lock_drops_shard_guard_before_awaiting() {
        let fixture = Fixture::new("lock-shard");
        let repo = fixture.checkpoints.repo_for(&fixture.workspace);
        let held = fixture.checkpoints.lock(&repo).await;

        let entered = Arc::new(tokio::sync::Notify::new());
        let checkpoints = fixture.checkpoints.clone();
        let waiter_repo = repo.clone();
        let waiter_entered = Arc::clone(&entered);
        let waiter = tokio::spawn(async move {
            waiter_entered.notify_one();
            let _guard = checkpoints.lock(&waiter_repo).await;
        });

        entered.notified().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !fixture.checkpoints.inner.locks.try_get(&repo).is_locked(),
            "DashMap shard guard must be dropped before awaiting the workspace mutex"
        );

        drop(held);
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("waiter should acquire lock once released")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_records_in_one_workspace_do_not_deadlock() {
        let fixture = Fixture::new("concurrent-records");
        for i in 0..20 {
            fixture.write(&format!("file_{i}.txt"), format!("content {i}").as_bytes());
        }
        let barrier = Arc::new(tokio::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for i in 0..4 {
            let checkpoints = fixture.checkpoints.clone();
            let workspace = fixture.workspace.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                checkpoints
                    .record(&workspace, &format!("conv_{i}"), &CheckpointId::Base, None)
                    .await
                    .unwrap();
            }));
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            for handle in handles {
                handle.await.unwrap();
            }
        })
        .await
        .expect("concurrent baseline checkpoints must not deadlock");
    }
}
