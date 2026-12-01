#![cfg_attr(not(unix), allow(dead_code))]

pub(crate) mod diff;
pub(crate) mod github;
pub(crate) mod log;
pub(crate) mod pull_request;
pub(crate) mod status;
pub(crate) mod workspace;

use std::{
    collections::{HashSet, VecDeque},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use futures_util::{stream, StreamExt};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::{
    error::{AppError, Result},
    external_command::{
        self, bounded_text, prepare_captured, secure_command, CommandLimits, CommandOutput,
        ExternalCommandError,
    },
    server::protocol::{
        GitAction, GitFileChange, GitRepositorySummary, GitRunRequest, GitRunResponse,
        GitScanResponse,
    },
    workspace_paths::{
        canonical_workspace_roots, containing_workspace_root, validate_workspace_directory,
    },
};

/// Git is an external process, so both execution time and captured output are
/// bounded even when a repository contains a very large status or hook log.
pub(crate) const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const GIT_COMMAND_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

const GIT_SCAN_DEPTH: usize = 2;
const GIT_SCAN_CANDIDATE_LIMIT: usize = 512;
/// Candidate `rev-parse` probes are independent and short, so a workspace with
/// hundreds of directories resolves in parallel instead of one git spawn at a
/// time.
const GIT_SCAN_PROBE_CONCURRENCY: usize = 8;
/// Repository summaries are independent read-only status/diff runs; a scan
/// then waits for its slowest repository instead of the sum of all of them.
const GIT_SCAN_SUMMARY_CONCURRENCY: usize = 4;
const GIT_STATUS_FILE_LIMIT: usize = 2_000;
const GIT_UNTRACKED_FILE_LIMIT: u64 = 4 * 1024 * 1024;
const GIT_UNTRACKED_TOTAL_LIMIT: u64 = 32 * 1024 * 1024;
const GIT_ERROR_DETAIL_LIMIT: usize = 512;
const GIT_COMMIT_MESSAGE_LIMIT: usize = 512;
const GIT_RESPONSE_OUTPUT_LIMIT: usize = 1024 * 1024;
const GIT_PATH_OUTPUT_LIMIT: usize = 64 * 1024;
const GIT_METADATA_ENTRY_LIMIT: usize = 100_000;
const GIT_SCAN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a scan or a write waits for its turn. The test suite runs many
/// Git operations at once in one process, sharing these limits, so a loaded
/// run waits longer instead of reporting the capacity busy.
const GIT_SCAN_QUEUE_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(30)
} else {
    Duration::from_secs(2)
};
const GIT_WRITE_QUEUE_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(30)
} else {
    Duration::from_secs(2)
};
const GIT_MUTATION_TIMEOUT: Duration = Duration::from_secs(120);

static GIT_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static GIT_SCAN_SEMAPHORE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

type GitCommandOutput = CommandOutput;

/// Execute only the `git` binary with an explicit argument vector. No shell is
/// involved, and stdin is closed so credential/editor prompts cannot block the
/// HTTP worker indefinitely.
async fn run_git_command(cwd: &Path, args: &[String], operation: &str) -> Result<GitCommandOutput> {
    let mut command = secure_git_command();
    command
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    prepare_captured(&mut command, false);

    run_external_command(command, operation).await
}

/// Like [`run_git_command`], but stdout beyond `limit` bytes is dropped and
/// reported through `truncated` instead of failing the command.
async fn run_git_command_truncated(
    cwd: &Path,
    args: &[String],
    operation: &str,
    limit: usize,
) -> Result<external_command::TruncatedOutput> {
    let mut command = secure_git_command();
    command
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    prepare_captured(&mut command, false);
    let limits = CommandLimits {
        timeout: GIT_COMMAND_TIMEOUT,
        output_limit: limit,
    };
    external_command::run_truncated(command, None, limits)
        .await
        .map_err(|error| match error {
            ExternalCommandError::NotFound => AppError::GitUnavailable,
            ExternalCommandError::TimedOut => AppError::GitCommandTimedOut(operation.to_owned()),
            ExternalCommandError::OutputLimit(limit) => AppError::GitOutputLimitExceeded(limit),
            ExternalCommandError::Spawn(error) | ExternalCommandError::Io(error) => {
                AppError::GitProcess(error.to_string())
            }
        })
}

async fn run_external_command(command: Command, operation: &str) -> Result<GitCommandOutput> {
    let limits = CommandLimits {
        timeout: GIT_COMMAND_TIMEOUT,
        output_limit: GIT_COMMAND_OUTPUT_LIMIT,
    };
    external_command::run(command, None, limits)
        .await
        .map_err(|error| match error {
            ExternalCommandError::NotFound => AppError::GitUnavailable,
            ExternalCommandError::TimedOut => AppError::GitCommandTimedOut(operation.to_owned()),
            ExternalCommandError::OutputLimit(limit) => AppError::GitOutputLimitExceeded(limit),
            ExternalCommandError::Spawn(error) | ExternalCommandError::Io(error) => {
                AppError::GitProcess(error.to_string())
            }
        })
}

fn secure_git_command() -> Command {
    // Keep the runtime environment Git needs for user configuration, locale,
    // network certificates, and SSH agent access. In particular, do not pass
    // daemon configuration or Git's path override variables to hooks/helpers.
    let mut command = secure_command("git");
    command.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
    ]);
    command
}

async fn run_checked(cwd: &Path, args: &[String], operation: &str) -> Result<GitCommandOutput> {
    let output = run_git_command(cwd, args, operation).await?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(command_failure(operation, &output))
    }
}

fn command_failure(operation: &str, output: &GitCommandOutput) -> AppError {
    let detail = bounded_text(&output.stderr, GIT_ERROR_DETAIL_LIMIT);
    let detail = if detail.trim().is_empty() {
        match output.status.code() {
            Some(code) => format!("exit status {code}"),
            None => "process terminated by signal".to_owned(),
        }
    } else {
        detail.trim().to_owned()
    };
    AppError::GitCommandFailed {
        operation: operation.to_owned(),
        detail,
    }
}

pub(crate) async fn scan(
    workspace_roots: &[PathBuf],
    requested_workspace: &Path,
) -> Result<GitScanResponse> {
    let _permit = timeout(GIT_SCAN_QUEUE_TIMEOUT, GIT_SCAN_SEMAPHORE.acquire())
        .await
        .map_err(|_| AppError::Conflict("Git scan capacity is busy".to_owned()))?
        .map_err(|_| AppError::GitProcess("Git scan semaphore is closed".to_owned()))?;
    timeout(
        GIT_SCAN_TIMEOUT,
        scan_inner(workspace_roots, requested_workspace),
    )
    .await
    .map_err(|_| AppError::GitCommandTimedOut("git scan".to_owned()))?
}

