use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::{timeout, timeout_at, Duration, Instant};

use crate::error::AppError;

use super::process_registry::{self, TrackedProcess};

pub(crate) const MAX_PROTOCOL_LINE_BYTES: usize = 4 * 1024 * 1024;
/// Bytes of an unparseable provider line kept for diagnostics.
const UNPARSED_LINE_PREVIEW_BYTES: usize = 512;
const MAX_STDERR_BYTES: usize = 64 * 1024;
pub(super) fn control_timeout() -> Result<Duration, AppError> {
    configured_timeout("TODEX_AGENTD_PROVIDER_CONTROL_TIMEOUT_SECONDS", 30, 3600)
}
pub(super) fn cancel_timeout() -> Result<Duration, AppError> {
    configured_timeout("TODEX_AGENTD_PROVIDER_CANCEL_TIMEOUT_SECONDS", 10, 3600)
}
pub(super) fn compact_timeout() -> Result<Duration, AppError> {
    configured_timeout("TODEX_AGENTD_PROVIDER_COMPACT_TIMEOUT_SECONDS", 300, 86400)
}
fn write_timeout() -> Result<Duration, AppError> {
    configured_timeout("TODEX_AGENTD_PROVIDER_WRITE_TIMEOUT_SECONDS", 10, 3600)
}
fn configured_timeout(name: &str, default: u64, maximum: u64) -> Result<Duration, AppError> {
    match std::env::var(name) {
        Ok(value) => parse_timeout_value(name, &value, maximum),
        Err(std::env::VarError::NotPresent) => Ok(Duration::from_secs(default)),
        Err(_) => Err(AppError::InvalidRequest(format!(
            "{name} must contain a positive integer number of seconds"
        ))),
    }
}
fn parse_timeout_value(name: &str, value: &str, maximum: u64) -> Result<Duration, AppError> {
    value
        .parse::<u64>()
        .ok()
        .filter(|seconds| (1..=maximum).contains(seconds))
        .map(Duration::from_secs)
        .ok_or_else(|| {
            AppError::InvalidRequest(format!(
                "{name} must be an integer between 1 and {maximum} seconds"
            ))
        })
}
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(3);
// How much stderr travels with a failure message. The buffer holds up to
// MAX_STDERR_BYTES, which is more than a user can read and more than an error
// payload should carry, but the first line alone is often just a stack frame.
const STDERR_EXCERPT_CHARS: usize = 2000;

pub struct BoundedCommandOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub success: bool,
}

#[derive(Clone, Debug)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    /// Allowlisted variables of the daemon's environment this child must not
    /// inherit; `env` still sets any of them explicitly.
    pub env_remove: Vec<String>,
    /// Start the child in a new session without a controlling terminal, so
    /// installer scripts that prompt on `/dev/tty` fall back to their
    /// non-interactive defaults. Honored by `run_bounded_command` on Unix.
    pub detach_terminal: bool,
    /// Serves a private conversation: stdout lines that are not JSON are
    /// logged without their content.
    pub private: bool,
}

impl CommandSpec {
    /// Appends `flag value` as two argv entries. `value` comes from the client
    /// (model ids, reasoning efforts); one starting with `-` would be parsed by
    /// the provider CLI as another option, so it is rejected instead.
    pub(crate) fn push_flag_value(&mut self, flag: &str, value: &str) -> Result<(), AppError> {
        if value.starts_with('-') {
            return Err(AppError::InvalidRequest(format!(
                "{flag} value must not start with '-'"
            )));
        }
        self.args.push(flag.to_owned());
        self.args.push(value.to_owned());
        Ok(())
    }

    pub fn new(program: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            detach_terminal: false,
            private: false,
        }
    }
}

/// One line of provider stdout.
///
/// Providers print banners, progress text and occasionally huge frames on the
/// protocol stream. A line that cannot be decoded is reported instead of
/// failing the exchange, so one stray print does not end a turn.
#[derive(Debug)]
pub enum ProviderRead {
    /// A JSON frame; `Value::Null` for a blank line.
    Frame(Value),
    /// A line that is not JSON. `preview` is redacted and at most
    /// UNPARSED_LINE_PREVIEW_BYTES long.
    Invalid { preview: String },
    /// A line above MAX_PROTOCOL_LINE_BYTES, discarded without buffering it.
    Oversized { bytes: usize },
}

impl ProviderRead {
    /// The frame, or `Value::Null` after logging a line nobody reports;
    /// `private` leaves the line's content out of the log.
    pub fn into_frame_logged(self, private: bool) -> Value {
        match self {
            Self::Frame(value) => value,
            Self::Invalid { .. } if private => {
                tracing::warn!("skipping provider stdout line that is not JSON");
                Value::Null
            }
            Self::Invalid { preview } => {
                tracing::warn!(preview = %preview, "skipping provider stdout line that is not JSON");
                Value::Null
            }
            Self::Oversized { bytes } => {
                tracing::warn!(bytes, "skipping oversized provider stdout line");
                Value::Null
            }
        }
    }
}

pub(crate) enum BoundedLine {
    Line(Vec<u8>),
    Oversized(usize),
}

pub struct JsonLineProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stdout_pending: Vec<u8>,
    /// Bytes skipped so far of an oversized line whose end has not arrived.
    stdout_discarding: Option<usize>,
    /// Frames handed back with [`Self::unread`], read again before stdout.
    unread: VecDeque<Value>,
    /// The last MAX_STDERR_BYTES of stderr, as a ring buffer.
    stderr: Arc<Mutex<VecDeque<u8>>>,
    stderr_task: JoinHandle<()>,
    pid: Option<u32>,
    /// Crash-recovery record; dropped once the process group is gone.
    tracked: Option<TrackedProcess>,
    /// See [`CommandSpec::private`].
    private: bool,
}

