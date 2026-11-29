//! Fixed, shell-free Git workspace actions. All mutations share the legacy Git
//! write lock and metadata/configuration checks; failures never invoke an Agent.
use super::*;
use crate::server::protocol::{
    GitBranch, GitOperation, GitOperationResponse, GitWorkspaceResponse, GitWorktree,
};

const MAX_REFS: usize = 2_000;
const MAX_WORKTREES: usize = 128;

fn invalid(message: &str) -> AppError {
    AppError::InvalidRequest(message.to_owned())
}

/// A remote name safe to interpolate into `-c remote.<name>.mirror=false`:
/// `[A-Za-z0-9._/-]` only (no `=`, whitespace or newline), not starting with
/// `-`, and `/`-separated components (`upstream/fork`) that are non-empty
/// and do not start with `.` (so no `.` or `..`, which Git rejects too).
fn is_plain_remote_name(remote: &str) -> bool {
    !remote.starts_with('-')
        && remote
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/'))
        && remote
            .split('/')
            .all(|component| !component.is_empty() && !component.starts_with('.'))
}

async fn text_command(cwd: &Path, args: &[&str]) -> Result<String> {
    let output = run_checked(cwd, &git_args(args), "Git workspace inspection").await?;
    String::from_utf8(output.stdout).map_err(|_| invalid("Git returned non-UTF-8 data"))
}

async fn is_dirty(cwd: &Path) -> Result<bool> {
    validate_read_execution_config(cwd).await?;
    Ok(!text_command(
        cwd,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
    )
    .await?
    .is_empty())
}

// Removing a worktree also deletes ignored files. Include them in its safety
// status (while normal repository dirty state follows ordinary Git semantics).
async fn is_removal_dirty(cwd: &Path) -> Result<bool> {
    validate_read_execution_config(cwd).await?;
    Ok(!text_command(
        cwd,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignored=matching",
        ],
    )
    .await?
    .is_empty())
}

pub(crate) async fn snapshot(roots: &[PathBuf], workspace: &Path) -> Result<GitWorkspaceResponse> {
    let _permit = timeout(GIT_SCAN_QUEUE_TIMEOUT, GIT_SCAN_SEMAPHORE.acquire())
        .await
        .map_err(|_| AppError::Conflict("Git read capacity is busy".to_owned()))?
        .map_err(|_| AppError::Conflict("Git read capacity is closed".to_owned()))?;
    timeout(GIT_SCAN_TIMEOUT, snapshot_inner(roots, workspace))
        .await
        .map_err(|_| AppError::GitCommandTimedOut("Git workspace inspection".to_owned()))?
}

pub(super) async fn is_exact_repository(roots: &[PathBuf], workspace: &Path) -> Result<bool> {
    match resolve_repository(roots, workspace).await? {
        Some(repository) if repository != workspace => Err(invalid(
            "请选择仓库根目录后再执行 Git 操作；当前工作目录是仓库的子目录。",
        )),
        Some(_) => Ok(true),
        None => Ok(false),
    }
}

async fn snapshot_inner(roots: &[PathBuf], workspace: &Path) -> Result<GitWorkspaceResponse> {
    let roots = canonical_workspace_roots(roots);
    let workspace = validate_workspace_directory(&roots, workspace)?;
    let mut result = GitWorkspaceResponse {
        repository_path: workspace.display().to_string(),
        initialized: false,
        current_branch: String::new(),
        branches: vec![],
        worktrees: vec![],
        dirty: false,
    };
    if !is_exact_repository(&roots, &workspace).await? {
        return Ok(result);
    }
    validate_repository_metadata(&roots, &workspace).await?;
    result.initialized = true;
    result.current_branch = text_command(&workspace, &["branch", "--show-current"])
        .await?
        .trim()
        .to_owned();
    result.dirty = is_dirty(&workspace).await?;
    result.worktrees = worktrees(&roots, &workspace).await?;
    let refs = text_command(
        &workspace,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(symref)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .await?;
    for line in refs.lines() {
        if result.branches.len() >= MAX_REFS {
            return Err(invalid(
                "Too many branches; narrow this repository before listing",
            ));
        }
        let (name, symref) = line
            .split_once('\0')
            .ok_or_else(|| invalid("Invalid Git ref record"))?;
        if !symref.is_empty() {
            continue;
        }
        let (name, remote) = if let Some(name) = name.strip_prefix("refs/heads/") {
            (name, false)
        } else if let Some(name) = name.strip_prefix("refs/remotes/") {
            (name, true)
        } else {
            continue;
        };
        result.branches.push(GitBranch {
            name: name.to_owned(),
            remote,
            current: !remote && name == result.current_branch,
            worktree_path: if remote {
                None
            } else {
                result
                    .worktrees
                    .iter()
                    .find(|tree| tree.branch == name)
                    .map(|tree| tree.path.clone())
            },
        });
    }
    Ok(result)
}

async fn worktrees(roots: &[PathBuf], workspace: &Path) -> Result<Vec<GitWorktree>> {
    let records = text_command(workspace, &["worktree", "list", "--porcelain", "-z"]).await?;
    let mut trees = Vec::new();
    for record in records.split("\0\0").filter(|record| !record.is_empty()) {
        if trees.len() >= MAX_WORKTREES {
            return Err(invalid("Too many worktrees"));
        }
        let fields: Vec<_> = record.split('\0').collect();
        let path = fields
            .iter()
            .find_map(|field| field.strip_prefix("worktree "))
            .ok_or_else(|| invalid("Invalid Git worktree record"))?;
        let branch = fields
            .iter()
            .find_map(|field| field.strip_prefix("branch refs/heads/"))
            .unwrap_or("");
        let accessible_path = validate_workspace_directory(roots, Path::new(path)).ok();
        let accessible = if let Some(path) = accessible_path.as_deref() {
            validate_repository_metadata(roots, path).await.is_ok()
        } else {
            false
        };
        // A missing/out-of-bounds worktree is never a safe deletion candidate.
        let dirty = if accessible {
            is_removal_dirty(accessible_path.as_deref().unwrap())
                .await
                .unwrap_or(true)
        } else {
            true
        };
        trees.push(GitWorktree {
            path: path.to_owned(),
            branch: branch.to_owned(),
            current: accessible_path.as_deref() == Some(workspace),
            main: trees.is_empty(),
            locked: fields
                .iter()
                .any(|field| *field == "locked" || field.starts_with("locked ")),
            dirty,
            accessible,
        });
    }
    Ok(trees)
}

async fn validate_branch(workspace: &Path, name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 240
        || name.starts_with('-')
        || name.contains('@')
        || name.chars().any(char::is_control)
    {
        return Err(invalid("Invalid branch name"));
    }
    text_command(workspace, &["check-ref-format", "--branch", name]).await?;
    Ok(())
}

async fn start_commit(workspace: &Path, value: Option<&str>) -> Result<String> {
    let value = value.unwrap_or("HEAD");
    if value.is_empty()
        || value.len() > 240
        || value.starts_with('-')
        || value.chars().any(char::is_control)
    {
        return Err(invalid("Invalid branch starting point"));
    }
    // Resolve revision syntax to an immutable object id before a mutating command.
    let oid = text_command(
        workspace,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{value}^{{commit}}"),
        ],
    )
    .await?;
    let oid = oid.trim();
    if !(oid.len() == 40 || oid.len() == 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("Invalid commit id"));
    }
    Ok(oid.to_owned())
}