async fn scan_inner(
    workspace_roots: &[PathBuf],
    requested_workspace: &Path,
) -> Result<GitScanResponse> {
    let configured_roots = canonical_workspace_roots(workspace_roots);
    let workspace = validate_workspace_directory(&configured_roots, requested_workspace)?;
    let candidates = collect_candidates(&workspace).await?;
    let mut repository_roots = HashSet::new();

    // Probes own their inputs: borrowed async closures trip the higher-ranked
    // `Send` check on the HTTP handler future.
    let args = git_args(&["rev-parse", "--show-toplevel"]);
    let mut probes = stream::iter(candidates)
        .map(|candidate| {
            let args = args.clone();
            async move {
                let output =
                    run_git_command(&candidate, &args, "git rev-parse --show-toplevel").await;
                (candidate, output)
            }
        })
        .buffered(GIT_SCAN_PROBE_CONCURRENCY);
    while let Some((candidate, output)) = probes.next().await {
        let output = output?;
        if !output.status.success() {
            continue;
        }
        if let Some(repository) =
            parse_repository_root(&configured_roots, &candidate, &output.stdout)?
        {
            repository_roots.insert(repository);
        }
    }

    let mut repository_roots: Vec<_> = repository_roots.into_iter().collect();
    repository_roots.sort();
    let mut repositories = Vec::with_capacity(repository_roots.len() + 1);
    let mut summaries = stream::iter(repository_roots)
        .map(|repository| {
            let configured_roots = configured_roots.clone();
            async move {
                let summary = summarize_repository(&configured_roots, &repository).await;
                (repository, summary)
            }
        })
        .buffered(GIT_SCAN_SUMMARY_CONCURRENCY);
    while let Some((repository, summary)) = summaries.next().await {
        match summary {
            Ok(summary) => repositories.push(summary),
            Err(error) if should_propagate_scan_error(&error) => return Err(error),
            Err(error) => repositories.push(summary_error(&repository, error)),
        }
    }

    if !repositories
        .iter()
        .any(|summary| summary.path == workspace.display().to_string())
    {
        repositories.insert(0, uninitialized_summary(&workspace));
    }

    Ok(GitScanResponse { repositories })
}

pub(crate) async fn run(
    workspace_roots: &[PathBuf],
    data_dir: &Path,
    requested_workspace: &Path,
    request: &GitRunRequest,
) -> Result<GitRunResponse> {
    #[cfg(not(unix))]
    {
        let _ = (workspace_roots, data_dir, requested_workspace, request);
        Err(AppError::Unsupported(
            "Git write operations require Unix process-group cleanup".to_owned(),
        ))
    }
    #[cfg(unix)]
    {
        run_supported(workspace_roots, data_dir, requested_workspace, request).await
    }
}

#[cfg(unix)]
async fn run_supported(
    workspace_roots: &[PathBuf],
    data_dir: &Path,
    requested_workspace: &Path,
    request: &GitRunRequest,
) -> Result<GitRunResponse> {
    let configured_roots = canonical_workspace_roots(workspace_roots);
    let workspace = validate_workspace_directory(&configured_roots, requested_workspace)?;
    validate_run_request(request)?;
    let _write_guard = timeout(GIT_WRITE_QUEUE_TIMEOUT, GIT_WRITE_LOCK.lock())
        .await
        .map_err(|_| AppError::Conflict("Git write capacity is busy".to_owned()))?;

    match timeout(
        GIT_MUTATION_TIMEOUT,
        run_locked(&configured_roots, data_dir, &workspace, request),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(AppError::GitPartialSuccess {
            repository_path: workspace.display().to_string(),
            operation: "Git action reached its total deadline".to_owned(),
            detail: "repository or remote state may have changed; refresh before retrying"
                .to_owned(),
        }),
    }
}

async fn run_locked(
    configured_roots: &[PathBuf],
    data_dir: &Path,
    workspace: &Path,
    request: &GitRunRequest,
) -> Result<GitRunResponse> {
    let repository = resolve_repository(configured_roots, workspace).await?;
    let repository = match (&request.action, repository) {
        (GitAction::Initial, Some(repository)) if repository == workspace => repository,
        (GitAction::Initial, Some(_)) => {
            return Err(AppError::InvalidRequest(
                "initial requires the exact repository root or an uninitialized directory"
                    .to_owned(),
            ));
        }
        (GitAction::Initial, None) => workspace.to_path_buf(),
        (_, Some(repository)) if repository == workspace => repository,
        (_, Some(_)) => {
            return Err(AppError::InvalidRequest(
                "workspacePath must identify the exact repository root".to_owned(),
            ));
        }
        (_, None) => return Err(AppError::GitRepositoryNotFound),
    };
    if repository.join(".git").exists() {
        validate_mutation_repository_metadata(configured_roots, &repository).await?;
        validate_mutation_execution_config(&repository).await?;
        // Refuse a push the remote cannot get before commit-push commits.
        if request.action.is_push() {
            validate_remote_execution_config(&repository).await?;
        }
    }
    if request.action == GitAction::Initial {
        let head = run_git_command(
            &repository,
            &git_args(&["rev-parse", "--verify", "HEAD"]),
            "git rev-parse --verify HEAD",
        )
        .await?;
        if head.status.success() {
            return Err(AppError::InvalidRequest(
                "initial is only valid before the first commit".to_owned(),
            ));
        }
    }
    let hooks_path = prepare_disabled_hooks_directory(data_dir).await?;

    let mut output = String::new();
    match request.action {
        GitAction::Initial => {
            run_step(&repository, git_args(&["init"]), "git init", &mut output).await?;
            validate_mutation_repository_metadata(configured_roots, &repository).await?;
            validate_mutation_execution_config(&repository).await?;
            if request.include_unstaged {
                run_step(
                    &repository,
                    mutation_git_args(&hooks_path, &["add", "-A"]),
                    "git add -A",
                    &mut output,
                )
                .await?;
            }
            let message = commit_message(request.message.as_deref(), "Initial commit")?;
            run_step(
                &repository,
                mutation_git_args_owned(
                    &hooks_path,
                    vec!["commit".to_owned(), "-m".to_owned(), message],
                ),
                "git commit",
                &mut output,
            )
            .await?;
        }
        GitAction::Commit | GitAction::CommitPush => {
            if request.include_unstaged {
                run_step(
                    &repository,
                    mutation_git_args(&hooks_path, &["add", "-A"]),
                    "git add -A",
                    &mut output,
                )
                .await?;
            }
            let summary = summarize_repository(configured_roots, &repository).await?;
            let fallback = format_commit_message(&summary);
            let message = commit_message(request.message.as_deref(), &fallback)?;
            run_step(
                &repository,
                mutation_git_args_owned(
                    &hooks_path,
                    vec!["commit".to_owned(), "-m".to_owned(), message],
                ),
                "git commit",
                &mut output,
            )
            .await?;
            if request.action.is_push() {
                validate_push_execution_config(&repository).await?;
                if let Err(error) = run_step(
                    &repository,
                    mutation_git_args(&hooks_path, PUSH_ARGS),
                    "git push",
                    &mut output,
                )
                .await
                {
                    return Err(AppError::GitPartialSuccess {
                        repository_path: repository.display().to_string(),
                        operation: "commit succeeded but push failed".to_owned(),
                        detail: truncate_text(&error.to_string(), GIT_ERROR_DETAIL_LIMIT),
                    });
                }
            }
        }
        GitAction::Push => {
            validate_push_execution_config(&repository).await?;
            run_step(
                &repository,
                mutation_git_args(&hooks_path, PUSH_ARGS),
                "git push",
                &mut output,
            )
            .await?;
        }
    }

    // Git printed nothing: clients show their own localized confirmation.
    Ok(GitRunResponse {
        repository_path: repository.display().to_string(),
        action: request.action.clone(),
        output,
    })
}

fn validate_run_request(request: &GitRunRequest) -> Result<()> {
    if matches!(request.action, GitAction::Push) && request.message.is_some() {
        return Err(AppError::InvalidRequest(
            "message is only valid for commit actions".to_owned(),
        ));
    }
    if let Some(message) = request.message.as_deref() {
        if message.len() > GIT_COMMIT_MESSAGE_LIMIT {
            return Err(AppError::InvalidRequest(format!(
                "commit message exceeds {GIT_COMMIT_MESSAGE_LIMIT} bytes"
            )));
        }
        if message.as_bytes().contains(&0) {
            return Err(AppError::InvalidRequest(
                "commit message cannot contain NUL".to_owned(),
            ));
        }
        if message
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
        {
            return Err(AppError::InvalidRequest(
                "commit message contains an unsupported control character".to_owned(),
            ));
        }
    }
    Ok(())
}