impl JsonLineProcess {
    pub async fn spawn(spec: &CommandSpec) -> Result<Self, AppError> {
        if !spec.cwd.is_absolute() {
            return Err(AppError::InvalidRequest(
                "provider working directory must be absolute".to_owned(),
            ));
        }
        let mut command = provider_command(&spec.program);
        command.args(&spec.args).current_dir(&spec.cwd);
        apply_spec_environment(&mut command, spec);

        let mut child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                AppError::ProviderUnavailable(format!(
                    "provider executable '{}' was not found",
                    spec.program
                ))
            } else {
                AppError::Io(error)
            }
        })?;
        let pid = child.id();
        // Until `Self` owns the child, an abandoned spawn (cancelled while
        // tracking, or failed below) must still kill the whole group.
        let group = SpawnedGroup(pid);
        let tracked = match pid {
            Some(pid) => process_registry::track(pid, &spec.program).await,
            None => None,
        };
        let stdin = child.stdin.take().ok_or_else(|| {
            AppError::ProviderUnavailable("provider process did not expose stdin".to_owned())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            AppError::ProviderUnavailable("provider process did not expose stdout".to_owned())
        })?;
        let stderr_reader = child.stderr.take().ok_or_else(|| {
            AppError::ProviderUnavailable("provider process did not expose stderr".to_owned())
        })?;
        let stderr = Arc::new(Mutex::new(VecDeque::new()));
        let stderr_task = tokio::spawn(drain_stderr(
            stderr_reader,
            stderr.clone(),
            MAX_STDERR_BYTES,
        ));
        group.disarm();

        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            stdout_pending: Vec::new(),
            stdout_discarding: None,
            unread: VecDeque::new(),
            stderr,
            stderr_task,
            pid,
            tracked,
            private: spec.private,
        })
    }

    /// Whether this process serves a private conversation.
    pub fn is_private(&self) -> bool {
        self.private
    }

    pub async fn send(&mut self, value: &Value) -> Result<(), AppError> {
        self.send_with_timeout(value, write_timeout()?).await
    }

    async fn send_with_timeout(
        &mut self,
        value: &Value,
        deadline: Duration,
    ) -> Result<(), AppError> {
        let mut bytes = serde_json::to_vec(value)?;
        if bytes.len() > MAX_PROTOCOL_LINE_BYTES {
            return Err(AppError::InvalidRequest(
                "provider protocol frame is too large".to_owned(),
            ));
        }
        bytes.push(b'\n');
        let stdin = &mut self.stdin;
        timeout(deadline, async {
            stdin.write_all(&bytes).await?;
            stdin.flush().await
        })
        .await
        .map_err(|_| {
            AppError::ProviderUnavailable("provider protocol write timed out".to_owned())
        })??;
        Ok(())
    }

    /// A single control exchange keeps the same deadline across unrelated notifications.
    /// Unparseable lines are logged and surface as `Value::Null`.
    pub async fn read_control_until(
        &mut self,
        deadline: Instant,
    ) -> Result<Option<Value>, AppError> {
        let private = self.private;
        Ok(self
            .read_frame_until(deadline)
            .await?
            .map(|read| read.into_frame_logged(private)))
    }

    /// [`Self::read_control_until`] for loops that report unparseable lines.
    pub async fn read_frame_until(
        &mut self,
        deadline: Instant,
    ) -> Result<Option<ProviderRead>, AppError> {
        if Instant::now() >= deadline {
            return Err(AppError::ProviderUnavailable(
                "provider control response timed out".to_owned(),
            ));
        }
        timeout_at(deadline, self.read_frame()).await.map_err(|_| {
            AppError::ProviderUnavailable("provider control response timed out".to_owned())
        })?
    }

    /// The next frame; unparseable lines are logged and surface as
    /// `Value::Null`, which every reader already skips like a blank line.
    pub async fn read(&mut self) -> Result<Option<Value>, AppError> {
        let private = self.private;
        Ok(self
            .read_frame()
            .await?
            .map(|read| read.into_frame_logged(private)))
    }

    /// The next stdout line, classified. `None` is end of stream. Cancel-safe:
    /// partial lines and oversized-line progress stay with the process.
    pub async fn read_frame(&mut self) -> Result<Option<ProviderRead>, AppError> {
        if let Some(frame) = self.unread.pop_front() {
            return Ok(Some(ProviderRead::Frame(frame)));
        }
        let line = read_bounded_line(
            &mut self.stdout,
            &mut self.stdout_pending,
            &mut self.stdout_discarding,
            MAX_PROTOCOL_LINE_BYTES,
        )
        .await?;
        Ok(line.map(classify_line))
    }

    /// Puts frames already read back in front of stdout, in their order, for
    /// the next reader (e.g. the turn that takes over work they belong to).
    pub fn unread(
        &mut self,
        frames: impl IntoIterator<Item = Value, IntoIter: DoubleEndedIterator>,
    ) {
        for frame in frames.into_iter().rev() {
            self.unread.push_front(frame);
        }
    }

    /// Stops the provider and, on Unix, every process in its group.
    ///
    /// The group gets SIGTERM and the grace period. Whether or not the leader
    /// exits in time, the group is then SIGKILLed so children that ignore
    /// SIGTERM do not outlive it. The leader's exit is observed without
    /// reaping it: as an unreaped zombie its PID, and so the group ID, cannot
    /// be reused, so the kill reaches only this provider's processes. It is
    /// reaped last.
    pub async fn terminate(&mut self) {
        let Some(pid) = self.pid.take() else {
            return;
        };
        #[cfg(unix)]
        {
            signal_process_group(pid, libc::SIGTERM);
            let deadline = Instant::now() + GRACEFUL_STOP_TIMEOUT;
            while !leader_exited(pid) && Instant::now() < deadline {
                tokio::time::sleep(LEADER_EXIT_POLL).await;
            }
            kill_process_group(&self.child);
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            let _ = self.child.start_kill();
            if timeout(GRACEFUL_STOP_TIMEOUT, self.child.wait())
                .await
                .is_err()
            {
                let _ = self.child.start_kill();
                let _ = self.child.wait().await;
            }
        }
        self.stderr_task.abort();
        self.tracked = None;
    }
}

impl Drop for JsonLineProcess {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            #[cfg(unix)]
            signal_process_group(pid, libc::SIGKILL);
            #[cfg(not(unix))]
            let _ = pid;
            let _ = self.child.start_kill();
        }
        self.stderr_task.abort();
    }
}