fn new_worktree_path(roots: &[PathBuf], value: &str) -> Result<PathBuf> {
    let path = Path::new(value);
    if !path.is_absolute()
        || path.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err(invalid(
            "Worktree path must be absolute without relative components",
        ));
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => return Err(invalid("Worktree destination must not already exist")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(AppError::Io(error)),
    }
    // Intermediate directories may not exist yet (for example the `todex/`
    // prefix of a `todex/name` layout). The deepest existing ancestor must be a
    // real directory inside the allowed roots; the missing tail is created one
    // component at a time so a planted symlink can never redirect it outside.
    let mut missing = Vec::new();
    let mut cursor = path
        .parent()
        .ok_or_else(|| invalid("Worktree needs a parent directory"))?;
    let ancestor = loop {
        match std::fs::symlink_metadata(cursor) {
            Ok(_) => break cursor,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(cursor);
                cursor = cursor
                    .parent()
                    .ok_or_else(|| invalid("Worktree needs a parent directory"))?;
            }
            Err(error) => return Err(AppError::Io(error)),
        }
    };
    validate_workspace_directory(roots, ancestor)?;
    for directory in missing.iter().rev() {
        std::fs::create_dir(directory).map_err(AppError::Io)?;
    }
    let parent = std::fs::canonicalize(
        path.parent()
            .ok_or_else(|| invalid("Worktree needs a parent directory"))?,
    )
    .map_err(AppError::Io)?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("Worktree needs a directory name"))?;
    Ok(parent.join(name))
}

pub(crate) async fn operate(
    roots: &[PathBuf],
    data_dir: &Path,
    workspace: &Path,
    operation: &GitOperation,
) -> Result<GitOperationResponse> {
    #[cfg(not(unix))]
    {
        let _ = (roots, data_dir, workspace, operation);
        Err(AppError::Unsupported(
            "Fixed Git mutations require Unix process isolation".to_owned(),
        ))
    }
    #[cfg(unix)]
    {
        let roots = canonical_workspace_roots(roots);
        let workspace = validate_workspace_directory(&roots, workspace)?;
        let _guard = timeout(GIT_WRITE_QUEUE_TIMEOUT, GIT_WRITE_LOCK.lock())
            .await
            .map_err(|_| AppError::Conflict("Git write capacity is busy".to_owned()))?;
        timeout(
            GIT_MUTATION_TIMEOUT,
            operate_locked(&roots, data_dir, &workspace, operation),
        )
        .await
        .map_err(|_| AppError::GitPartialSuccess {
            repository_path: workspace.display().to_string(),
            operation: operation.action().to_owned(),
            detail: "Operation timed out; refresh repository state before retrying".to_owned(),
        })?
    }
}