fn commit_message(message: Option<&str>, fallback: &str) -> Result<String> {
    let selected = message
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .unwrap_or(fallback)
        .to_owned();
    if selected.len() > GIT_COMMIT_MESSAGE_LIMIT {
        return Err(AppError::InvalidRequest(format!(
            "commit message exceeds {GIT_COMMIT_MESSAGE_LIMIT} bytes"
        )));
    }
    Ok(selected)
}

async fn prepare_disabled_hooks_directory(data_dir: &Path) -> Result<PathBuf> {
    tokio::fs::create_dir_all(data_dir).await?;
    let hooks_path = data_dir.join("git-hooks-disabled");
    match tokio::fs::symlink_metadata(&hooks_path).await {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(AppError::GitProcess(
                "disabled hooks path is not a real directory".to_owned(),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            tokio::fs::create_dir(&hooks_path).await?;
        }
        Err(error) => return Err(AppError::Io(error)),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&hooks_path, std::fs::Permissions::from_mode(0o700)).await?;
    }
    let canonical_data_dir = std::fs::canonicalize(data_dir)?;
    let canonical_hooks_path = std::fs::canonicalize(&hooks_path)?;
    if !canonical_hooks_path.starts_with(&canonical_data_dir) {
        return Err(AppError::GitProcess(
            "disabled hooks path escapes the data directory".to_owned(),
        ));
    }
    Ok(canonical_hooks_path)
}

/// Config check before any Git write (`/v2/git/run`, `/v2/git/operation`):
/// everything [`validate_read_execution_config`] refuses, plus URL rewrites
/// and remote URLs that select a custom transport (`<helper>::`, unknown
/// schemes). Local-path remotes are allowed here; see
/// [`validate_remote_execution_config`].
async fn validate_mutation_execution_config(repository: &Path) -> Result<()> {
    for listing in repository_config_listings(repository).await? {
        validate_executable_config_entries(&listing)?;
    }
    Ok(())
}

/// Additional check before an operation that contacts a remote (push, and
/// the push of commit-push before anything is committed): every remote must
/// use an http(s), ssh, git or scp-like URL, so local-path and `file://`
/// remotes are refused with a clear message.
async fn validate_remote_execution_config(repository: &Path) -> Result<()> {
    for listing in repository_config_listings(repository).await? {
        validate_config_entries(&listing, ConfigCheck::Remote)?;
    }
    Ok(())
}

/// Config check before read-only Git commands (status, log, diff, workspace
/// snapshots, scans). Reads never contact a remote, so remote URLs and URL
/// rewrites are accepted; only config that can run a program while Git reads
/// the repository (filters and helper programs) is refused.
async fn validate_read_execution_config(repository: &Path) -> Result<()> {
    for listing in repository_config_listings(repository).await? {
        validate_read_config_entries(&listing)?;
    }
    Ok(())
}

/// Checks the repository's own config before a push; see
/// [`validate_push_config_entries`].
async fn validate_push_execution_config(repository: &Path) -> Result<()> {
    for listing in repository_config_listings(repository).await? {
        validate_push_config_entries(&listing)?;
    }
    Ok(())
}

/// The repository-scoped config (`--local`, plus `--worktree` when enabled
/// and present) as `git config --null --list` output, includes resolved.
async fn repository_config_listings(repository: &Path) -> Result<Vec<Vec<u8>>> {
    let local = run_checked(
        repository,
        &git_args(&["config", "--local", "--includes", "--null", "--list"]),
        "git config --local --includes --list",
    )
    .await?;
    let mut listings = vec![local.stdout];
    // Git refuses --worktree once linked worktrees exist unless the extension
    // is enabled. Without it, local config is already the effective repo scope.
    let extension = run_git_command(
        repository,
        &git_args(&[
            "config",
            "--local",
            "--bool",
            "--get",
            "extensions.worktreeConfig",
        ]),
        "git config extensions.worktreeConfig",
    )
    .await?;
    if extension.status.success()
        && extension.stdout.starts_with(b"true")
        && worktree_config_exists(repository).await?
    {
        let worktree = run_checked(
            repository,
            &git_args(&["config", "--worktree", "--includes", "--null", "--list"]),
            "git config --worktree --includes --list",
        )
        .await?;
        listings.push(worktree.stdout);
    } else if !extension.status.success() && extension.status.code() != Some(1) {
        return Err(AppError::GitProcess(
            "Cannot inspect worktree configuration".to_owned(),
        ));
    }
    Ok(listings)
}

/// `extensions.worktreeConfig` only enables the per-worktree config file; Git
/// creates it lazily, and `git config --worktree --list` fails while it is
/// absent. A missing file holds no settings, so there is nothing to inspect.
async fn worktree_config_exists(repository: &Path) -> Result<bool> {
    let output = run_checked(
        repository,
        &git_args(&["rev-parse", "--git-path", "config.worktree"]),
        "git rev-parse --git-path config.worktree",
    )
    .await?;
    let path = std::str::from_utf8(&output.stdout)
        .map_err(|_| AppError::GitProcess("Cannot locate worktree configuration".to_owned()))?
        .trim_end_matches(['\r', '\n']);
    if path.is_empty() {
        return Err(AppError::GitProcess(
            "Cannot locate worktree configuration".to_owned(),
        ));
    }
    // Relative paths from --git-path are relative to the command's directory.
    match tokio::fs::symlink_metadata(repository.join(path)).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(AppError::GitProcess(format!(
            "Cannot inspect worktree configuration: {error}"
        ))),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigCheck {
    /// Read-only commands: filters and helper programs only.
    Read,
    /// Local writes: also URL rewrites and custom-transport remote URLs.
    Mutation,
    /// Operations that contact a remote: also local-path remotes.
    Remote,
}

fn validate_executable_config_entries(output: &[u8]) -> Result<()> {
    validate_config_entries(output, ConfigCheck::Mutation)
}

fn validate_read_config_entries(output: &[u8]) -> Result<()> {
    validate_config_entries(output, ConfigCheck::Read)
}

fn validate_config_entries(output: &[u8], check: ConfigCheck) -> Result<()> {
    for entry in output.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let key_end = entry
            .iter()
            .position(|byte| matches!(*byte, b'\n' | b'='))
            .unwrap_or(entry.len());
        let original_key = String::from_utf8_lossy(&entry[..key_end]);
        let key = original_key.to_ascii_lowercase();
        let value = entry
            .get(key_end.saturating_add(1)..)
            .map(String::from_utf8_lossy)
            .unwrap_or_default();
        let executable_filter = key.starts_with("filter.")
            && (key.ends_with(".clean") || key.ends_with(".process") || key.ends_with(".smudge"));
        let executable_helper = key == "core.sshcommand"
            || key == "core.gitproxy"
            || key == "core.askpass"
            || key == "credential.helper"
            || (key.starts_with("credential.") && key.ends_with(".helper"))
            || key == "gpg.program"
            || (key.starts_with("gpg.") && key.ends_with(".program"))
            || (key.starts_with("remote.") && key.ends_with(".vcs"));
        if executable_filter || executable_helper {
            return Err(AppError::InvalidRequest(format!(
                "repository-local executable Git config is not supported: {key}"
            )));
        }
        if check == ConfigCheck::Read {
            continue;
        }
        let remote_url =
            key.starts_with("remote.") && (key.ends_with(".url") || key.ends_with(".pushurl"));
        let remote_url_rewrite = key.starts_with("url.")
            && (key.ends_with(".insteadof") || key.ends_with(".pushinsteadof"));
        if remote_url && is_local_path_remote_url(&value) {
            if check == ConfigCheck::Mutation {
                // Local writes never contact the remote.
                continue;
            }
            // `remote.<name>.url`: the name keeps its original case.
            let name = original_key
                .get("remote.".len()..original_key.rfind('.').unwrap_or(original_key.len()))
                .unwrap_or_default();
            return Err(AppError::InvalidRequest(format!(
                "remote '{name}' points to a local path; TodeX does not push to local-path \
                 remotes (push from a terminal, or point the remote at an http(s), ssh or git URL)"
            )));
        }
        if remote_url_rewrite || (remote_url && !is_supported_remote_url(&value)) {
            return Err(AppError::InvalidRequest(format!(
                "repository-local executable Git config is not supported: {key}"
            )));
        }
    }
    Ok(())
}