pub async fn run_bounded_command(
    spec: &CommandSpec,
    max_stdout_bytes: usize,
    timeout_duration: Duration,
) -> Result<BoundedCommandOutput, AppError> {
    if !spec.cwd.is_absolute() {
        return Err(AppError::InvalidRequest(
            "provider working directory must be absolute".to_owned(),
        ));
    }
    let mut command = secure_command(&spec.program);
    command
        .args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_spec_environment(&mut command, spec);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        if spec.detach_terminal {
            // setsid also makes the child its own process-group leader, so
            // the timeout's group kill below still reaches its descendants.
            // SAFETY: setsid is async-signal-safe and touches no parent state.
            unsafe {
                command.as_std_mut().pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        } else {
            command.as_std_mut().process_group(0);
        }
    }

    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            AppError::ProviderUnavailable(format!(
                "provider executable '{}' was not found",
                spec.program
            ))
        } else {
            AppError::Io(error)
        }
    })?;
    let pid = child.id();
    #[cfg(not(unix))]
    let _ = pid;
    let stdout = child.stdout.take().ok_or_else(|| {
        AppError::ProviderUnavailable("provider process did not expose stdout".to_owned())
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        AppError::ProviderUnavailable("provider process did not expose stderr".to_owned())
    })?;
    let mut stdout_task = tokio::spawn(drain_bounded(stdout, max_stdout_bytes));
    let mut stderr_task = tokio::spawn(drain_bounded(stderr, MAX_STDERR_BYTES));

    let started = Instant::now();
    let status = match timeout(timeout_duration, child.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            #[cfg(unix)]
            if let Some(pid) = pid {
                signal_process_group(pid, libc::SIGKILL);
            }
            let _ = child.start_kill();
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            return Err(AppError::ProviderUnavailable(
                "provider diagnostic command timed out".to_owned(),
            ));
        }
    };
    let remaining = timeout_duration.saturating_sub(started.elapsed());
    let drains = timeout(remaining, async {
        let stdout = (&mut stdout_task)
            .await
            .map_err(|error| AppError::Anyhow(error.into()))?;
        let stderr = (&mut stderr_task)
            .await
            .map_err(|error| AppError::Anyhow(error.into()))?;
        Ok::<_, AppError>((stdout?, stderr?))
    })
    .await;
    let ((stdout, stdout_exceeded), (stderr, _)) = match drains {
        Ok(result) => result?,
        Err(_) => {
            #[cfg(unix)]
            if let Some(pid) = pid {
                signal_process_group(pid, libc::SIGKILL);
            }
            stdout_task.abort();
            stderr_task.abort();
            return Err(AppError::ProviderUnavailable(
                "provider diagnostic command timed out".to_owned(),
            ));
        }
    };
    if stdout_exceeded {
        return Err(AppError::InvalidRequest(
            "provider diagnostic output is too large".to_owned(),
        ));
    }
    Ok(BoundedCommandOutput {
        stdout,
        stderr,
        success: status.success(),
    })
}

pub async fn provider_exit_error(process: &JsonLineProcess, message: &str) -> AppError {
    let excerpt = {
        let mut buffer = process.stderr.lock().await;
        stderr_excerpt(buffer.make_contiguous())
    };
    match excerpt {
        Some(excerpt) => AppError::ProviderUnavailable(format!("{message}: {excerpt}")),
        None => AppError::ProviderUnavailable(message.to_owned()),
    }
}

/// The tail of a provider's stderr, for attaching to a failure message.
///
/// The reason a provider died — a missing API key, an unknown model, an expired
/// login — is almost always in what it printed, so reporting only a byte count
/// leaves the user with nothing to act on. `drain_stderr` already keeps the last
/// MAX_STDERR_BYTES, so the tail is the part worth showing.
pub(crate) fn stderr_excerpt(buffer: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(buffer);
    // Providers pad their diagnostics with blank lines and progress spinners.
    let collapsed = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    if collapsed.is_empty() {
        return None;
    }
    // Count characters, not bytes: truncating a UTF-8 sequence mid-way would
    // panic on a str slice, and provider output is frequently non-ASCII.
    let collapsed = redact_sensitive_text(&collapsed);
    if collapsed.chars().count() <= STDERR_EXCERPT_CHARS {
        return Some(collapsed);
    }
    let kept = collapsed
        .chars()
        .skip(collapsed.chars().count() - STDERR_EXCERPT_CHARS)
        .collect::<String>();
    Some(format!("...{kept}"))
}

/// Well-known credential prefixes redacted wherever they start a token:
/// OpenAI/Anthropic (`sk-`, `sk-ant-`), GitHub (`ghp_`, `gho_`, `ghu_`,
/// `ghs_`, `ghr_`, `github_pat_`) and AWS access key ids (`AKIA`).
const TOKEN_PREFIXES: [&str; 8] = [
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "AKIA",
];
/// Shorter tails are ordinary words (`sk-learn`, `ghs_x`), not credentials.
const MIN_TOKEN_TAIL: usize = 16;

fn is_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')
}

pub(crate) fn redact_sensitive_text(input: &str) -> String {
    let mut output = input.to_owned();
    for prefix in ["xai-", "Bearer "] {
        let mut search_from = 0;
        while let Some(relative) = output[search_from..].find(prefix) {
            let start = search_from + relative;
            let value_start = start + prefix.len();
            let value_end = output[value_start..]
                .find(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | ',' | '}' | ']'))
                .map_or(output.len(), |offset| value_start + offset);
            output.replace_range(start..value_end, "[REDACTED]");
            search_from = start + "[REDACTED]".len();
        }
    }
    // After `Bearer `: its value scan stops at `]` and would split a
    // `[REDACTED]` left by this pass.
    for prefix in TOKEN_PREFIXES {
        redact_prefixed_tokens(&mut output, prefix);
    }
    for key in ["api_key", "access_token", "refresh_token", "authorization"] {
        redact_json_string_value(&mut output, key);
    }
    output
}