async fn operate_locked(
    roots: &[PathBuf],
    data_dir: &Path,
    workspace: &Path,
    operation: &GitOperation,
) -> Result<GitOperationResponse> {
    let initialized = is_exact_repository(roots, workspace).await?;
    if !initialized && !matches!(operation, GitOperation::Init {}) {
        return Err(AppError::GitRepositoryNotFound);
    }
    if initialized {
        validate_mutation_repository_metadata(roots, workspace).await?;
        validate_mutation_execution_config(workspace).await?;
    } else if std::fs::symlink_metadata(workspace.join(".git")).is_ok() {
        return Err(invalid(
            "Existing Git metadata is invalid; ask the Agent to inspect it",
        ));
    }
    let hooks = prepare_disabled_hooks_directory(data_dir).await?;
    let args = match operation {
        GitOperation::CreatePr {
            title,
            body,
            base_branch,
            draft,
            repository,
        } => {
            let output = super::pull_request::create(
                workspace,
                title,
                body,
                base_branch,
                *draft,
                repository,
            )
            .await?;
            return Ok(GitOperationResponse {
                repository_path: workspace.display().to_string(),
                action: operation.action().to_owned(),
                output,
            });
        }
        GitOperation::ClosePr {}
        | GitOperation::ReopenPr {}
        | GitOperation::DraftPr {}
        | GitOperation::ReadyPr {}
        | GitOperation::MergePr { .. }
        | GitOperation::EnablePrAutoMerge { .. }
        | GitOperation::DisablePrAutoMerge {} => {
            let output = super::pull_request::mutate(workspace, operation).await?;
            return Ok(GitOperationResponse {
                repository_path: workspace.display().to_string(),
                action: operation.action().to_owned(),
                output,
            });
        }
        GitOperation::Init {} => {
            if initialized {
                return Err(invalid("Repository is already initialized"));
            }
            git_args(&["init", "--template="])
        }
        GitOperation::CreateBranch {
            branch_name,
            start_point,
        } => {
            validate_branch(workspace, branch_name).await?;
            let oid = start_commit(workspace, start_point.as_deref()).await?;
            git_args(&["branch", "--", branch_name, &oid])
        }
        GitOperation::SwitchBranch { branch_name } => {
            validate_branch(workspace, branch_name).await?;
            if is_dirty(workspace).await? {
                return Err(invalid(
                    "Working tree has changes; commit or resolve them before switching",
                ));
            }
            let trees = worktrees(roots, workspace).await?;
            if trees
                .iter()
                .any(|tree| tree.branch == *branch_name && !tree.current)
            {
                return Err(invalid("Branch is already checked out in another worktree"));
            }
            // --no-guess prevents an implicit remote-tracking branch creation.
            git_args(&["switch", "--no-guess", "--", branch_name])
        }
        GitOperation::CreateWorktree {
            path,
            branch_name,
            start_point,
        } => {
            validate_branch(workspace, branch_name).await?;
            let path = new_worktree_path(roots, path)?;
            let oid = start_commit(workspace, start_point.as_deref()).await?;
            vec![
                "worktree".to_owned(),
                "add".to_owned(),
                "-b".to_owned(),
                branch_name.clone(),
                "--".to_owned(),
                path.to_string_lossy().into_owned(),
                oid,
            ]
        }
        GitOperation::RemoveWorktree { path } => {
            let target = validate_workspace_directory(roots, Path::new(path))?;
            let trees = worktrees(roots, workspace).await?;
            let tree = trees
                .iter()
                .find(|tree| Path::new(&tree.path) == target)
                .ok_or_else(|| invalid("Worktree is not registered in this repository"))?;
            if tree.main || tree.current || tree.locked || tree.dirty || !tree.accessible {
                return Err(invalid("Only a clean, unlocked, accessible, non-current linked worktree can be removed"));
            }
            validate_mutation_repository_metadata(roots, &target).await?;
            // Never delete a registered path whose .git pointer has been replaced.
            if repository_metadata_roots(roots, &target).await?.last()
                != repository_metadata_roots(roots, workspace).await?.last()
            {
                return Err(invalid(
                    "Worktree metadata does not belong to this repository",
                ));
            }
            vec![
                "worktree".to_owned(),
                "remove".to_owned(),
                "--".to_owned(),
                target.to_string_lossy().into_owned(),
            ]
        }
        GitOperation::Push {} => {
            let branch = text_command(workspace, &["symbolic-ref", "--quiet", "HEAD"]).await?;
            let upstream = text_command(
                workspace,
                &[
                    "for-each-ref",
                    "--format=%(upstream:remotename)%00%(upstream:remoteref)",
                    branch.trim(),
                ],
            )
            .await?;
            let (remote, reference) = upstream
                .trim()
                .split_once('\0')
                .ok_or_else(|| invalid("Current branch has no upstream"))?;
            if remote.is_empty() || remote.starts_with('-') || !reference.starts_with("refs/heads/")
            {
                return Err(invalid(
                    "Current branch needs a branch upstream before pushing",
                ));
            }
            // The name is interpolated into a config key below.
            if !is_plain_remote_name(remote) {
                return Err(invalid(
                    "Upstream remote name must use only letters, digits, '.', '_', '-' and '/'",
                ));
            }
            validate_push_execution_config(workspace).await?;
            validate_remote_execution_config(workspace).await?;
            // Explicit refspec bypasses push.default and remote.*.push (including
            // force refspecs). No force, tags, mirror, upstream setup, or hooks.
            git_args(&[
                "-c",
                &format!("remote.{remote}.mirror=false"),
                "push",
                "--recurse-submodules=no",
                "--no-force",
                "--no-follow-tags",
                "--porcelain",
                "--",
                remote,
                &format!("HEAD:{reference}"),
            ])
        }
    };
    let args = mutation_git_args_owned(
        &hooks,
        [git_args(&["-c", "submodule.recurse=false"]), args].concat(),
    );
    let output = run_operation(workspace, args, operation).await?;
    Ok(GitOperationResponse {
        repository_path: workspace.display().to_string(),
        action: operation.action().to_owned(),
        output,
    })
}