/// A remote that Git would reach through the local `file` transport: a
/// `file://` URL, or a value with neither a URL scheme nor an scp-style
/// `host:path` prefix (Git reads those as filesystem paths).
fn is_local_path_remote_url(value: &str) -> bool {
    let value = value.trim();
    if value.to_ascii_lowercase().starts_with("file://") {
        return true;
    }
    if value.is_empty() || value.contains("://") || value.contains("::") {
        return false;
    }
    if value.starts_with(['/', '.', '\\', '~']) {
        return true;
    }
    match value.split_once(':') {
        Some((host, _)) => host.is_empty() || host.contains(['/', '\\']),
        None => true,
    }
}

/// A push runs with submodule recursion off (see [`PUSH_ARGS`]), which
/// overrides repository config. Config that asks for recursion is refused as
/// well, so a repository never silently expects a submodule push; ordinary
/// submodule entries (`git submodule init` writes `submodule.<name>.*`) are
/// left alone because nothing reads them without recursion.
fn validate_push_config_entries(output: &[u8]) -> Result<()> {
    for entry in output.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let key_end = entry
            .iter()
            .position(|byte| matches!(*byte, b'\n' | b'='))
            .unwrap_or(entry.len());
        let key = String::from_utf8_lossy(&entry[..key_end]).to_ascii_lowercase();
        if key == "push.recursesubmodules" || key == "submodule.recurse" {
            return Err(AppError::InvalidRequest(format!(
                "repository-local submodule Git config is not supported for push: {key}; \
                 TodeX pushes only the current repository, so remove the setting or push \
                 from a terminal"
            )));
        }
    }
    Ok(())
}

fn is_supported_remote_url(value: &str) -> bool {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    if ["http://", "https://", "ssh://", "git://"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }
    if value.is_empty()
        || value.starts_with(['/', '.', '\\'])
        || value.contains("://")
        || value.contains("::")
        || value.contains(['\n', '\r', '\0'])
    {
        return false;
    }
    let Some((host, path)) = value.split_once(':') else {
        return false;
    };
    !host.is_empty() && !path.is_empty() && !host.contains(['/', '\\'])
}

/// `git push` without submodule recursion, whatever the config says.
const PUSH_ARGS: &[&str] = &[
    "-c",
    "submodule.recurse=false",
    "push",
    "--recurse-submodules=no",
];

fn mutation_git_args(hooks_path: &Path, values: &[&str]) -> Vec<String> {
    mutation_git_args_owned(hooks_path, git_args(values))
}

fn mutation_git_args_owned(hooks_path: &Path, values: Vec<String>) -> Vec<String> {
    let mut args = vec![
        "-c".to_owned(),
        format!("core.hooksPath={}", hooks_path.display()),
        "-c".to_owned(),
        "commit.gpgSign=false".to_owned(),
        "-c".to_owned(),
        "push.gpgSign=false".to_owned(),
        "-c".to_owned(),
        "protocol.ext.allow=never".to_owned(),
        "-c".to_owned(),
        "protocol.file.allow=never".to_owned(),
    ];
    args.extend(values);
    args
}

fn format_commit_message(summary: &GitRepositorySummary) -> String {
    let count = summary.files.len();
    format!(
        "Update {count} file{} in {}",
        if count == 1 { "" } else { "s" },
        summary.name
    )
}

async fn run_step(
    cwd: &Path,
    args: Vec<String>,
    operation: &str,
    output: &mut String,
) -> Result<()> {
    let command_output = run_checked(cwd, &args, operation).await?;
    append_output(output, &command_output.stdout);
    append_output(output, &command_output.stderr);
    Ok(())
}

fn append_output(destination: &mut String, bytes: &[u8]) {
    let text = bounded_text(bytes, GIT_RESPONSE_OUTPUT_LIMIT);
    let text = text.trim();
    if text.is_empty() || destination.len() >= GIT_RESPONSE_OUTPUT_LIMIT {
        return;
    }
    if !destination.is_empty() {
        destination.push('\n');
    }
    let remaining = GIT_RESPONSE_OUTPUT_LIMIT.saturating_sub(destination.len());
    destination.push_str(&truncate_text(text, remaining));
}

async fn resolve_repository(
    configured_roots: &[PathBuf],
    workspace: &Path,
) -> Result<Option<PathBuf>> {
    let args = git_args(&["rev-parse", "--show-toplevel"]);
    let output = run_git_command(workspace, &args, "git rev-parse --show-toplevel").await?;
    if !output.status.success() {
        return Ok(None);
    }
    parse_repository_root(configured_roots, workspace, &output.stdout)
}

async fn validate_repository_metadata(
    configured_roots: &[PathBuf],
    repository: &Path,
) -> Result<()> {
    repository_metadata_roots(configured_roots, repository)
        .await
        .map(|_| ())
}

async fn repository_metadata_roots(
    configured_roots: &[PathBuf],
    repository: &Path,
) -> Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    for (arguments, operation) in [
        (
            ["rev-parse", "--absolute-git-dir"],
            "git rev-parse --absolute-git-dir",
        ),
        (
            ["rev-parse", "--git-common-dir"],
            "git rev-parse --git-common-dir",
        ),
    ] {
        let output = run_checked(repository, &git_args(&arguments), operation).await?;
        let path = parse_git_path_output(&output.stdout)?;
        let path = if path.is_absolute() {
            path
        } else {
            repository.join(path)
        };
        let canonical = std::fs::canonicalize(&path)?;
        if !canonical.is_dir() || containing_workspace_root(configured_roots, &canonical).is_none()
        {
            return Err(AppError::WorkspacePathOutsideRoot);
        }
        if !is_canonical_git_path(&path, &canonical) {
            return Err(AppError::InvalidRequest(
                "Git metadata paths cannot contain symbolic links".to_owned(),
            ));
        }
        if !roots.contains(&canonical) {
            roots.push(canonical);
        }
    }
    Ok(roots)
}

async fn validate_mutation_repository_metadata(
    configured_roots: &[PathBuf],
    repository: &Path,
) -> Result<()> {
    let roots = repository_metadata_roots(configured_roots, repository).await?;
    let mut entry_count = 0_usize;
    for root in roots {
        validate_metadata_root(&root, &mut entry_count).await?;
    }
    Ok(())
}

async fn validate_metadata_root(root: &Path, entry_count: &mut usize) -> Result<()> {
    validate_real_directory(root).await?;
    let mut entries = tokio::fs::read_dir(root).await?;
    while let Some(entry) = entries.next_entry().await? {
        count_metadata_entry(entry_count)?;
        if entry.file_type().await?.is_symlink() {
            return Err(unsupported_metadata_layout(&entry.path()));
        }
    }

    for directory in ["refs", "logs", "reftable"] {
        validate_metadata_subtree(&root.join(directory), entry_count).await?;
    }
    validate_object_metadata(&root.join("objects"), entry_count).await
}