/// Replaces `prefix` plus its token tail with `[REDACTED]` when the prefix
/// starts a word and the tail is long enough to be a credential.
fn redact_prefixed_tokens(output: &mut String, prefix: &str) {
    let mut search_from = 0;
    while let Some(relative) = output[search_from..].find(prefix) {
        let start = search_from + relative;
        let value_start = start + prefix.len();
        let value_end = output[value_start..]
            .find(|ch: char| !is_token_char(ch))
            .map_or(output.len(), |offset| value_start + offset);
        let at_boundary = !output[..start]
            .chars()
            .next_back()
            .is_some_and(is_token_char);
        if at_boundary && value_end - value_start >= MIN_TOKEN_TAIL {
            output.replace_range(start..value_end, "[REDACTED]");
            search_from = start + "[REDACTED]".len();
        } else {
            search_from = value_start;
        }
    }
}

fn redact_json_string_value(output: &mut String, key: &str) {
    let marker = format!("\"{key}\"");
    let mut search_from = 0;
    while let Some(relative) = output[search_from..].find(&marker) {
        let marker_start = search_from + relative;
        let Some(colon_offset) = output[marker_start + marker.len()..].find(':') else {
            break;
        };
        let after_colon = marker_start + marker.len() + colon_offset + 1;
        let Some(quote_offset) = output[after_colon..].find('"') else {
            break;
        };
        let value_start = after_colon + quote_offset + 1;
        let Some(end_offset) = output[value_start..].find('"') else {
            break;
        };
        let value_end = value_start + end_offset;
        output.replace_range(value_start..value_end, "[REDACTED]");
        search_from = value_start + "[REDACTED]".len();
    }
}

pub fn executable_available(program: &str) -> bool {
    resolve_executable(program).is_some()
}

pub(crate) fn same_executable(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (Some(a), Some(b)) = (resolve_executable(a), resolve_executable(b)) else {
        return false;
    };
    let canonical = |path: PathBuf| std::fs::canonicalize(&path).unwrap_or(path);
    canonical(a) == canonical(b)
}

/// Identity of an installed executable: an upgrade replaces the file (or
/// repoints the symlink), which changes the canonical path, size or mtime.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ExecutableStamp {
    path: PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

/// The [`ExecutableStamp`] of `program` as it would be launched now.
pub(crate) fn executable_stamp(program: &str) -> Option<ExecutableStamp> {
    let resolved = resolve_executable(program)?;
    let path = std::fs::canonicalize(&resolved).unwrap_or(resolved);
    let metadata = std::fs::metadata(&path).ok()?;
    Some(ExecutableStamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        path,
    })
}

pub(crate) fn resolve_executable(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 {
        if executable_file(path) {
            return Some(path.to_owned());
        }
        #[cfg(windows)]
        if path.extension().is_none() {
            let directory = path.parent().unwrap_or_else(|| Path::new("."));
            let file_name = path.file_name()?.to_str()?;
            return executable_with_platform_extension(directory, file_name);
        }
        return None;
    }
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .find_map(|directory| executable_in_directory(&directory, program))
        })
        .or_else(|| {
            user_install_dirs()
                .into_iter()
                .find_map(|directory| executable_in_directory(&directory, program))
        })
}

/// Per-user directories the official Agent CLI installers write to. A daemon
/// started by launchd/systemd rarely has them on PATH, and the installers only
/// add them to shell rc files, so they are searched after PATH.
fn user_install_dirs() -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) else {
            return Vec::new();
        };
        let home = PathBuf::from(home);
        vec![
            home.join(".local").join("bin"),
            home.join(".grok").join("bin"),
            home.join(".opencode").join("bin"),
            home.join(".pi").join("agent").join("bin"),
            // npm's documented user prefix for `npm install -g` without root.
            home.join(".npm-global").join("bin"),
        ]
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

fn executable_in_directory(directory: &Path, program: &str) -> Option<PathBuf> {
    let direct = directory.join(program);
    if executable_file(&direct) {
        return Some(direct);
    }
    #[cfg(windows)]
    {
        if Path::new(program).extension().is_none() {
            return executable_with_platform_extension(directory, program);
        }
    }
    None
}

#[cfg(windows)]
fn executable_with_platform_extension(directory: &Path, program: &str) -> Option<PathBuf> {
    std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned())
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(|extension| directory.join(format!("{program}{extension}")))
        .find(|candidate| executable_file(candidate))
}

fn executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && has_execute_bit(&metadata)
}

#[cfg(unix)]
fn has_execute_bit(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn has_execute_bit(_metadata: &std::fs::Metadata) -> bool {
    true
}

/// A [`secure_command`] for a long-lived provider process with piped stdio:
/// killed on drop, the leader of its own process group (so stopping it
/// reaches every child it started) and, on Linux, killed by the kernel if the
/// daemon dies without running destructors.
pub(crate) fn provider_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = secure_command(program);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // PR_SET_PDEATHSIG fires when the spawning *thread* exits; tokio
        // runtime worker threads live as long as the daemon.
        // SAFETY: prctl is async-signal-safe and touches no parent state.
        unsafe {
            command.as_std_mut().pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    command
}

/// Kills a just-spawned [`provider_command`] child's process group on drop
/// unless disarmed; `kill_on_drop` alone reaches only the group leader.
struct SpawnedGroup(Option<u32>);

impl SpawnedGroup {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for SpawnedGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0 {
            signal_process_group(pid, libc::SIGKILL);
        }
    }
}

/// Kills a [`provider_command`] child and every process in its group.
pub(crate) async fn kill_process_tree(child: &mut Child) {
    kill_process_group(child);
    let _ = child.kill().await;
}