/// Runs the final Git command of an operation and classifies a failure.
///
/// A non-zero exit of a local command (init, branch, switch, worktree) or a
/// push that certainly updated no remote ref is an ordinary
/// [`AppError::GitCommandFailed`]. Only outcomes that may have changed state
/// (a killed or timed-out process, or a push whose result cannot be read)
/// are reported as [`AppError::GitPartialSuccess`].
async fn run_operation(
    workspace: &Path,
    args: Vec<String>,
    operation: &GitOperation,
) -> Result<String> {
    let action = operation.action();
    let partial = |detail: String| AppError::GitPartialSuccess {
        repository_path: workspace.display().to_string(),
        operation: action.to_owned(),
        detail: format!(
            "Git may have changed repository or remote state; refresh before retrying. {}",
            truncate_text(&detail, GIT_ERROR_DETAIL_LIMIT)
        ),
    };
    let command_output = match run_git_command(workspace, &args, action).await {
        Ok(output) => output,
        // Git never started, so nothing changed.
        Err(error @ (AppError::GitUnavailable | AppError::GitProcess(_))) => return Err(error),
        Err(error) => return Err(partial(error.to_string())),
    };
    let mut output = String::new();
    if command_output.status.success() {
        append_output(&mut output, &command_output.stdout);
        append_output(&mut output, &command_output.stderr);
        // An empty string lets clients show their localized confirmation.
        return Ok(output);
    }
    if command_output.status.code().is_none() {
        return Err(partial(
            command_failure(action, &command_output).to_string(),
        ));
    }
    if !matches!(operation, GitOperation::Push {}) {
        return Err(command_failure(action, &command_output));
    }
    match classify_push_failure(&command_output.stdout, &command_output.stderr) {
        PushFailure::NothingUpdated(detail) => Err(AppError::GitCommandFailed {
            operation: action.to_owned(),
            detail,
        }),
        PushFailure::Uncertain => Err(partial(
            command_failure(action, &command_output).to_string(),
        )),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PushFailure {
    /// No remote ref changed; the detail explains why.
    NothingUpdated(String),
    /// Some ref may have been updated, or the output could not be read.
    Uncertain,
}

/// Errors Git reports before it negotiates any ref with the remote.
const PUSH_PRE_HANDSHAKE_ERRORS: &[&str] = &[
    "host key verification failed",
    "permission denied (publickey",
    "could not resolve hostname",
    "connection refused",
    "connection timed out",
    "could not read username",
    "authentication failed",
    "repository not found",
    "unable to access",
    "could not read from remote repository",
];

const HOST_KEY_HINT: &str = "Connect to the host once in a terminal to confirm its host key.";

/// Reads `git push --porcelain` output after a failed push. Ref lines are
/// `<flag>\t<from>:<to>\t<summary>`; flags ` `, `+`, `-` and `*` mean the
/// ref was updated, `!` rejected and `=` already up to date.
fn classify_push_failure(stdout: &[u8], stderr: &[u8]) -> PushFailure {
    let stdout = String::from_utf8_lossy(stdout);
    let stderr_text = bounded_text(stderr, GIT_ERROR_DETAIL_LIMIT);
    let stderr_text = stderr_text.trim();
    let mut rejected = Vec::new();
    let mut ref_lines = 0_usize;
    for line in stdout.lines() {
        if line.trim().is_empty() || line == "Done" || line.starts_with("To ") {
            continue;
        }
        let mut fields = line.splitn(3, '\t');
        let (Some(flag), Some(refs), Some(summary)) = (fields.next(), fields.next(), fields.next())
        else {
            return PushFailure::Uncertain;
        };
        if !refs.contains(':') {
            return PushFailure::Uncertain;
        }
        ref_lines += 1;
        match flag {
            "!" => rejected.push(format!(
                "{}: {}",
                refs.rsplit(':').next().unwrap_or(refs),
                summary.trim()
            )),
            "=" => {}
            _ => return PushFailure::Uncertain,
        }
    }
    let lower = stderr_text.to_ascii_lowercase();
    // Without ref lines, only an error raised before the remote saw any ref
    // proves nothing changed: a connection lost after the pack was sent may
    // still have let the remote update.
    if ref_lines == 0
        && !PUSH_PRE_HANDSHAKE_ERRORS
            .iter()
            .any(|pattern| lower.contains(pattern))
    {
        return PushFailure::Uncertain;
    }
    let mut detail = if rejected.is_empty() {
        String::new()
    } else {
        format!("rejected {}", rejected.join("; "))
    };
    if !stderr_text.is_empty() {
        if !detail.is_empty() {
            detail.push_str(". ");
        }
        detail.push_str(stderr_text);
    }
    if lower.contains("host key verification failed") {
        detail.push(' ');
        detail.push_str(HOST_KEY_HINT);
    }
    PushFailure::NothingUpdated(truncate_text(detail.trim(), GIT_ERROR_DETAIL_LIMIT * 2))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Stdio;

    #[tokio::test]
    async fn create_pr_requires_pushed_upstream_without_mutating_checkout() {
        let fixture = Fixture::new();
        fixture.seed().await;
        let head = text_command(&fixture.repo, &["rev-parse", "HEAD"])
            .await
            .unwrap();
        let result = fixture
            .action(GitOperation::CreatePr {
                title: "Example".to_owned(),
                body: "First line\nSecond line".to_owned(),
                base_branch: "main".to_owned(),
                draft: true,
                repository: "owner/repo".to_owned(),
            })
            .await;
        assert!(result.unwrap_err().to_string().contains("upstream"));
        assert_eq!(
            head,
            text_command(&fixture.repo, &["rev-parse", "HEAD"])
                .await
                .unwrap()
        );
        assert!(!is_dirty(&fixture.repo).await.unwrap());
    }

    struct Fixture {
        root: PathBuf,
        repo: PathBuf,
        data: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("todex-git-workspace-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(root.join("repo")).unwrap();
            let root = fs::canonicalize(root).unwrap();
            Self {
                repo: root.join("repo"),
                data: root.join("data"),
                root,
            }
        }
        async fn action(&self, operation: GitOperation) -> Result<GitOperationResponse> {
            operate(
                std::slice::from_ref(&self.root),
                &self.data,
                &self.repo,
                &operation,
            )
            .await
        }
        async fn seed(&self) {
            self.action(GitOperation::Init {}).await.unwrap();
            text_command(&self.repo, &["config", "user.name", "Test"])
                .await
                .unwrap();
            text_command(
                &self.repo,
                &["config", "user.email", "test@example.invalid"],
            )
            .await
            .unwrap();
            fs::write(self.repo.join("README.md"), "initial\n").unwrap();
            text_command(&self.repo, &["add", "README.md"])
                .await
                .unwrap();
            text_command(
                &self.repo,
                &[
                    "-c",
                    "commit.gpgSign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "commit",
                    "-m",
                    "Initial",
                ],
            )
            .await
            .unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn init_branch_and_worktree_lifecycle_preserves_commits_and_branches() {
        let fixture = Fixture::new();
        let before = snapshot(std::slice::from_ref(&fixture.root), &fixture.repo)
            .await
            .unwrap();
        assert!(!before.initialized);
        fixture.action(GitOperation::Init {}).await.unwrap();
        let initialized = snapshot(std::slice::from_ref(&fixture.root), &fixture.repo)
            .await
            .unwrap();
        assert!(initialized.initialized);
        assert!(initialized.branches.is_empty()); // init deliberately creates no commit
        assert!(start_commit(&fixture.repo, None).await.is_err());
        text_command(&fixture.repo, &["config", "user.name", "Test"])
            .await
            .unwrap();
        text_command(
            &fixture.repo,
            &["config", "user.email", "test@example.invalid"],
        )
        .await
        .unwrap();
        text_command(
            &fixture.repo,
            &[
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--allow-empty",
                "-m",
                "Initial",
            ],
        )
        .await
        .unwrap();
        let before_branch = snapshot(std::slice::from_ref(&fixture.root), &fixture.repo)
            .await
            .unwrap()
            .current_branch;
        fixture
            .action(GitOperation::CreateBranch {
                branch_name: "feature".into(),
                start_point: None,
            })
            .await
            .unwrap();
        assert_eq!(
            snapshot(std::slice::from_ref(&fixture.root), &fixture.repo)
                .await
                .unwrap()
                .current_branch,
            before_branch
        );
        fixture
            .action(GitOperation::SwitchBranch {
                branch_name: "feature".into(),
            })
            .await
            .unwrap();
        let tree = fixture.root.join("linked tree");
        fixture
            .action(GitOperation::CreateWorktree {
                path: tree.display().to_string(),
                branch_name: "linked".into(),
                start_point: Some("feature".into()),
            })
            .await
            .unwrap();
        let state = snapshot(std::slice::from_ref(&fixture.root), &fixture.repo)
            .await
            .unwrap();
        assert_eq!(state.current_branch, "feature");
        assert_eq!(state.worktrees.len(), 2);
        assert!(state.worktrees[0].main && state.worktrees[0].current);
        assert!(state.worktrees[1].accessible && !state.worktrees[1].dirty);
        assert_eq!(
            state
                .branches
                .iter()
                .find(|branch| branch.name == "linked")
                .unwrap()
                .worktree_path
                .as_deref(),
            tree.to_str()
        );
        assert!(fixture
            .action(GitOperation::SwitchBranch {
                branch_name: "linked".into()
            })
            .await
            .is_err());
        fixture
            .action(GitOperation::RemoveWorktree {
                path: tree.display().to_string(),
            })
            .await
            .unwrap();
        assert!(!tree.exists());
        assert!(snapshot(std::slice::from_ref(&fixture.root), &fixture.repo)
            .await
            .unwrap()
            .branches
            .iter()
            .any(|branch| branch.name == "linked"));
        let duplicate_branch = fixture
            .action(GitOperation::CreateWorktree {
                path: tree.display().to_string(),
                branch_name: "linked".into(),
                start_point: None,
            })
            .await;
        assert!(
            matches!(duplicate_branch, Err(AppError::GitCommandFailed { .. })),
            "A local Git command that exits non-zero is an ordinary failure: {duplicate_branch:?}"
        );
        assert!(!tree.exists());
    }

    #[tokio::test]
    async fn nested_workspace_never_lists_or_initializes_a_parent_repository() {
        let fixture = Fixture::new();
        fixture.seed().await;
        let nested = fixture.repo.join("nested");
        fs::create_dir(&nested).unwrap();
        let before = start_commit(&fixture.repo, None).await.unwrap();
        let read_error = snapshot(std::slice::from_ref(&fixture.root), &nested)
            .await
            .unwrap_err();
        assert!(
            matches!(read_error, AppError::InvalidRequest(ref message) if message.contains("请选择仓库根目录"))
        );
        let init_error = operate(
            std::slice::from_ref(&fixture.root),
            &fixture.data,
            &nested,
            &GitOperation::Init {},
        )
        .await
        .unwrap_err();
        assert!(
            matches!(init_error, AppError::InvalidRequest(ref message) if message.contains("请选择仓库根目录"))
        );
        assert!(!nested.join(".git").exists());
        assert_eq!(start_commit(&fixture.repo, None).await.unwrap(), before);
    }

    #[tokio::test]
    async fn unsafe_refs_dirty_switches_and_worktree_deletions_are_rejected() {
        let fixture = Fixture::new();
        fixture.seed().await;
        for name in [
            "-f",
            "@{-1}",
            "a..b",
            "feature\nnext",
            "refs/heads/../../escape",
        ] {
            assert!(
                fixture
                    .action(GitOperation::CreateBranch {
                        branch_name: name.into(),
                        start_point: None
                    })
                    .await
                    .is_err(),
                "{name}"
            );
        }
        fixture
            .action(GitOperation::CreateBranch {
                branch_name: "feature".into(),
                start_point: None,
            })
            .await
            .unwrap();
        fs::write(fixture.repo.join("untracked.txt"), "keep").unwrap();
        assert!(fixture
            .action(GitOperation::SwitchBranch {
                branch_name: "feature".into()
            })
            .await
            .is_err());
        let tree = fixture.root.join("linked");
        fixture
            .action(GitOperation::CreateWorktree {
                path: tree.display().to_string(),
                branch_name: "linked".into(),
                start_point: None,
            })
            .await
            .unwrap();
        let remove = || GitOperation::RemoveWorktree {
            path: tree.display().to_string(),
        };
        fs::write(tree.join("secret.env"), "must keep").unwrap();
        text_command(&tree, &["config", "core.excludesFile", "/dev/null"])
            .await
            .unwrap();
        fs::create_dir_all(fixture.repo.join(".git/info")).unwrap();
        fs::write(fixture.repo.join(".git/info/exclude"), "secret.env\n").unwrap();
        assert!(fixture.action(remove()).await.is_err());
        assert!(tree.join("secret.env").exists());
        fs::remove_file(tree.join("secret.env")).unwrap();
        text_command(&fixture.repo, &["worktree", "lock", tree.to_str().unwrap()])
            .await
            .unwrap();
        assert!(fixture.action(remove()).await.is_err());
        assert!(fixture
            .action(GitOperation::RemoveWorktree {
                path: fixture.repo.display().to_string()
            })
            .await
            .is_err());
        text_command(
            &fixture.repo,
            &["worktree", "unlock", tree.to_str().unwrap()],
        )
        .await
        .unwrap();
        fs::remove_file(tree.join(".git")).unwrap();
        assert!(fixture.action(remove()).await.is_err());
        assert!(tree.join("README.md").exists());
    }

    #[tokio::test]
    async fn rejects_path_escapes_symlink_metadata_and_checkout_filters() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        fixture.seed().await;
        let outside = Fixture::new();
        symlink(&outside.root, fixture.root.join("escape")).unwrap();
        for path in [
            outside.root.join("outside"),
            fixture.root.join("escape/new"),
            fixture.root.join("../new"),
            fixture.repo.clone(),
        ] {
            assert!(fixture
                .action(GitOperation::CreateWorktree {
                    path: path.display().to_string(),
                    branch_name: "new".into(),
                    start_point: None
                })
                .await
                .is_err());
        }
        text_command(
            &fixture.repo,
            &["config", "filter.bad.smudge", "touch should-not-run"],
        )
        .await
        .unwrap();
        assert!(fixture
            .action(GitOperation::SwitchBranch {
                branch_name: "feature".into()
            })
            .await
            .is_err());
        assert!(!fixture.repo.join("should-not-run").exists());
        text_command(&fixture.repo, &["config", "--unset", "filter.bad.smudge"])
            .await
            .unwrap();
        fs::rename(fixture.repo.join(".git"), fixture.root.join("metadata")).unwrap();
        symlink(fixture.root.join("metadata"), fixture.repo.join(".git")).unwrap();
        assert!(fixture
            .action(GitOperation::CreateBranch {
                branch_name: "feature".into(),
                start_point: None
            })
            .await
            .is_err());
    }

    #[tokio::test]
    async fn worktree_creation_makes_missing_parent_directories() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        fixture.seed().await;
        let tree = fixture.root.join("todex/nested/tree");
        fixture
            .action(GitOperation::CreateWorktree {
                path: tree.display().to_string(),
                branch_name: "todex/nested".into(),
                start_point: None,
            })
            .await
            .unwrap();
        assert!(tree.join("README.md").exists());
        assert!(snapshot(std::slice::from_ref(&fixture.root), &fixture.repo)
            .await
            .unwrap()
            .worktrees
            .iter()
            .any(|item| Path::new(&item.path) == tree));
        // A planted symlink in the path can never redirect creation outside roots.
        let outside = Fixture::new();
        symlink(&outside.root, fixture.root.join("escape")).unwrap();
        assert!(fixture
            .action(GitOperation::CreateWorktree {
                path: fixture.root.join("escape/inner/tree").display().to_string(),
                branch_name: "escape".into(),
                start_point: None,
            })
            .await
            .is_err());
        assert!(!outside.root.join("inner").exists());
    }

    #[tokio::test]
    async fn push_uses_only_upstream_and_never_forces_or_follows_tags() {
        struct Daemon(std::process::Child);
        impl Drop for Daemon {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let fixture = Fixture::new();
        fixture.seed().await;
        assert!(fixture.action(GitOperation::Push {}).await.is_err());
        let initial = start_commit(&fixture.repo, None).await.unwrap();
        let bare = fixture.root.join("remote.git");
        fs::create_dir(&bare).unwrap();
        text_command(&bare, &["init", "--bare", "--template="])
            .await
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        // `git daemon` runs `git-daemon` as a child of the `git` wrapper, so
        // killing the wrapper would orphan the daemon; run it directly.
        let exec_path = std::process::Command::new("git")
            .arg("--exec-path")
            .output()
            .unwrap();
        let exec_path = String::from_utf8(exec_path.stdout).unwrap();
        let _daemon = Daemon(
            std::process::Command::new(PathBuf::from(exec_path.trim()).join("git-daemon"))
                .args([
                    "--listen=127.0.0.1",
                    &format!("--port={port}"),
                    "--reuseaddr",
                    "--export-all",
                    "--enable=receive-pack",
                    &format!("--base-path={}", fixture.root.display()),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut ready = false;
        for _ in 0..50 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ready, "loopback Git daemon did not start");
        text_command(
            &fixture.repo,
            &[
                "remote",
                "add",
                "origin",
                &format!("git://127.0.0.1:{port}/remote.git"),
            ],
        )
        .await
        .unwrap();
        text_command(
            &fixture.repo,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "push",
                "origin",
                "HEAD:refs/heads/upstream",
            ],
        )
        .await
        .unwrap();
        let branch = text_command(&fixture.repo, &["branch", "--show-current"])
            .await
            .unwrap();
        for (key, value) in [
            (format!("branch.{}.remote", branch.trim()), "origin"),
            (
                format!("branch.{}.merge", branch.trim()),
                "refs/heads/upstream",
            ),
            ("remote.origin.push".into(), "+HEAD:refs/heads/unrequested"),
            ("remote.origin.mirror".into(), "true"),
            ("push.followTags".into(), "true"),
        ] {
            text_command(&fixture.repo, &["config", &key, value])
                .await
                .unwrap();
        }
        text_command(
            &fixture.repo,
            &[
                "-c",
                "tag.gpgSign=false",
                "tag",
                "-a",
                "unrequested-tag",
                "-m",
                "Tag",
            ],
        )
        .await
        .unwrap();
        text_command(
            &fixture.repo,
            &[
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--allow-empty",
                "-m",
                "Forward",
            ],
        )
        .await
        .unwrap();
        fixture.action(GitOperation::Push {}).await.unwrap();
        let remote_head = text_command(&bare, &["rev-parse", "refs/heads/upstream"])
            .await
            .unwrap();
        assert_eq!(
            remote_head.trim(),
            start_commit(&fixture.repo, None).await.unwrap()
        );
        assert_eq!(
            text_command(&bare, &["for-each-ref", "--format=%(refname)"])
                .await
                .unwrap()
                .trim(),
            "refs/heads/upstream"
        );
        text_command(&fixture.repo, &["reset", "--hard", &initial])
            .await
            .unwrap();
        text_command(
            &fixture.repo,
            &[
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--allow-empty",
                "-m",
                "Diverged",
            ],
        )
        .await
        .unwrap();
        let rejected = fixture.action(GitOperation::Push {}).await;
        assert!(
            matches!(&rejected, Err(AppError::GitCommandFailed { detail, .. })
                if detail.contains("rejected refs/heads/upstream")),
            "a rejected push changed nothing and is not a partial success: {rejected:?}"
        );
        assert_eq!(
            text_command(&bare, &["rev-parse", "refs/heads/upstream"])
                .await
                .unwrap(),
            remote_head
        );
    }

    /// Points the current branch at `origin/main` with the given URL.
    async fn set_upstream(fixture: &Fixture, url: &str) {
        let branch = text_command(&fixture.repo, &["branch", "--show-current"])
            .await
            .unwrap();
        for (key, value) in [
            ("remote.origin.url".to_owned(), url),
            (
                "remote.origin.fetch".to_owned(),
                "+refs/heads/*:refs/remotes/origin/*",
            ),
            (format!("branch.{}.remote", branch.trim()), "origin"),
            (format!("branch.{}.merge", branch.trim()), "refs/heads/main"),
        ] {
            text_command(&fixture.repo, &["config", &key, value])
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn local_path_remotes_allow_reads_and_local_writes_but_refuse_pushes() {
        let fixture = Fixture::new();
        fixture.seed().await;
        let bare = fixture.root.join("origin.git");
        for url in [
            bare.display().to_string(),
            format!("file://{}", bare.display()),
        ] {
            set_upstream(&fixture, &url).await;
            let snapshot = snapshot(std::slice::from_ref(&fixture.root), &fixture.repo)
                .await
                .unwrap();
            assert!(snapshot.initialized && !snapshot.dirty);
            let error = fixture.action(GitOperation::Push {}).await.unwrap_err();
            assert!(
                matches!(&error, AppError::InvalidRequest(message)
                    if message.contains("remote 'origin' points to a local path")),
                "{error:?}"
            );
        } // Operations that never contact the remote still work.
        fixture
            .action(GitOperation::CreateBranch {
                branch_name: "local-only".into(),
                start_point: None,
            })
            .await
            .unwrap();
        fixture
            .action(GitOperation::SwitchBranch {
                branch_name: "local-only".into(),
            })
            .await
            .unwrap();
        let tree = fixture.root.join("linked");
        fixture
            .action(GitOperation::CreateWorktree {
                path: tree.display().to_string(),
                branch_name: "linked".into(),
                start_point: None,
            })
            .await
            .unwrap();
        fixture
            .action(GitOperation::RemoveWorktree {
                path: tree.display().to_string(),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn unreachable_push_remote_is_an_ordinary_failure() {
        let has_ssh = std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|directory| directory.join("ssh").is_file())
        });
        if !has_ssh {
            eprintln!("skipping: no ssh client in PATH");
            return;
        }
        let fixture = Fixture::new();
        fixture.seed().await;
        // Port 1 on loopback refuses the connection before any ref exchange.
        set_upstream(&fixture, "ssh://nobody@127.0.0.1:1/x.git").await;
        let error = fixture.action(GitOperation::Push {}).await.unwrap_err();
        assert!(
            matches!(&error, AppError::GitCommandFailed { operation, .. } if operation == "push"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn successful_quiet_operations_return_empty_output() {
        let fixture = Fixture::new();
        fixture.seed().await;
        let response = fixture
            .action(GitOperation::CreateBranch {
                branch_name: "quiet".into(),
                start_point: None,
            })
            .await
            .unwrap();
        assert_eq!(response.output, "");
    }

    #[test]
    fn push_failures_are_classified_from_porcelain_output() {
        let rejected = classify_push_failure(
            b"To git://example.invalid/r.git\n!\tHEAD:refs/heads/main\t[rejected] (fetch first)\nDone\n",
            b"error: failed to push some refs to 'git://example.invalid/r.git'\n",
        );
        assert!(
            matches!(&rejected, PushFailure::NothingUpdated(detail)
                if detail.starts_with("rejected refs/heads/main: [rejected] (fetch first)")
                    && detail.contains("failed to push some refs")),
            "{rejected:?}"
        );
        assert!(matches!(
            classify_push_failure(
                b"To r\n=\tHEAD:refs/heads/main\t[up to date]\n!\tHEAD:refs/heads/x\t[remote rejected] (hook declined)\nDone\n",
                b""
            ),
            PushFailure::NothingUpdated(_)
        ));
        let host_key = classify_push_failure(
            b"",
            b"Host key verification failed.\nfatal: Could not read from remote repository.\n",
        );
        assert!(
            matches!(&host_key, PushFailure::NothingUpdated(detail)
                if detail.contains("Host key verification failed") && detail.ends_with(HOST_KEY_HINT)),
            "{host_key:?}"
        );
        for stderr in [
            &b"git@example.com: Permission denied (publickey).\n"[..],
            b"ssh: Could not resolve hostname nowhere: Name or service not known\n",
            b"fatal: unable to access 'https://example.invalid/': Could not resolve host\n",
            b"remote: Repository not found.\n",
        ] {
            assert!(
                matches!(
                    classify_push_failure(b"", stderr),
                    PushFailure::NothingUpdated(_)
                ),
                "{}",
                String::from_utf8_lossy(stderr)
            );
        }
        // Any updated ref, an unknown line, or a mid-transfer disconnect may
        // have changed the remote.
        for (stdout, stderr) in [
            (
                &b"To r\n*\tHEAD:refs/heads/new\t[new branch]\n!\tHEAD:refs/heads/x\t[rejected]\nDone\n"[..],
                &b""[..],
            ),
            (b"To r\n \tHEAD:refs/heads/main\tabc..def\nDone\n", b""),
            (b"garbage\n", b""),
            (b"", b"fatal: the remote end hung up unexpectedly\n"),
            (b"", b""),
        ] {
            assert_eq!(
                classify_push_failure(stdout, stderr),
                PushFailure::Uncertain,
                "{}",
                String::from_utf8_lossy(stdout)
            );
        }
    }

    #[test]
    fn push_remote_names_are_restricted_before_config_interpolation() {
        for remote in ["origin", "up-stream_2.mirror", "upstream/fork", "a/b-c/d.e"] {
            assert!(is_plain_remote_name(remote), "{remote}");
        }
        for remote in [
            "",
            "a=b",
            "a.mirror=true -c core.x",
            "evil\nname",
            "a/b=c",
            "a/b c",
            "a/b\n",
            "-origin",
            "/origin",
            "origin/",
            "a//b",
            "a/../b",
            "..",
            "a/./b",
            "é",
        ] {
            assert!(!is_plain_remote_name(remote), "{remote:?}");
        }
    }

    #[tokio::test]
    async fn push_refuses_repository_submodule_config() {
        for (key, value) in [
            ("push.recurseSubmodules", "on-demand"),
            ("submodule.recurse", "true"),
        ] {
            let fixture = Fixture::new();
            fixture.seed().await;
            let branch = text_command(&fixture.repo, &["branch", "--show-current"])
                .await
                .unwrap();
            for (config_key, config_value) in [
                (
                    "remote.origin.url".to_owned(),
                    "https://example.invalid/repo.git",
                ),
                (
                    "remote.origin.fetch".to_owned(),
                    "+refs/heads/*:refs/remotes/origin/*",
                ),
                (format!("branch.{}.remote", branch.trim()), "origin"),
                (format!("branch.{}.merge", branch.trim()), "refs/heads/main"),
                (key.to_owned(), value),
            ] {
                text_command(&fixture.repo, &["config", &config_key, config_value])
                    .await
                    .unwrap();
            }
            let error = fixture
                .action(GitOperation::Push {})
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&key.to_ascii_lowercase())
                    && error.contains("not supported for push"),
                "{error}"
            );
            let _ = fs::remove_dir_all(&fixture.root);
        }
    }

    #[test]
    fn operation_schema_rejects_arbitrary_fields_and_commands() {
        use crate::server::protocol::GitOperationRequest;
        for operation in [
            serde_json::json!({"action":"shell", "command":"rm -rf /"}),
            serde_json::json!({"action":"init", "args":["--bare"]}),
            serde_json::json!({"action":"create-branch", "branchName":"safe", "force":true}),
        ] {
            assert!(serde_json::from_value::<GitOperationRequest>(
                serde_json::json!({"workspacePath":"/workspace", "operation":operation})
            )
            .is_err());
        }
    }
}