async fn validate_object_metadata(objects: &Path, entry_count: &mut usize) -> Result<()> {
    if !validate_optional_real_directory(objects).await? {
        return Ok(());
    }
    let info = objects.join("info");
    for alternate in [info.join("alternates"), info.join("http-alternates")] {
        match tokio::fs::symlink_metadata(&alternate).await {
            Ok(_) => {
                return Err(AppError::InvalidRequest(format!(
                    "Git object alternates are not supported for write operations: {}",
                    alternate.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(AppError::Io(error)),
        }
    }

    let mut entries = tokio::fs::read_dir(objects).await?;
    while let Some(entry) = entries.next_entry().await? {
        count_metadata_entry(entry_count)?;
        let file_type = entry.file_type().await?;
        if file_type.is_symlink() {
            return Err(unsupported_metadata_layout(&entry.path()));
        }
        if file_type.is_dir() {
            let name = entry.file_name();
            if name == "info" || name == "pack" {
                validate_metadata_subtree(&entry.path(), entry_count).await?;
            }
        }
    }
    Ok(())
}

async fn validate_metadata_subtree(path: &Path, entry_count: &mut usize) -> Result<()> {
    if !validate_optional_real_directory(path).await? {
        return Ok(());
    }
    let mut queue = VecDeque::from([path.to_path_buf()]);
    while let Some(directory) = queue.pop_front() {
        let mut entries = tokio::fs::read_dir(&directory).await?;
        while let Some(entry) = entries.next_entry().await? {
            count_metadata_entry(entry_count)?;
            let file_type = entry.file_type().await?;
            if file_type.is_symlink() {
                return Err(unsupported_metadata_layout(&entry.path()));
            }
            if file_type.is_dir() {
                queue.push_back(entry.path());
            }
        }
    }
    Ok(())
}

async fn validate_optional_real_directory(path: &Path) -> Result<bool> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            Err(unsupported_metadata_layout(path))
        }
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(AppError::Io(error)),
    }
}

async fn validate_real_directory(path: &Path) -> Result<()> {
    if validate_optional_real_directory(path).await? {
        Ok(())
    } else {
        Err(AppError::GitRepositoryNotFound)
    }
}

fn count_metadata_entry(entry_count: &mut usize) -> Result<()> {
    *entry_count = entry_count.saturating_add(1);
    if *entry_count > GIT_METADATA_ENTRY_LIMIT {
        return Err(AppError::InvalidRequest(format!(
            "Git metadata exceeds the {GIT_METADATA_ENTRY_LIMIT} entry validation limit"
        )));
    }
    Ok(())
}

fn unsupported_metadata_layout(path: &Path) -> AppError {
    AppError::InvalidRequest(format!(
        "symbolic links are not supported in Git write metadata: {}",
        path.display()
    ))
}

fn parse_repository_root(
    configured_roots: &[PathBuf],
    cwd: &Path,
    bytes: &[u8],
) -> Result<Option<PathBuf>> {
    if bytes.iter().all(|byte| matches!(*byte, b'\n' | b'\r')) {
        return Ok(None);
    }
    let path = parse_git_path_output(bytes)?;
    let path = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    let canonical = std::fs::canonicalize(&path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            AppError::GitRepositoryNotFound
        } else {
            AppError::Io(error)
        }
    })?;
    if containing_workspace_root(configured_roots, &canonical).is_none() {
        return Err(AppError::WorkspacePathOutsideRoot);
    }
    if !canonical.is_dir() {
        return Err(AppError::GitRepositoryNotFound);
    }
    Ok(Some(canonical))
}

/// Whether a path Git printed is already `canonical`, i.e. resolving it
/// followed no symbolic link.
#[cfg(not(windows))]
fn is_canonical_git_path(reported: &Path, canonical: &Path) -> bool {
    reported == canonical
}

/// Windows canonical paths carry a `\\?\` verbatim prefix and Git prints
/// `/` separators, so both are normalized before comparing. Nothing is
/// resolved and case still matters: a path through a link still differs.
#[cfg(windows)]
fn is_canonical_git_path(reported: &Path, canonical: &Path) -> bool {
    fn plain(path: &Path) -> Option<String> {
        let path = path.to_str()?.replace('/', "\\");
        Some(if let Some(rest) = path.strip_prefix("\\\\?\\UNC\\") {
            format!("\\\\{rest}")
        } else if let Some(rest) = path.strip_prefix("\\\\?\\") {
            rest.to_owned()
        } else {
            path
        })
    }
    matches!((plain(reported), plain(canonical)), (Some(a), Some(b)) if a == b)
}

fn parse_git_path_output(bytes: &[u8]) -> Result<PathBuf> {
    if bytes.len() > GIT_PATH_OUTPUT_LIMIT {
        return Err(AppError::GitProcess(format!(
            "Git path output exceeds {GIT_PATH_OUTPUT_LIMIT} bytes"
        )));
    }
    let raw = std::str::from_utf8(bytes)
        .map_err(|_| AppError::GitProcess("Git returned a non-UTF-8 path".to_owned()))?
        .trim_end_matches(['\n', '\r']);
    if raw.is_empty() || raw.as_bytes().contains(&0) || raw.contains(['\n', '\r']) {
        return Err(AppError::GitProcess(
            "Git returned an invalid path".to_owned(),
        ));
    }
    Ok(PathBuf::from(raw))
}

async fn collect_candidates(workspace: &Path) -> Result<Vec<PathBuf>> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([(workspace.to_path_buf(), 0_usize)]);
    while let Some((directory, depth)) = queue.pop_front() {
        if !seen.insert(directory.clone()) {
            continue;
        }
        candidates.push(directory.clone());
        if candidates.len() > GIT_SCAN_CANDIDATE_LIMIT {
            return Err(AppError::GitScanLimitExceeded);
        }
        if depth >= GIT_SCAN_DEPTH {
            continue;
        }

        let mut entries = match tokio::fs::read_dir(&directory).await {
            Ok(entries) => entries,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                ) =>
            {
                continue;
            }
            Err(error) => return Err(AppError::Io(error)),
        };
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().to_string();
            if should_skip_directory(&name) {
                continue;
            }
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(AppError::Io(error)),
            };
            if !file_type.is_dir() {
                continue;
            }
            let child = match std::fs::canonicalize(entry.path()) {
                Ok(child) if child.starts_with(workspace) => child,
                Ok(_) => continue,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(AppError::Io(error)),
            };
            if candidates
                .len()
                .saturating_add(queue.len())
                .saturating_add(1)
                > GIT_SCAN_CANDIDATE_LIMIT
            {
                return Err(AppError::GitScanLimitExceeded);
            }
            queue.push_back((child, depth + 1));
        }
    }
    candidates.sort();
    Ok(candidates)
}

fn should_skip_directory(name: &str) -> bool {
    matches!(name, ".git" | "node_modules" | "target")
}

async fn summarize_repository(
    configured_roots: &[PathBuf],
    repository: &Path,
) -> Result<GitRepositorySummary> {
    let repository = validate_workspace_directory(configured_roots, repository)?;
    validate_repository_metadata(configured_roots, &repository).await?;
    // Status and diff below may evaluate file contents through filters.
    validate_read_execution_config(&repository).await?;
    let branch_output = run_git_command(
        &repository,
        &git_args(&["branch", "--show-current"]),
        "git branch --show-current",
    )
    .await?;
    let branch = if branch_output.status.success() {
        let branch = bounded_text(&branch_output.stdout, GIT_ERROR_DETAIL_LIMIT)
            .trim()
            .to_owned();
        if branch.is_empty() {
            "HEAD".to_owned()
        } else {
            branch
        }
    } else {
        "HEAD".to_owned()
    };

    let status = run_checked(
        &repository,
        &git_args(&["status", "--short", "--untracked-files=all"]),
        "git status --short",
    )
    .await?;
    let parsed_status = parse_status(&status.stdout);
    let untracked_additions =
        count_untracked_lines(&repository, &parsed_status.untracked_paths).await?;

    let diff = run_git_command(
        &repository,
        &git_args(&[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--numstat",
            "HEAD",
        ]),
        "git diff --numstat HEAD",
    )
    .await?;
    let (mut additions, deletions) = if diff.status.success() {
        parse_numstat(&diff.stdout)
    } else {
        (0, 0)
    };
    additions = additions.saturating_add(untracked_additions);

    let head = run_git_command(
        &repository,
        &git_args(&["rev-parse", "--verify", "HEAD"]),
        "git rev-parse --verify HEAD",
    )
    .await?;

    let path = repository.display().to_string();
    let name = repository
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&path)
        .to_owned();
    Ok(GitRepositorySummary {
        path,
        name,
        branch,
        files: parsed_status.files,
        additions,
        deletions,
        initial_eligible: !head.status.success(),
        error: None,
        files_truncated: parsed_status.files_truncated,
    })
}