/// SIGKILLs the process group of a [`provider_command`] child that has not
/// been reaped yet (its PID, and so its group ID, cannot have been reused).
/// The group outlives a leader that already exited; a group that is gone
/// is ignored. Synchronous, for `Drop`.
pub(crate) fn kill_process_group(child: &Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        signal_process_group(pid, libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = child;
}

/// Applies a spec's environment on top of [`secure_command`]'s. A `PATH`
/// forwarded from the daemon's environment (an allowlist naming it) replaces
/// the one `secure_command` extended, so it is extended the same way.
fn apply_spec_environment(command: &mut Command, spec: &CommandSpec) {
    for key in &spec.env_remove {
        command.env_remove(key);
    }
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    if let Some(path) = spec.env.get("PATH") {
        let resolved = resolve_executable(&spec.program);
        if let Some(path) = child_path(Some(OsStr::new(path)), resolved.as_deref()) {
            command.env("PATH", path);
        }
    }
}

/// Symlink hops followed from a launched executable; bounds a link cycle.
const MAX_SYMLINK_HOPS: usize = 8;

/// The child's `PATH`: `base` (the daemon's), followed by the directory of
/// every hop of `resolved`'s symlink chain that `base` lacks.
///
/// A daemon started by launchd, systemd or a GUI app has a sparse `PATH`, and
/// [`resolve_executable`] may find a CLI only in a per-user directory. A CLI
/// that is a script (`#!/usr/bin/env node`) then needs its interpreter, which
/// version managers keep beside the link target (`~/.local/bin/pi` ->
/// `~/.nvm/versions/node/<v>/bin/pi`, next to `node`). The directories are
/// appended, so the daemon's own `PATH` keeps precedence.
fn child_path(base: Option<&OsStr>, resolved: Option<&Path>) -> Option<OsString> {
    let Some(resolved) = resolved.filter(|path| path.is_absolute()) else {
        return base.map(OsStr::to_os_string);
    };
    let mut paths: Vec<PathBuf> = base
        .map(|base| std::env::split_paths(base).collect())
        .unwrap_or_default();
    let inherited = paths.len();
    for dir in executable_dirs(resolved) {
        if !paths.contains(&dir) {
            paths.push(dir);
        }
    }
    if paths.len() == inherited {
        return base.map(OsStr::to_os_string);
    }
    match std::env::join_paths(&paths) {
        Ok(path) => Some(path),
        Err(error) => {
            // A directory containing the separator cannot be listed; launch
            // with the inherited PATH rather than a truncated one.
            tracing::debug!(%error, "could not extend the child PATH");
            base.map(OsStr::to_os_string)
        }
    }
}

/// The directory of each hop of `executable`'s symlink chain (absolute path
/// expected), canonicalized when possible, without duplicates.
fn executable_dirs(executable: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut current = executable.to_path_buf();
    for _ in 0..=MAX_SYMLINK_HOPS {
        let Some(parent) = current.parent().map(Path::to_path_buf) else {
            break;
        };
        let dir = std::fs::canonicalize(&parent).unwrap_or_else(|_| parent.clone());
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
        let Ok(target) = std::fs::read_link(&current) else {
            break;
        };
        current = parent.join(target);
    }
    dirs
}

pub(crate) fn secure_command(program: impl AsRef<OsStr>) -> Command {
    let program = program.as_ref();
    let resolved = program.to_str().and_then(resolve_executable);
    let mut command = Command::new(resolved.clone().unwrap_or_else(|| PathBuf::from(program)));
    // Only the allowlist below reaches the child, so daemon secrets such as
    // TODEX_AGENTD_* never do; no per-variable removal is needed.
    command.env_clear();
    if let Some(path) = child_path(std::env::var_os("PATH").as_deref(), resolved.as_deref()) {
        command.env("PATH", path);
    }
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TERM",
        "TMPDIR",
        "TMP",
        "TEMP",
        "LANG",
        "LC_ALL",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_RUNTIME_DIR",
        "CODEX_HOME",
        "PI_CODING_AGENT_DIR",
        "CLAUDE_CONFIG_DIR",
        "SSH_AUTH_SOCK",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "REQUESTS_CA_BUNDLE",
        "NODE_EXTRA_CA_CERTS",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "SYSTEMROOT",
        "COMSPEC",
        "PATHEXT",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
}

/// Copies `stderr` into `destination`, a ring buffer of the last `max_bytes`,
/// until EOF. Run it for the process's whole lifetime: a full pipe would block
/// the child.
pub(crate) async fn drain_stderr<R>(
    mut reader: R,
    destination: Arc<Mutex<VecDeque<u8>>>,
    max_bytes: usize,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut chunk = [0_u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let mut destination = destination.lock().await;
                destination.extend(&chunk[..count]);
                // A ring buffer: dropping the oldest bytes is O(dropped), not
                // a shift of the whole tail per chunk.
                let excess = destination.len().saturating_sub(max_bytes);
                destination.drain(..excess);
            }
        }
    }
}

async fn drain_bounded<R>(mut reader: R, max_bytes: usize) -> Result<(Vec<u8>, bool), AppError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut output = Vec::new();
    let mut exceeded = false;
    let mut chunk = [0_u8; 8192];
    loop {
        let count = reader.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        let remaining = max_bytes.saturating_sub(output.len());
        output.extend_from_slice(&chunk[..count.min(remaining)]);
        exceeded |= count > remaining;
    }
    Ok((output, exceeded))
}

pub(crate) fn classify_line(line: BoundedLine) -> ProviderRead {
    let mut bytes = match line {
        BoundedLine::Line(bytes) => bytes,
        BoundedLine::Oversized(bytes) => return ProviderRead::Oversized { bytes },
    };
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return ProviderRead::Frame(Value::Null);
    }
    match serde_json::from_slice(&bytes) {
        Ok(value) => ProviderRead::Frame(value),
        Err(_) => ProviderRead::Invalid {
            preview: unparsed_line_preview(&bytes),
        },
    }
}

/// A redacted, char-boundary-safe prefix of an unparseable line.
fn unparsed_line_preview(bytes: &[u8]) -> String {
    let head = &bytes[..bytes.len().min(UNPARSED_LINE_PREVIEW_BYTES)];
    let mut preview = redact_sensitive_text(&String::from_utf8_lossy(head));
    if preview.len() > UNPARSED_LINE_PREVIEW_BYTES {
        let mut end = UNPARSED_LINE_PREVIEW_BYTES;
        while !preview.is_char_boundary(end) {
            end -= 1;
        }
        preview.truncate(end);
    }
    preview
}

/// Reads one newline-terminated line of at most `max_bytes` (plus the newline).
/// A longer line is consumed to its end without being buffered and reported as
/// `Oversized` with its length excluding the trailing newline.
pub(crate) async fn read_bounded_line<R>(
    reader: &mut R,
    output: &mut Vec<u8>,
    discarding: &mut Option<usize>,
    max_bytes: usize,
) -> Result<Option<BoundedLine>, AppError>
where
    R: AsyncBufRead + Unpin,
{
    // Keep partial frames with the process: cancelling a read to send interrupt must not lose bytes.
    loop {
        let (consumed, found_newline) = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                if let Some(bytes) = discarding.take() {
                    return Ok(Some(BoundedLine::Oversized(bytes)));
                }
                return if output.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(BoundedLine::Line(std::mem::take(output))))
                };
            }
            let consumed = available
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(available.len(), |index| index + 1);
            let found_newline = available.get(consumed.saturating_sub(1)) == Some(&b'\n');
            if let Some(skipped) = discarding.as_mut() {
                *skipped = skipped.saturating_add(consumed);
            } else if output.len().saturating_add(consumed) > max_bytes.saturating_add(1) {
                *discarding = Some(output.len().saturating_add(consumed));
                // Release the partial frame's allocation, not just its length.
                *output = Vec::new();
            } else {
                output.extend_from_slice(&available[..consumed]);
            }
            (consumed, found_newline)
        };
        reader.consume(consumed);
        if found_newline {
            if let Some(skipped) = discarding.take() {
                return Ok(Some(BoundedLine::Oversized(skipped.saturating_sub(1))));
            }
            return Ok(Some(BoundedLine::Line(std::mem::take(output))));
        }
    }
}

/// How often [`JsonLineProcess::terminate`] checks whether the leader exited.
#[cfg(unix)]
const LEADER_EXIT_POLL: Duration = Duration::from_millis(20);

/// Whether child `pid` has exited, without reaping it (`WNOWAIT`), so its
/// PID stays reserved until the owning `Child` waits for it. An error other
/// than an interrupted call (no such child) also ends the wait.
#[cfg(unix)]
fn leader_exited(pid: u32) -> bool {
    // SAFETY: an all-zero siginfo_t is a valid value, and waitid writes only
    // into it. POSIX leaves si_pid zero when WNOHANG finds no state change.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            libc::id_t::from(pid),
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        )
    };
    if result == -1 {
        return std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted;
    }
    // SAFETY: waitid succeeded, so the pid field is initialized (or zero).
    unsafe { info.si_pid() != 0 }
}