#[derive(Debug)]
struct ParsedStatus {
    files: Vec<GitFileChange>,
    untracked_paths: Vec<PathBuf>,
    files_truncated: bool,
}

fn parse_status(bytes: &[u8]) -> ParsedStatus {
    let text = String::from_utf8_lossy(bytes);
    let mut files = Vec::new();
    let mut untracked_paths = Vec::new();
    let mut files_truncated = false;
    for line in text.lines() {
        if line.len() < 3 {
            continue;
        }
        let Some(path) = line.get(3..) else {
            continue;
        };
        let path = unquote_git_path(path.trim());
        if path.is_empty() {
            continue;
        }
        let status = line[..2].to_owned();
        if files.len() < GIT_STATUS_FILE_LIMIT {
            files.push(GitFileChange {
                path: path.clone(),
                status: status.clone(),
            });
        } else {
            files_truncated = true;
        }
        if status == "??" && untracked_paths.len() < GIT_STATUS_FILE_LIMIT {
            untracked_paths.push(PathBuf::from(path));
        }
    }
    ParsedStatus {
        files,
        untracked_paths,
        files_truncated,
    }
}

fn unquote_git_path(path: &str) -> String {
    path.strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(path)
        .to_owned()
}

fn parse_numstat(bytes: &[u8]) -> (u64, u64) {
    let text = String::from_utf8_lossy(bytes);
    let mut additions = 0_u64;
    let mut deletions = 0_u64;
    for line in text.lines() {
        let mut columns = line.split('\t');
        if let Some(value) = columns.next().and_then(|value| value.parse::<u64>().ok()) {
            additions = additions.saturating_add(value);
        }
        if let Some(value) = columns.next().and_then(|value| value.parse::<u64>().ok()) {
            deletions = deletions.saturating_add(value);
        }
    }
    (additions, deletions)
}

async fn count_untracked_lines(repository: &Path, paths: &[PathBuf]) -> Result<u64> {
    let mut total_bytes = 0_u64;
    let mut additions = 0_u64;
    for relative in paths {
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            continue;
        }
        let path = repository.join(relative);
        let metadata = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                ) =>
            {
                continue;
            }
            Err(error) => return Err(AppError::Io(error)),
        };
        if !metadata.file_type().is_file() || metadata.len() > GIT_UNTRACKED_FILE_LIMIT {
            continue;
        }
        if total_bytes.saturating_add(metadata.len()) > GIT_UNTRACKED_TOTAL_LIMIT {
            break;
        }
        let canonical = match std::fs::canonicalize(&path) {
            Ok(canonical) if canonical.starts_with(repository) => canonical,
            _ => continue,
        };
        let bytes = match tokio::fs::read(canonical).await {
            Ok(bytes) => bytes,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                ) =>
            {
                continue;
            }
            Err(error) => return Err(AppError::Io(error)),
        };
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        if !bytes.is_empty() {
            additions = additions.saturating_add(
                bytes.iter().filter(|byte| **byte == b'\n').count() as u64
                    + u64::from(!bytes.ends_with(b"\n")),
            );
        }
    }
    Ok(additions)
}

/// Output limits are a property of one repository (for example a nested
/// Chromium checkout with millions of untracked paths), so they are reported
/// on that repository's summary instead of failing the whole scan.
fn should_propagate_scan_error(error: &AppError) -> bool {
    matches!(
        error,
        AppError::GitUnavailable
            | AppError::GitCommandTimedOut(_)
            | AppError::GitProcess(_)
            | AppError::WorkspacePathOutsideRoot
    )
}

fn summary_error(repository: &Path, error: AppError) -> GitRepositorySummary {
    let path = repository.display().to_string();
    let name = repository
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&path)
        .to_owned();
    GitRepositorySummary {
        path,
        name,
        branch: "UNKNOWN".to_owned(),
        files: Vec::new(),
        additions: 0,
        deletions: 0,
        initial_eligible: false,
        error: Some(bounded_text(
            error.to_string().as_bytes(),
            GIT_ERROR_DETAIL_LIMIT,
        )),
        files_truncated: false,
    }
}

fn uninitialized_summary(workspace: &Path) -> GitRepositorySummary {
    let path = workspace.display().to_string();
    let name = workspace
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&path)
        .to_owned();
    GitRepositorySummary {
        path,
        name,
        branch: "UNINITIALIZED".to_owned(),
        files: Vec::new(),
        additions: 0,
        deletions: 0,
        initial_eligible: true,
        error: None,
        files_truncated: false,
    }
}

fn git_args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn truncate_text(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    fn temp_dir(prefix: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = env::temp_dir().join(format!("{prefix}-{nonce}-{}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp directory");
        path
    }

    #[test]
    fn parses_porcelain_status_and_marks_overflow() {
        let parsed = parse_status(b" M src/main.rs\n?? notes.txt\n");
        assert_eq!(parsed.files.len(), 2);
        assert_eq!(parsed.files[0].status, " M");
        assert_eq!(parsed.untracked_paths, vec![PathBuf::from("notes.txt")]);
        assert!(!parsed.files_truncated);
    }

    #[test]
    fn parses_git_paths_without_truncating_long_valid_output() {
        let raw = format!("/workspace/{}\n", "nested/".repeat(100));
        let parsed = parse_git_path_output(raw.as_bytes()).expect("long path");
        assert_eq!(parsed, PathBuf::from(raw.trim_end()));
        assert!(parse_git_path_output(b"/workspace/one\n/two\n").is_err());
    }

    #[test]
    fn accepts_standard_remotes_and_rejects_custom_helpers() {
        for url in [
            "https://example.com/org/repo.git",
            "ssh://git@example.com/org/repo.git",
            "git://example.com/org/repo.git",
            "git@example.com:org/repo.git",
        ] {
            assert!(
                is_supported_remote_url(url),
                "expected supported URL: {url}"
            );
        }
        for url in [
            "custom::payload",
            "custom://example.com/repo",
            "../outside.git",
            "/outside.git",
        ] {
            assert!(
                !is_supported_remote_url(url),
                "expected rejected URL: {url}"
            );
        }
        assert!(matches!(
            validate_executable_config_entries(b"remote.origin.url\ncustom::payload\0"),
            Err(AppError::InvalidRequest(_))
        ));
        assert!(matches!(
            validate_executable_config_entries(b"url.custom::.insteadof\nhttps://example.com/\0"),
            Err(AppError::InvalidRequest(_))
        ));
    }

    #[test]
    fn read_check_accepts_any_remote_but_still_rejects_executable_config() {
        for listing in [
            &b"remote.origin.url\n/tmp/origin.git\0"[..],
            b"remote.origin.url\nfile:///tmp/origin.git\0",
            b"remote.origin.pushurl\n../sibling.git\0",
        ] {
            assert!(
                validate_read_config_entries(listing).is_ok(),
                "{}",
                String::from_utf8_lossy(listing)
            );
            // Local writes allow local-path remotes; pushes do not.
            assert!(validate_executable_config_entries(listing).is_ok());
            assert!(validate_config_entries(listing, ConfigCheck::Remote).is_err());
        }
        let rewrite = b"url.https://mirror.example/.insteadof\nhttps://example.com/\0";
        assert!(validate_read_config_entries(rewrite).is_ok());
        assert!(validate_executable_config_entries(rewrite).is_err());
        // Custom transports stay refused for every write.
        for listing in [
            &b"remote.origin.url\ncustom::payload\0"[..],
            b"remote.origin.url\next::sh -c evil\0",
            b"remote.origin.url\ncustom://example.com/r\0",
        ] {
            assert!(validate_read_config_entries(listing).is_ok());
            assert!(validate_executable_config_entries(listing).is_err());
        }
        for listing in [
            &b"filter.lfs.smudge\ngit-lfs smudge %f\0"[..],
            b"filter.x.process\nrun\0",
            b"core.sshcommand\nssh -i key\0",
            b"credential.helper\nstore\0",
            b"gpg.ssh.program\nsign\0",
            b"remote.origin.vcs\ncustom\0",
        ] {
            assert!(
                matches!(
                    validate_read_config_entries(listing),
                    Err(AppError::InvalidRequest(_))
                ),
                "{}",
                String::from_utf8_lossy(listing)
            );
        }
    }

    #[test]
    fn remote_check_names_local_path_remotes() {
        for url in [
            "/tmp/origin.git",
            "file:///tmp/origin.git",
            "../origin.git",
            "origin.git",
        ] {
            assert!(is_local_path_remote_url(url), "{url}");
            let listing = format!("remote.Upstream.url\n{url}\0");
            let error = validate_config_entries(listing.as_bytes(), ConfigCheck::Remote)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("remote 'Upstream' points to a local path"),
                "{error}"
            );
        }
        for url in [
            "https://example.com/r.git",
            "git@example.com:r.git",
            "custom::payload",
            "custom://example.com/r",
        ] {
            assert!(!is_local_path_remote_url(url), "{url}");
        }
    }

    #[test]
    fn push_disables_submodule_recursion() {
        let args = mutation_git_args(Path::new("/hooks"), PUSH_ARGS);
        let push = args.iter().position(|arg| arg == "push").expect("push");
        assert!(args[..push]
            .windows(2)
            .any(|pair| pair[0] == "-c" && pair[1] == "submodule.recurse=false"));
        assert_eq!(args[push + 1], "--recurse-submodules=no");
    }

    #[test]
    fn push_rejects_submodule_config_entries() {
        assert!(
            validate_push_config_entries(b"remote.origin.url\nhttps://example.com/r.git\0").is_ok()
        );
        // An initialized submodule does not block a push of this repository.
        assert!(
            validate_push_config_entries(b"submodule.lib.url\nhttps://example.com/lib.git\0")
                .is_ok()
        );
        for listing in [
            &b"push.recurseSubmodules\non-demand\0"[..],
            b"submodule.recurse\ntrue\0",
        ] {
            let error = validate_push_config_entries(listing)
                .unwrap_err()
                .to_string();
            assert!(error.contains("not supported for push"), "{error}");
        }
        // Submodule config does not block other mutations such as commit.
        assert!(validate_executable_config_entries(
            b"submodule.lib.url\nhttps://example.com/lib.git\0"
        )
        .is_ok());
    }

    #[tokio::test]
    async fn push_config_check_reads_repository_config() {
        let root = temp_dir("todex-git-push-submodule");
        let repository = root.join("repository");
        fs::create_dir_all(&repository).expect("repository");
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repository)
                .args(args)
                .status()
                .expect("git");
            assert!(status.success());
        };
        git(&["init"]);
        assert!(validate_push_execution_config(&repository).await.is_ok());
        git(&["config", "submodule.lib.url", "https://example.com/lib.git"]);
        assert!(validate_push_execution_config(&repository).await.is_ok());
        git(&["config", "submodule.recurse", "true"]);
        assert!(matches!(
            validate_push_execution_config(&repository).await,
            Err(AppError::InvalidRequest(_))
        ));
        assert!(validate_mutation_execution_config(&repository)
            .await
            .is_ok());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_path_remote_allows_commit_and_refuses_commit_push_before_committing() {
        let root = fs::canonicalize(temp_dir("todex-git-local-remote")).expect("root");
        let repository = root.join("repository");
        let data_dir = root.join("data");
        fs::create_dir_all(&repository).expect("repository");
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&repository)
                .args(args)
                .output()
                .expect("git");
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init", "--template="]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        let bare = root.join("origin.git");
        git(&["init", "--bare", "--template=", bare.to_str().unwrap()]);
        git(&["remote", "add", "origin", bare.to_str().unwrap()]);
        let roots = [root.clone()];
        let request = |action: GitAction, message: Option<&str>| GitRunRequest {
            workspace_path: repository.display().to_string(),
            action,
            message: message.map(str::to_owned),
            include_unstaged: true,
        };
        fs::write(repository.join("a.txt"), "one\n").unwrap();
        run(
            &roots,
            &data_dir,
            &repository,
            &request(GitAction::Initial, Some("Initial")),
        )
        .await
        .expect("initial commit with a local-path remote");
        fs::write(repository.join("a.txt"), "two\n").unwrap();
        run(
            &roots,
            &data_dir,
            &repository,
            &request(GitAction::Commit, Some("Change")),
        )
        .await
        .expect("commit with a local-path remote");
        let head = git(&["rev-parse", "HEAD"]);
        fs::write(repository.join("a.txt"), "three\n").unwrap();
        for (action, message) in [
            (GitAction::CommitPush, Some("Change")),
            (GitAction::Push, None),
        ] {
            let error = run(&roots, &data_dir, &repository, &request(action, message))
                .await
                .unwrap_err();
            assert!(
                matches!(&error, AppError::InvalidRequest(message)
                    if message.contains("remote 'origin' points to a local path")),
                "{error:?}"
            );
        }
        assert_eq!(git(&["rev-parse", "HEAD"]), head, "nothing was committed");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_relative_or_parent_untracked_paths() {
        let root = temp_dir("todex-git-path");
        let parsed = parse_status(b"?? ../outside.txt\n");
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let additions = runtime
            .block_on(count_untracked_lines(&root, &parsed.untracked_paths))
            .expect("count succeeds");
        assert_eq!(additions, 0);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn scans_repository_and_reports_uninitialized_workspace() {
        let root = temp_dir("todex-git-scan");
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).expect("workspace");
        fs::write(workspace.join("README.md"), "hello\n").expect("file");
        let response = scan(std::slice::from_ref(&root), &workspace)
            .await
            .expect("scan");
        assert_eq!(response.repositories.len(), 1);
        assert!(response.repositories[0].initial_eligible);
        assert_eq!(response.repositories[0].branch, "UNINITIALIZED");
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn canonical_git_path_ignores_verbatim_prefix_and_separators() {
        let canonical = Path::new(r"\\?\C:\Users\me\repo\.git");
        assert!(is_canonical_git_path(
            Path::new("C:/Users/me/repo/.git"),
            canonical
        ));
        assert!(is_canonical_git_path(canonical, canonical));
        assert!(is_canonical_git_path(
            Path::new("//server/share/repo/.git"),
            Path::new(r"\\?\UNC\server\share\repo\.git")
        ));
        // A reported path that only resolves to the canonical one via a link.
        assert!(!is_canonical_git_path(
            Path::new("C:/Users/me/link/.git"),
            canonical
        ));
    }

    #[tokio::test]
    async fn scan_reports_oversized_repository_without_failing() {
        let root = temp_dir("todex-git-scan-oversized");
        let workspace = root.join("workspace");
        let repository = workspace.join("huge");
        // ~700-byte relative paths make a few thousand untracked files exceed
        // the 4 MiB status output limit without a slow fixture.
        let mut nested = repository.clone();
        for index in 0..7 {
            nested = nested.join(format!("{index}{}", "d".repeat(98)));
        }
        fs::create_dir_all(&nested).expect("nested directories");
        for index in 0..6_500 {
            fs::write(nested.join(format!("f{index}")), "").expect("untracked file");
        }
        let initialized = std::process::Command::new("git")
            .args(["-C", repository.to_str().unwrap(), "init", "-q"])
            .status()
            .expect("git init");
        assert!(initialized.success());
        // Git for Windows rejects these paths as too long (a different error
        // than the output limit) unless long path support is enabled.
        let configured = std::process::Command::new("git")
            .args([
                "-C",
                repository.to_str().unwrap(),
                "config",
                "core.longpaths",
                "true",
            ])
            .status()
            .expect("git config");
        assert!(configured.success());

        let response = scan(std::slice::from_ref(&root), &workspace)
            .await
            .expect("an oversized repository must not fail the scan");
        let repository = repository.canonicalize().expect("canonical repository");
        let summary = response
            .repositories
            .iter()
            .find(|summary| summary.path == repository.display().to_string())
            .expect("oversized repository summary");
        assert_eq!(summary.branch, "UNKNOWN");
        assert!(
            summary
                .error
                .as_deref()
                .is_some_and(|error| error.contains("output")),
            "expected the output limit error, got {:?}",
            summary.error
        );
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn rejects_repository_local_executable_filters() {
        let root = temp_dir("todex-git-filter");
        let repository = root.join("repository");
        fs::create_dir_all(&repository).expect("repository");
        let initialized = std::process::Command::new("git")
            .args(["-C", repository.to_str().unwrap(), "init"])
            .status()
            .expect("git init");
        assert!(initialized.success());
        let configured = std::process::Command::new("git")
            .args([
                "-C",
                repository.to_str().unwrap(),
                "config",
                "filter.untrusted.clean",
                "echo unsafe",
            ])
            .status()
            .expect("git config");
        assert!(configured.success());
        assert!(matches!(
            validate_mutation_execution_config(&repository).await,
            Err(AppError::InvalidRequest(_))
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn rejects_included_filters_and_repository_askpass() {
        let root = temp_dir("todex-git-included-filter");
        let repository = root.join("repository");
        fs::create_dir_all(&repository).expect("repository");
        let initialized = std::process::Command::new("git")
            .args(["-C", repository.to_str().unwrap(), "init"])
            .status()
            .expect("git init");
        assert!(initialized.success());

        let included_config = root.join("included.config");
        fs::write(
            &included_config,
            "[filter \"untrusted\"]\n\tprocess = echo unsafe\n",
        )
        .expect("included config");
        let configured_include = std::process::Command::new("git")
            .args([
                "-C",
                repository.to_str().unwrap(),
                "config",
                "include.path",
                included_config.to_str().unwrap(),
            ])
            .status()
            .expect("git config include");
        assert!(configured_include.success());
        assert!(matches!(
            validate_mutation_execution_config(&repository).await,
            Err(AppError::InvalidRequest(_))
        ));

        let removed_include = std::process::Command::new("git")
            .args([
                "-C",
                repository.to_str().unwrap(),
                "config",
                "--unset-all",
                "include.path",
            ])
            .status()
            .expect("remove include");
        assert!(removed_include.success());
        let configured_askpass = std::process::Command::new("git")
            .args([
                "-C",
                repository.to_str().unwrap(),
                "config",
                "core.askPass",
                "echo unsafe",
            ])
            .status()
            .expect("git config askpass");
        assert!(configured_askpass.success());
        assert!(matches!(
            validate_mutation_execution_config(&repository).await,
            Err(AppError::InvalidRequest(_))
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn rejects_worktree_scoped_executable_config() {
        let root = temp_dir("todex-git-worktree-config");
        let repository = root.join("repository");
        fs::create_dir_all(&repository).expect("repository");
        let initialized = std::process::Command::new("git")
            .args(["-C", repository.to_str().unwrap(), "init"])
            .status()
            .expect("git init");
        assert!(initialized.success());
        let enabled = std::process::Command::new("git")
            .args([
                "-C",
                repository.to_str().unwrap(),
                "config",
                "extensions.worktreeConfig",
                "true",
            ])
            .status()
            .expect("enable worktree config");
        assert!(enabled.success());
        let configured = std::process::Command::new("git")
            .args([
                "-C",
                repository.to_str().unwrap(),
                "config",
                "--worktree",
                "filter.untrusted.process",
                "echo unsafe",
            ])
            .status()
            .expect("git config --worktree");
        assert!(configured.success());
        assert!(matches!(
            validate_mutation_execution_config(&repository).await,
            Err(AppError::InvalidRequest(_))
        ));
        // Enabled but never written: Git has no config.worktree yet, which is
        // a valid, empty scope rather than an error.
        let config_worktree = repository.join(".git/config.worktree");
        assert!(config_worktree.exists());
        fs::remove_file(&config_worktree).expect("remove config.worktree");
        validate_mutation_execution_config(&repository)
            .await
            .expect("missing config.worktree is empty");
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_symlinked_object_directory_for_mutation() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("todex-git-metadata-symlink");
        let workspace_root = root.join("workspace-root");
        let repository = workspace_root.join("repository");
        let outside_objects = root.join("outside-objects");
        fs::create_dir_all(&repository).expect("repository");
        fs::create_dir_all(&outside_objects).expect("outside objects");
        let initialized = std::process::Command::new("git")
            .args(["-C", repository.to_str().unwrap(), "init"])
            .status()
            .expect("git init");
        assert!(initialized.success());
        fs::remove_dir_all(repository.join(".git/objects")).expect("remove objects");
        symlink(&outside_objects, repository.join(".git/objects")).expect("symlink objects");

        let configured_roots = vec![fs::canonicalize(&workspace_root).expect("workspace root")];
        assert!(matches!(
            validate_mutation_repository_metadata(&configured_roots, &repository).await,
            Err(AppError::InvalidRequest(_))
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn rejects_object_alternates_for_mutation() {
        let root = temp_dir("todex-git-alternates");
        let repository = root.join("repository");
        fs::create_dir_all(&repository).expect("repository");
        let initialized = std::process::Command::new("git")
            .args(["-C", repository.to_str().unwrap(), "init"])
            .status()
            .expect("git init");
        assert!(initialized.success());
        let info = repository.join(".git/objects/info");
        fs::write(info.join("alternates"), root.display().to_string()).expect("alternates");

        let configured_roots = vec![fs::canonicalize(&root).expect("workspace root")];
        assert!(matches!(
            validate_mutation_repository_metadata(&configured_roots, &repository).await,
            Err(AppError::InvalidRequest(_))
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn accepts_linked_worktree_metadata_inside_workspace_root() {
        let root = temp_dir("todex-git-linked-worktree");
        let repository = root.join("repository");
        let worktree = root.join("linked-worktree");
        fs::create_dir_all(&repository).expect("repository");
        let initialized = std::process::Command::new("git")
            .args(["-C", repository.to_str().unwrap(), "init"])
            .status()
            .expect("git init");
        assert!(initialized.success());
        let committed = std::process::Command::new("git")
            .args([
                "-C",
                repository.to_str().unwrap(),
                "-c",
                "user.name=TodeX Test",
                "-c",
                "user.email=todex@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "Initial",
            ])
            .status()
            .expect("git commit");
        assert!(committed.success());
        let added = std::process::Command::new("git")
            .args([
                "-C",
                repository.to_str().unwrap(),
                "worktree",
                "add",
                "--detach",
                worktree.to_str().unwrap(),
            ])
            .status()
            .expect("git worktree add");
        assert!(added.success());

        let configured_roots = vec![fs::canonicalize(&root).expect("workspace root")];
        validate_mutation_repository_metadata(&configured_roots, &worktree)
            .await
            .expect("linked worktree metadata");
        let _ = fs::remove_dir_all(root);
    }
}