#[cfg(unix)]
fn signal_process_group(pid: u32, signal: i32) {
    // The child is spawned into a dedicated process group, so a negative PID targets only it.
    unsafe {
        libc::kill(-(pid as i32), signal);
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::BufReader;

    use super::*;

    async fn read_all(input: &[u8], capacity: usize, max_bytes: usize) -> Vec<ProviderRead> {
        let mut reader = BufReader::with_capacity(capacity, input);
        let (mut pending, mut discarding) = (Vec::new(), None);
        let mut reads = Vec::new();
        while let Some(line) =
            read_bounded_line(&mut reader, &mut pending, &mut discarding, max_bytes)
                .await
                .unwrap()
        {
            reads.push(classify_line(line));
        }
        reads
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_abandoned_spawn_kills_the_whole_process_group() {
        use tokio::io::AsyncBufReadExt;
        let mut child = provider_command("sh")
            .args(["-c", "sleep 30 & echo $!; wait"])
            .spawn()
            .unwrap();
        let group = SpawnedGroup(child.id());
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).await.unwrap();
        let grandchild: i32 = line.trim().parse().unwrap();
        drop(group);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        // SAFETY: signal 0 only checks that the process exists.
        while unsafe { libc::kill(grandchild, 0) } == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "grandchild survived"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = child.wait().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminate_kills_children_that_ignore_sigterm_after_the_leader_exits() {
        // The leader exits on SIGTERM at once; its child ignores it.
        let mut spec = CommandSpec::new("/bin/sh", std::env::temp_dir());
        spec.args = vec![
            "-c".to_owned(),
            r#"trap '' TERM; sleep 30 & trap - TERM; echo "{\"pid\":$!}"; wait"#.to_owned(),
        ];
        let mut process = JsonLineProcess::spawn(&spec).await.unwrap();
        let frame = process.read().await.unwrap().expect("child pid");
        let child = i32::try_from(frame["pid"].as_i64().unwrap()).unwrap();
        // Kills the child on any exit from this test.
        struct Reap(i32);
        impl Drop for Reap {
            fn drop(&mut self) {
                // SAFETY: plain kill(2) of the test's own grandchild.
                unsafe { libc::kill(self.0, libc::SIGKILL) };
            }
        }
        let _reap = Reap(child);

        let started = Instant::now();
        process.terminate().await;
        assert!(
            started.elapsed() < GRACEFUL_STOP_TIMEOUT,
            "the leader exited on SIGTERM, so no full grace period is spent"
        );
        assert!(process.child.try_wait().unwrap().is_some());
        let deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: signal 0 only checks that the process exists. The child is
        // reparented when the leader exits, so init reaps it once killed.
        while unsafe { libc::kill(child, 0) } == 0 {
            assert!(
                Instant::now() < deadline,
                "the SIGTERM-ignoring child survived"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detached_command_leads_its_own_process_group() {
        let mut spec = CommandSpec::new("sh", std::env::temp_dir());
        // setsid must not collide with process-group setup (EPERM for a group
        // leader) and still leaves the child leading its own group for kills.
        spec.args = vec!["-c".to_owned(), "echo $$; ps -o pgid= -p $$".to_owned()];
        spec.detach_terminal = true;
        let output = run_bounded_command(&spec, 1024, Duration::from_secs(10))
            .await
            .expect("detached command");
        assert!(output.success);
        let text = String::from_utf8_lossy(&output.stdout);
        let mut lines = text.lines().map(str::trim);
        assert_eq!(lines.next(), lines.next());
    }

    #[tokio::test]
    async fn oversized_provider_line_is_skipped_and_the_next_frame_still_parses() {
        // An 8-byte buffer makes the 25-byte line span several fills, so the
        // discard state has to survive between them.
        let reads = read_all(b"123456789abcdefghijklmnop\n{\"ok\":1}\n", 8, 8).await;
        assert!(matches!(reads[0], ProviderRead::Oversized { bytes: 25 }));
        assert!(
            matches!(&reads[1], ProviderRead::Frame(value) if value == &serde_json::json!({"ok": 1}))
        );
        assert_eq!(reads.len(), 2);
    }

    #[tokio::test]
    async fn oversized_provider_line_at_end_of_stream_is_reported() {
        let reads = read_all(b"123456789", 4, 4).await;
        assert!(matches!(reads[..], [ProviderRead::Oversized { bytes: 9 }]));
    }

    #[tokio::test]
    async fn non_json_provider_line_is_reported_and_reading_continues() {
        let reads = read_all(b"Welcome to provider v1\r\n  \n{\"ok\":true}\n", 64, 128).await;
        assert!(
            matches!(&reads[0], ProviderRead::Invalid { preview } if preview == "Welcome to provider v1")
        );
        assert!(matches!(&reads[1], ProviderRead::Frame(Value::Null)));
        assert!(matches!(&reads[2], ProviderRead::Frame(value) if value["ok"] == true));
    }

    #[test]
    fn unparsed_line_preview_is_bounded_redacted_and_char_safe() {
        let line = format!("Bearer secret-token {}", "错".repeat(400));
        let preview = unparsed_line_preview(line.as_bytes());
        assert!(preview.len() <= UNPARSED_LINE_PREVIEW_BYTES);
        assert!(preview.starts_with("[REDACTED] "));
        assert!(!preview.contains("secret-token"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_read_skips_unparseable_lines_for_control_exchanges() {
        let mut spec = CommandSpec::new("/bin/sh", std::env::temp_dir());
        spec.args = vec![
            "-c".to_owned(),
            "echo banner; head -c 4194400 /dev/zero | tr '\\0' x; echo; echo '{\"id\":1}'"
                .to_owned(),
        ];
        let mut process = JsonLineProcess::spawn(&spec).await.unwrap();
        assert!(matches!(
            process.read_frame().await.unwrap(),
            Some(ProviderRead::Invalid { .. })
        ));
        assert_eq!(process.read().await.unwrap(), Some(Value::Null));
        assert!(process.stdout_pending.capacity() <= MAX_PROTOCOL_LINE_BYTES + 1);
        assert_eq!(
            process.read().await.unwrap(),
            Some(serde_json::json!({"id": 1}))
        );
        assert_eq!(process.read().await.unwrap(), None);
        process.terminate().await;
    }

    #[tokio::test]
    async fn drain_stderr_keeps_only_the_requested_tail() {
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        drain_stderr(&b"0123456789abcdef"[..], tail.clone(), 6).await;
        assert_eq!(tail.lock().await.make_contiguous(), b"abcdef");
    }

    #[test]
    fn stderr_excerpt_reports_content_not_byte_counts() {
        assert_eq!(stderr_excerpt(b""), None);
        assert_eq!(stderr_excerpt(b"   \n \n"), None);
        assert_eq!(
            stderr_excerpt(b"Error: invalid API key\n\n  run `codex login` to authenticate\n"),
            Some("Error: invalid API key | run `codex login` to authenticate".to_owned())
        );
    }

    #[test]
    fn stderr_excerpt_keeps_the_tail_and_survives_multibyte_boundaries() {
        // Repeating a multi-byte character exercises the char-based truncation:
        // a byte-based slice here would panic on a UTF-8 boundary.
        let noise = "错".repeat(STDERR_EXCERPT_CHARS * 2);
        let input = format!("{noise}\nfinal cause");
        let excerpt = stderr_excerpt(input.as_bytes()).unwrap();
        assert!(excerpt.starts_with("..."));
        assert!(excerpt.ends_with("final cause"));
        assert!(excerpt.chars().count() <= STDERR_EXCERPT_CHARS + 3);
    }

    #[test]
    fn sensitive_provider_diagnostics_are_redacted() {
        let redacted = redact_sensitive_text(
            r#"failed api xai-secret and Bearer token-value {"api_key":"raw-secret"}"#,
        );
        assert!(!redacted.contains("xai-secret"));
        assert!(!redacted.contains("token-value"));
        assert!(!redacted.contains("raw-secret"));
        assert!(redacted.contains("[REDACTED]"));
    }

    #[test]
    fn well_known_credential_formats_are_redacted() {
        let secrets = [
            "sk-proj-abcdefghijklmnop0123",
            "sk-ant-api03-abcdefghijklmnop_0123",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "github_pat_11ABCDEFG0123456789_abcdefghij",
            "AKIAIOSFODNN7EXAMPLE",
        ];
        for secret in secrets {
            let redacted = redact_sensitive_text(&format!("auth failed key={secret}, retry"));
            assert_eq!(redacted, "auth failed key=[REDACTED], retry", "{secret}");
        }
        // Words that merely contain or start like a prefix stay readable.
        for text in [
            "task-abcdefghijklmnopqrstuvwxyz",
            "sk-learn",
            "MASKAKIAIOSFODNN7EXAMPLE",
        ] {
            assert_eq!(redact_sensitive_text(text), text);
        }
        // Existing formats keep their redacted shape.
        assert_eq!(
            redact_sensitive_text("Authorization: Bearer sk-ant-abcdefghijklmnop0123"),
            "Authorization: [REDACTED]"
        );
    }

    #[test]
    fn flag_values_that_look_like_options_are_rejected() {
        let mut spec = CommandSpec::new("claude", "/tmp");
        spec.push_flag_value("--model", "claude-sonnet-4-6")
            .unwrap();
        assert_eq!(spec.args, ["--model", "claude-sonnet-4-6"]);
        let error = spec
            .push_flag_value("--effort", "--dangerously-skip-permissions")
            .unwrap_err();
        assert!(matches!(error, AppError::InvalidRequest(_)));
        assert_eq!(spec.args.len(), 2, "rejected values add nothing");
    }

    #[cfg(unix)]
    #[test]
    fn executable_resolution_rejects_non_executable_files() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "todex-provider-executable-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("grok");
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!executable_available(path.to_str().unwrap()));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_executable(path.to_str().unwrap()),
            Some(path.clone())
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("todex-{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::canonicalize(root).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn child_path_appends_every_symlink_hop_directory_once() {
        use std::os::unix::fs::symlink;

        let root = temp_root("child-path");
        let (links, bin, package) = (
            root.join("links"),
            root.join("node/bin"),
            root.join("node/lib/cli"),
        );
        for dir in [&links, &bin, &package] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(package.join("cli.js"), "").unwrap();
        // Absolute first hop, relative second hop (as npm writes `bin/` links).
        symlink(bin.join("tool"), links.join("tool")).unwrap();
        symlink("../lib/cli/cli.js", bin.join("tool")).unwrap();

        let base = std::env::join_paths(["/usr/bin", "/bin"]).unwrap();
        let path = child_path(Some(&base), Some(&links.join("tool"))).unwrap();
        assert_eq!(
            std::env::split_paths(&path).collect::<Vec<_>>(),
            [
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                links.clone(),
                bin.clone(),
                package.clone()
            ],
            "inherited entries keep precedence; link directories follow in hop order"
        );

        let present = std::env::join_paths([&links, &bin, &package]).unwrap();
        assert_eq!(
            child_path(Some(&present), Some(&links.join("tool"))),
            Some(present.clone())
        );
        assert_eq!(
            child_path(None, Some(&package.join("cli.js"))),
            Some(package.clone().into_os_string())
        );
        assert_eq!(
            child_path(Some(&base), None),
            Some(base.clone()),
            "an unresolved program keeps the inherited PATH"
        );
        assert_eq!(
            child_path(Some(&base), Some(Path::new("bin/tool"))),
            Some(base.clone()),
            "relative paths add nothing"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn child_path_stops_at_a_symlink_cycle() {
        use std::os::unix::fs::symlink;

        let root = temp_root("child-path-cycle");
        symlink(root.join("b"), root.join("a")).unwrap();
        symlink(root.join("a"), root.join("b")).unwrap();
        let path = child_path(None, Some(&root.join("a"))).unwrap();
        assert_eq!(
            std::env::split_paths(&path).collect::<Vec<_>>(),
            std::slice::from_ref(&root)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A CLI reached through a link whose script needs an interpreter that
    /// sits beside the link target, not on the daemon's PATH (`~/.local/bin/pi`
    /// -> `~/.nvm/.../bin/pi`, `#!/usr/bin/env node`).
    #[cfg(unix)]
    #[tokio::test]
    async fn linked_script_finds_the_interpreter_beside_its_target() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = temp_root("linked-script");
        let (links, bin) = (root.join("links"), root.join("toolchain/bin"));
        std::fs::create_dir_all(&links).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let interpreter = format!("todex-test-interp-{}", uuid::Uuid::new_v4().simple());
        for (path, body) in [
            (
                bin.join(&interpreter),
                "#!/bin/sh\necho interpreted\n".to_owned(),
            ),
            (bin.join("tool"), format!("#!/usr/bin/env {interpreter}\n")),
        ] {
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        symlink(bin.join("tool"), links.join("tool")).unwrap();

        let output = run_bounded_command(
            &CommandSpec::new(links.join("tool").to_str().unwrap(), &root),
            64 * 1024,
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert!(
            output.success,
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "interpreted"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn silent_provider_control_times_out_and_can_be_reaped() {
        let mut spec = CommandSpec::new("/bin/sh", std::env::temp_dir());
        spec.args = vec!["-c".to_owned(), "sleep 30".to_owned()];
        let mut process = JsonLineProcess::spawn(&spec).await.unwrap();
        let result = process
            .read_control_until(Instant::now() + Duration::from_millis(20))
            .await;
        assert!(
            matches!(result, Err(AppError::ProviderUnavailable(message)) if message.contains("timed out"))
        );
        process.terminate().await;
        assert!(process.child.try_wait().unwrap().is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unrelated_frames_do_not_reset_control_deadline() {
        let mut spec = CommandSpec::new("/bin/sh", std::env::temp_dir());
        spec.args = vec![
            "-c".to_owned(),
            "while :; do printf '{}\n'; done".to_owned(),
        ];
        let mut process = JsonLineProcess::spawn(&spec).await.unwrap();
        let deadline = Instant::now() + Duration::from_millis(20);
        let mut received = 0;
        loop {
            // timeout_at permits one immediate poll even when expired; enforce the exchange deadline too.
            if Instant::now() >= deadline {
                break;
            }
            match process.read_control_until(deadline).await {
                Ok(Some(_)) => received += 1,
                Err(AppError::ProviderUnavailable(_)) => break,
                other => panic!("unexpected provider result: {other:?}"),
            }
        }
        assert!(received > 0);
        process.terminate().await;
    }
    #[test]
    fn timeout_configuration_is_bounded_and_does_not_echo_invalid_values() {
        for value in ["0", "-1", "3601", "secret-value"] {
            let error =
                parse_timeout_value("TODEX_AGENTD_PROVIDER_WRITE_TIMEOUT_SECONDS", value, 3600)
                    .unwrap_err();
            assert!(!error.to_string().contains("secret-value"));
        }
        assert_eq!(
            parse_timeout_value("timeout", "15", 3600).unwrap(),
            Duration::from_secs(15)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_that_does_not_consume_stdin_has_bounded_writes() {
        let mut spec = CommandSpec::new("/bin/sh", std::env::temp_dir());
        spec.args = vec!["-c".to_owned(), "sleep 30".to_owned()];
        let mut process = JsonLineProcess::spawn(&spec).await.unwrap();
        let result = process
            .send_with_timeout(
                &serde_json::json!({"data": "x".repeat(1024 * 1024)}),
                Duration::from_millis(20),
            )
            .await;
        assert!(
            matches!(result, Err(AppError::ProviderUnavailable(message)) if message.contains("write timed out"))
        );
        process.terminate().await;
        assert!(process.child.try_wait().unwrap().is_some());
    }
    #[tokio::test]
    async fn interrupted_read_preserves_the_partial_protocol_frame() {
        let (mut writer, reader) = tokio::io::duplex(128);
        let mut reader = BufReader::new(reader);
        let (mut pending, mut discarding) = (Vec::new(), None);
        writer.write_all(b"{\"part\":").await.unwrap();
        assert!(timeout(
            Duration::from_millis(10),
            read_bounded_line(&mut reader, &mut pending, &mut discarding, 128)
        )
        .await
        .is_err());
        writer.write_all(b"true}\n").await.unwrap();
        let frame = read_bounded_line(&mut reader, &mut pending, &mut discarding, 128)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            classify_line(frame),
            ProviderRead::Frame(value) if value == serde_json::json!({"part": true})
        ));
        assert!(pending.is_empty());
    }
}
