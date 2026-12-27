use crate::time::TimestampExt;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::{sleep, MissedTickBehavior};

use crate::config::Config;
use crate::server_runner::{ManagedServer, ProviderProcessTracking};
use crate::update;

const PID_FILE_NAME: &str = "daemon.json";
const LOG_FILE_NAME: &str = "todex-agentd-daemon.log";
const START_TIMEOUT: Duration = Duration::from_secs(120);
const STOP_TIMEOUT: Duration = Duration::from_secs(12);
const STOP_FORCE_AFTER: Duration = Duration::from_secs(8);
/// The daemon log rotates to `.1` once it outgrows this size.
const LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;
/// Rotated daemon logs kept (`.1` newest through `.3` oldest).
const LOG_ROTATE_KEEP: usize = 3;
/// How often a running daemon checks its log size.
#[cfg(unix)]
const LOG_ROTATE_CHECK_INTERVAL: Duration = Duration::from_secs(60);
const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(100);
const HEALTH_TIMEOUT: Duration = Duration::from_millis(200);
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// A found update restarts the daemon only after Agents were idle this long.
const UPDATE_RESTART_IDLE_AFTER: Duration = Duration::from_secs(5 * 60);
/// How often Agent idleness is sampled while an update waits to install.
const IDLE_SAMPLE_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DaemonProcess {
    pub pid: u32,
    pub host: String,
    pub port: u16,
    /// `false`: `host`/`port` is the loopback port that only serves agent
    /// tools; clients connect over `ipc_path`.
    #[serde(default = "default_true")]
    pub network_enabled: bool,
    pub data_dir: PathBuf,
    #[serde(default)]
    pub workspace_roots: Vec<PathBuf>,
    #[serde(with = "crate::time::serde_timestamp")]
    pub started_at: Timestamp,
    pub executable: PathBuf,
    /// The external API listener (`host:port`), when enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_listen: Option<String>,
    /// The local IPC socket or pipe the daemon bound, when it runs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc_path: Option<PathBuf>,
    /// Set by [`status`] when the executable on disk was replaced or removed
    /// after this daemon started, so it should be restarted to run it.
    #[serde(skip)]
    pub outdated: bool,
}

fn default_true() -> bool {
    true
}

impl DaemonProcess {
    pub fn listen_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

pub async fn start(config: Config) -> Result<DaemonProcess> {
    if let Some(process) = recover(&config)? {
        return Ok(process);
    }
    // The child would refuse the same configuration; fail here with the
    // reason instead of a generic "exited during startup".
    config.ensure_listener_matches_auth()?;
    crate::autostart::refresh_if_matching(&config);
    remove_stale_pid_file(&config.data_dir)?;
    config.ensure_network_off_has_ipc()?;
    if config.network_enabled && port_is_listening(&config.host, config.port) {
        bail!(
            "cannot start daemon because {}:{} is already in use by an unmanaged process; stop that service or choose another port",
            config.host,
            config.port
        );
    }
    config.ensure_api_listener_is_valid()?;
    if config.api.enabled && port_is_listening(&config.api.host, config.api.port) {
        bail!(
            "cannot start daemon because the API port {}:{} is already in use; stop that service or choose another api.port",
            config.api.host,
            config.api.port
        );
    }

    fs::create_dir_all(log_dir(&config.data_dir)).with_context(|| {
        format!(
            "failed to create log directory {}",
            log_dir(&config.data_dir).display()
        )
    })?;
    set_owner_only_directory(&config.data_dir)?;
    set_owner_only_directory(&log_dir(&config.data_dir))?;

    let log_path = log_file_path(&config.data_dir);
    let executable =
        update::installed_executable().context("failed to resolve current executable")?;
    let mut command = Command::new(&executable);
    command.arg("daemon-run");
    detach_with_config(&mut command, &config)?;

    let mut child = command
        .spawn()
        .with_context(|| format!("failed to spawn daemon {}", executable.display()))?;

    let started = Instant::now();
    loop {
        if let Some(exit_status) = child.try_wait().context("failed to poll daemon startup")? {
            bail!(
                "daemon exited during startup with status {exit_status}; see {}",
                log_path.display()
            );
        }

        if let Some(process) = status(&config)? {
            reap_daemon_child(child);
            return Ok(process);
        }

        if started.elapsed() >= START_TIMEOUT {
            terminate_spawned_child(&mut child).await;
            bail!(
                "daemon did not become ready within {:?}; check conversation recovery progress in {}",
                START_TIMEOUT,
                log_path.display()
            );
        }

        sleep(STATUS_POLL_INTERVAL).await;
    }
}

/// The `daemon-run` arguments every supervised launch receives; `daemon
/// start` and the `autostart` login registration must agree on them.
pub fn daemon_run_args(config: &Config) -> Vec<std::ffi::OsString> {
    let mut args = vec![
        "--host".into(),
        config.host.clone().into(),
        "--port".into(),
        config.port.to_string().into(),
        "--data-dir".into(),
        config.data_dir.clone().into_os_string(),
    ];
    for root in &config.workspace_roots {
        args.push("--workspace-root".into());
        args.push(root.clone().into_os_string());
    }
    if config.api.enabled {
        args.extend([
            "--enable-api".into(),
            "--api-host".into(),
            config.api.host.clone().into(),
            "--api-port".into(),
            config.api.port.to_string().into(),
        ]);
    }
    args
}

/// Adds the resolved configuration, sends output to the daemon log, and puts
/// the child in its own process group so it outlives its parent.
fn detach_with_config(command: &mut Command, config: &Config) -> Result<()> {
    let log_path = log_file_path(&config.data_dir);
    if let Err(error) = rotate_log_if_larger(&log_path, LOG_ROTATE_BYTES, LOG_ROTATE_KEEP) {
        tracing::warn!(log = %log_path.display(), %error, "failed to rotate the daemon log");
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open daemon log {}", log_path.display()))?;
    set_owner_only_file(&log_path)?;
    command.args(daemon_run_args(config));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().with_context(|| {
            format!("failed to clone daemon log {}", log_path.display())
        })?))
        .stderr(Stdio::from(log));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        close_inherited_fds_on_exec(command);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window, and not attached to the caller's console.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    Ok(())
}

/// Keeps descriptors the launcher leaked out of the daemon. The daemon runs
/// for days, and a parent that is not careful with close-on-exec (Electron's
/// Chromium leaves its `--remote-debugging-port` socket inheritable, so a
/// `daemon restart` from the desktop app passed it on) would otherwise have
/// that socket held open by the daemon and every process it spawns. The
/// descriptors are marked close-on-exec rather than closed so that the
/// standard library's exec-failure pipe keeps working.
#[cfg(unix)]
fn close_inherited_fds_on_exec(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: the hook runs between fork and exec and only makes
    // async-signal-safe calls (close_range, sysconf, fcntl).
    unsafe {
        command.pre_exec(|| {
            #[cfg(target_os = "linux")]
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) == 0
            {
                return Ok(());
            }
            // No close_range (macOS, or Linux before 5.11): every possible
            // descriptor; unused ones just fail with EBADF.
            let limit = match libc::sysconf(libc::_SC_OPEN_MAX) {
                limit if limit > 3 => limit.min(65_536) as libc::c_int,
                _ => 1024,
            };
            for fd in 3..limit {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }
}

/// `daemon status --format json`.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StatusReport {
    pub running: bool,
    pub pid: Option<u32>,
    pub host: Option<String>,
    pub port: Option<u16>,
    /// `false`: `host:port` only serves agent tools; clients use `ipcPath`.
    pub network_enabled: Option<bool>,
    pub started_at: Option<String>,
    pub executable: Option<PathBuf>,
    pub ipc_path: Option<PathBuf>,
    pub outdated: bool,
    pub api_listen: Option<String>,
}

impl StatusReport {
    pub fn new(process: Option<&DaemonProcess>) -> Self {
        match process {
            Some(process) => Self {
                running: true,
                pid: Some(process.pid),
                host: Some(process.host.clone()),
                port: Some(process.port),
                network_enabled: Some(process.network_enabled),
                started_at: Some(process.started_at.to_rfc3339()),
                executable: Some(process.executable.clone()),
                ipc_path: process.ipc_path.clone(),
                outdated: process.outdated,
                api_listen: process.api_listen.clone(),
            },
            None => Self {
                running: false,
                pid: None,
                host: None,
                port: None,
                network_enabled: None,
                started_at: None,
                executable: None,
                ipc_path: None,
                outdated: false,
                api_listen: None,
            },
        }
    }
}

/// Shifts `path` to `path.1`, `path.1` to `path.2`, … keeping `keep` rotated
/// files, once `path` is larger than `limit` bytes. Returns whether it rotated.
fn rotate_log_if_larger(path: &Path, limit: u64, keep: usize) -> std::io::Result<bool> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.len() > limit => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let rotated = |index: usize| {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{index}"));
        PathBuf::from(name)
    };
    for index in (1..keep).rev() {
        match fs::rename(rotated(index), rotated(index + 1)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    if keep == 0 {
        fs::remove_file(path)?;
    } else {
        fs::rename(path, rotated(1))?;
    }
    Ok(true)
}

/// Rotates the log a detached daemon writes through stdout/stderr: the
/// parent redirected both to the log file, so after renaming it the fresh
/// file is installed over descriptors 1 and 2. Does nothing when stdout is
/// not that file (a foreground `daemon-run`).
#[cfg(unix)]
fn spawn_log_rotation(path: PathBuf) -> Option<tokio::task::JoinHandle<()>> {
    if !stdout_is_file(&path) {
        return None;
    }
    Some(tokio::spawn(async move {
        let mut checks = tokio::time::interval(LOG_ROTATE_CHECK_INTERVAL);
        checks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            checks.tick().await;
            let log = path.clone();
            match tokio::task::spawn_blocking(move || rotate_redirected_log(&log)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(log = %path.display(), %error, "failed to rotate the daemon log");
                }
                Err(error) => {
                    tracing::warn!(%error, "daemon log rotation task failed");
                }
            }
        }
    }))
}

#[cfg(unix)]
fn stdout_is_file(path: &Path) -> bool {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    let Ok(stdout) = std::io::stdout().as_fd().try_clone_to_owned() else {
        return false;
    };
    let (Ok(stdout), Ok(file)) = (fs::File::from(stdout).metadata(), fs::metadata(path)) else {
        return false;
    };
    stdout.dev() == file.dev() && stdout.ino() == file.ino()
}

#[cfg(unix)]
fn rotate_redirected_log(path: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    // Another process (a later `daemon start`) may have rotated it already.
    if !stdout_is_file(path) || !rotate_log_if_larger(path, LOG_ROTATE_BYTES, LOG_ROTATE_KEEP)? {
        return Ok(());
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    for target in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: dup2 atomically replaces a descriptor this process owns
        // with a duplicate of an open file; no Rust object owns 1 or 2.
        if unsafe { libc::dup2(log.as_raw_fd(), target) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    tracing::info!(log = %path.display(), "rotated the daemon log");
    Ok(())
}

fn reap_daemon_child(mut child: Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

async fn terminate_spawned_child(child: &mut Child) {
    #[cfg(unix)]
    let pid = child.id();
    #[cfg(unix)]
    unsafe {
        libc::kill(-(pid as i32), libc::SIGTERM);
    }
    #[cfg(windows)]
    let _ = child.kill();

    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        sleep(Duration::from_millis(25)).await;
    }

    #[cfg(unix)]
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub async fn stop(config: &Config) -> Result<Option<DaemonProcess>> {
    if read_pid_file(&config.data_dir)?.is_none() {
        recover(config)?;
    }
    let Some(process) = read_pid_file(&config.data_dir)? else {
        return Ok(None);
    };

    if process_has_exited(process.pid) && !daemon_health_check(&process) {
        remove_pid_file(&config.data_dir)?;
        return Ok(None);
    }
    if !process_matches_record(&process) {
        bail!(
            "refusing to stop pid {} because it does not match the recorded daemon executable {}",
            process.pid,
            process.executable.display()
        );
    }

    continue_process(process.pid)?;
    terminate_process(process.pid)?;

    let started = Instant::now();
    let mut forced = false;
    loop {
        let liveness = process_liveness(process.pid);
        if liveness.has_exited() && !daemon_health_check(&process) {
            break;
        }

        if liveness.is_stopped() {
            continue_process(process.pid)?;
        }

        if !forced && !liveness.has_exited() && started.elapsed() >= STOP_FORCE_AFTER {
            force_kill_process(process.pid)?;
            forced = true;
        }

        if started.elapsed() >= STOP_TIMEOUT {
            bail!(
                "daemon pid {} did not stop within {:?}",
                process.pid,
                STOP_TIMEOUT
            );
        }
        sleep(STATUS_POLL_INTERVAL).await;
    }

    remove_pid_file(&config.data_dir)?;
    Ok(Some(process))
}

pub async fn restart(config: Config) -> Result<DaemonProcess> {
    let _ = stop(&config).await?;
    start(config).await
}

pub fn status(config: &Config) -> Result<Option<DaemonProcess>> {
    let Some(process) = read_pid_file(&config.data_dir)? else {
        return Ok(None);
    };

    if process_matches_record(&process)
        && (process_liveness(process.pid).is_running() || daemon_health_check(&process))
    {
        let outdated = executable_is_outdated(&process);
        return Ok(Some(DaemonProcess {
            outdated,
            ..process
        }));
    }

    Ok(None)
}

/// Like [`status`], but when the pid file is missing it also looks for a
/// running daemon on the same data directory and records it again. Older
/// builds deleted the pid file of a daemon whose executable had been
/// replaced, leaving it running unmanaged and holding its port.
pub fn recover(config: &Config) -> Result<Option<DaemonProcess>> {
    if let Some(process) = status(config)? {
        return Ok(Some(process));
    }
    if read_pid_file(&config.data_dir)?.is_some() {
        return Ok(None);
    }
    let Some(process) = find_unrecorded_daemon(config) else {
        return Ok(None);
    };
    match write_pid_record(&process) {
        Ok(()) => {
            tracing::info!(
                pid = process.pid,
                listen = %process.listen_addr(),
                "recovered running daemon without a pid file"
            );
        }
        // Another caller recorded a daemon first; report whatever it wrote.
        Err(error) if read_pid_file(&config.data_dir)?.is_none() => return Err(error),
        Err(_) => {}
    }
    status(config)
}

pub async fn run(config: Config) -> Result<()> {
    crate::autostart::refresh_if_matching(&config);
    // A supervisor (launchd/systemd) may restart this process after a crash
    // that left the pid file behind; clear it when the recorded process is
    // gone so the restart can claim it.
    remove_stale_pid_file(&config.data_dir)?;
    let server = ManagedServer::start(config, ProviderProcessTracking::Enabled).await?;
    let api_listen = server
        .api_addr()
        .map(|addr| format!("{}:{}", server.config().api.host, addr.port()));
    let process = write_pid_file(
        server.config(),
        server.addr().port(),
        api_listen,
        server.ipc_path().map(Path::to_path_buf),
    )?;
    let pid_file = PidFileGuard {
        data_dir: server.config().data_dir.clone(),
        pid: process.pid,
    };
    let mut restart_config = server.config().clone();
    restart_config.port = process.port;

    tracing::info!(
        pid = process.pid,
        listen = %process.listen_addr(),
        pid_file = %pid_file_path(&process.data_dir).display(),
        "todex-agentd daemon ready"
    );

    #[cfg(unix)]
    let log_rotation = spawn_log_rotation(log_file_path(&process.data_dir));
    let (update_tx, update_rx) = watch::channel(None);
    let update_checks = update::enabled().then(|| tokio::spawn(watch_for_updates(update_tx)));
    let result = wait_for_shutdown_or_server_exit(server, update_rx).await;
    if let Some(checks) = update_checks {
        checks.abort();
    }
    #[cfg(unix)]
    if let Some(rotation) = log_rotation {
        rotation.abort();
    }
    let Some(version) = result? else {
        return Ok(());
    };
    // Remove the pid file first, so the replacement's `daemon start` does not
    // find this daemon and return it as already running.
    drop(pid_file);
    spawn_update_restart(&restart_config, &version)
}

async fn watch_for_updates(available: watch::Sender<Option<String>>) {
    let mut checks = tokio::time::interval_at(
        tokio::time::Instant::now() + UPDATE_CHECK_INTERVAL,
        UPDATE_CHECK_INTERVAL,
    );
    // After sleep or suspend, check once instead of catching up.
    checks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        checks.tick().await;
        if let Some(version) = update::check_for_daemon().await {
            tracing::info!(
                version,
                idle_minutes = UPDATE_RESTART_IDLE_AFTER.as_secs() / 60,
                "backend update available; restarting once no Agent has run for the idle period"
            );
            available.send_replace(Some(version));
        }
    }
}

/// Starts the replacement through `daemon start`, which installs the update
/// before launching it. Startup failures land in the daemon log.
fn spawn_update_restart(config: &Config, version: &str) -> Result<()> {
    let executable =
        update::installed_executable().context("failed to resolve current executable")?;
    let mut command = Command::new(&executable);
    command.arg("daemon").arg("start");
    detach_with_config(&mut command, config)?;
    update::prepare_handoff(&mut command, version);
    let child = command
        .spawn()
        .with_context(|| format!("failed to spawn update restart {}", executable.display()))?;
    tracing::info!(
        pid = child.id(),
        version,
        log = %log_file_path(&config.data_dir).display(),
        "daemon stopped for update; replacement is starting"
    );
    Ok(())
}

/// Measures how long the daemon has continuously had no Agent work.
#[derive(Debug, Default)]
struct IdleTimer {
    since: Option<Instant>,
}

impl IdleTimer {
    fn observe(&mut self, idle: bool, now: Instant) -> Duration {
        if !idle {
            self.since = None;
            return Duration::ZERO;
        }
        now.saturating_duration_since(*self.since.get_or_insert(now))
    }
}

/// The address-only pairing link shown as a QR code.
pub fn pairing_qr_payload(config: &Config, port: u16) -> Result<String> {
    Ok(crate::transport_crypto::pairing_link_json(config, port)?)
}

pub fn pid_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(PID_FILE_NAME)
}

pub fn log_file_path(data_dir: &Path) -> PathBuf {
    log_dir(data_dir).join(LOG_FILE_NAME)
}

fn log_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("logs")
}

fn read_pid_file(data_dir: &Path) -> Result<Option<DaemonProcess>> {
    let path = pid_file_path(data_dir);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    };

    let process = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    Ok(Some(process))
}

fn write_pid_file(
    config: &Config,
    port: u16,
    api_listen: Option<String>,
    ipc_path: Option<PathBuf>,
) -> Result<DaemonProcess> {
    fs::create_dir_all(&config.data_dir).with_context(|| {
        format!(
            "failed to create data directory {}",
            config.data_dir.display()
        )
    })?;
    set_owner_only_directory(&config.data_dir)?;
    let path = pid_file_path(&config.data_dir);
    let process = DaemonProcess {
        pid: std::process::id(),
        host: if config.network_enabled {
            config.host.clone()
        } else {
            std::net::Ipv4Addr::LOCALHOST.to_string()
        },
        port,
        network_enabled: config.network_enabled,
        data_dir: config.data_dir.clone(),
        workspace_roots: config.workspace_roots.clone(),
        started_at: Timestamp::now(),
        executable: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("todex-agentd")),
        api_listen,
        ipc_path,
        outdated: false,
    };
    match write_pid_record(&process) {
        // `recover` may have recorded this daemon between its listener
        // coming up and this write; take the record over.
        Err(_)
            if read_pid_file(&config.data_dir)?
                .is_some_and(|recorded| recorded.pid == process.pid) =>
        {
            fs::write(&path, serde_json::to_string_pretty(&process)?)
                .with_context(|| format!("failed to write {}", path.display()))?;
            Ok(process)
        }
        result => result.map(|()| process),
    }
}

fn write_pid_record(process: &DaemonProcess) -> Result<()> {
    let path = pid_file_path(&process.data_dir);
    let raw = serde_json::to_string_pretty(process)?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("failed to exclusively create {}", path.display()))?;
    file.write_all(raw.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync {}", path.display()))?;
    set_owner_only_file(&path)
}

fn remove_stale_pid_file(data_dir: &Path) -> Result<()> {
    let Some(process) = read_pid_file(data_dir)? else {
        return Ok(());
    };
    if process_has_exited(process.pid) || !process_matches_record(&process) {
        remove_pid_file(data_dir)?;
    }
    Ok(())
}

fn remove_pid_file(data_dir: &Path) -> Result<()> {
    match fs::remove_file(pid_file_path(data_dir)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to remove daemon pid file {}",
                pid_file_path(data_dir).display()
            )
        }),
    }
}

fn set_owner_only_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to protect {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn set_owner_only_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to protect {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Serves until shutdown. Returns the release to restart into once one is
/// available and no Agent has run for `UPDATE_RESTART_IDLE_AFTER`.
///
/// Sleeps on the shutdown signal, server exit and the update channel; Agent
/// idleness is only sampled while an update is pending.
async fn wait_for_shutdown_or_server_exit(
    server: ManagedServer,
    mut update: watch::Receiver<Option<String>>,
) -> Result<Option<String>> {
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    let mut idle = IdleTimer::default();
    // Without update checks the sender is gone and `changed` never waits.
    let mut updates_open = true;
    loop {
        let pending = update.borrow().is_some();
        tokio::select! {
            signal = &mut shutdown => {
                signal?;
                server.stop().await?;
                return Ok(None);
            }
            () = server.finished() => {
                server.wait().await?;
                return Ok(None);
            }
            changed = update.changed(), if updates_open && !pending => {
                updates_open = changed.is_ok();
                continue;
            }
            _ = sleep(IDLE_SAMPLE_INTERVAL), if pending => {}
        }

        let idle_for = idle.observe(server.is_agent_idle(), Instant::now());
        if idle_for < UPDATE_RESTART_IDLE_AFTER {
            continue;
        }
        let Some(version) = update.borrow().clone() else {
            continue;
        };
        tracing::info!(
            version,
            "no Agent is running; stopping the daemon to install the update"
        );
        server.stop().await?;
        return Ok(Some(version));
    }
}

pub(crate) async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        let mut terminate =
            signal(SignalKind::terminate()).context("failed to install SIGTERM handler")?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.context("failed to listen for Ctrl-C")?,
            _ = terminate.recv() => {}
        }
        Ok(())
    }

    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .context("failed to listen for Ctrl-C")?;
        Ok(())
    }
}

/// Signal the daemon's process group. Daemons spawned before `process_group(0)`
/// was adopted are not group leaders, so fall back to the single pid on ESRCH.
#[cfg(unix)]
fn signal_process_group_or_self(pid: u32, signal: i32) -> bool {
    if unsafe { libc::kill(-(pid as i32), signal) } == 0 {
        return true;
    }
    if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return unsafe { libc::kill(pid as i32, signal) } == 0;
    }
    false
}

fn continue_process(pid: u32) -> Result<()> {
    #[cfg(unix)]
    {
        if !signal_process_group_or_self(pid, libc::SIGCONT) && !process_has_exited(pid) {
            bail!("failed to send SIGCONT to daemon pid {pid}");
        }
    }
    #[cfg(not(unix))]
    let _ = pid;

    Ok(())
}

fn terminate_process(pid: u32) -> Result<()> {
    #[cfg(unix)]
    {
        if !signal_process_group_or_self(pid, libc::SIGTERM) && process_is_running(pid) {
            bail!("failed to send SIGTERM to daemon pid {pid}");
        }
    }

    #[cfg(windows)]
    {
        let status = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T"])
            .status()
            .with_context(|| format!("failed to stop daemon pid {pid}"))?;
        if !status.success() && process_is_running(pid) {
            bail!("failed to stop daemon pid {pid}");
        }
    }

    Ok(())
}

fn force_kill_process(pid: u32) -> Result<()> {
    #[cfg(unix)]
    {
        if !signal_process_group_or_self(pid, libc::SIGKILL) && !process_has_exited(pid) {
            bail!("failed to send SIGKILL to daemon pid {pid}");
        }
    }

    #[cfg(windows)]
    {
        let status = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .status()
            .with_context(|| format!("failed to force stop daemon pid {pid}"))?;
        if !status.success() && !process_has_exited(pid) {
            bail!("failed to force stop daemon pid {pid}");
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessLiveness {
    Missing,
    Running,
    #[cfg(unix)]
    Stopped,
    #[cfg(unix)]
    Zombie,
}

impl ProcessLiveness {
    fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    fn is_stopped(self) -> bool {
        #[cfg(unix)]
        {
            matches!(self, Self::Stopped)
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    fn has_exited(self) -> bool {
        #[cfg(unix)]
        {
            matches!(self, Self::Missing | Self::Zombie)
        }
        #[cfg(not(unix))]
        {
            matches!(self, Self::Missing)
        }
    }
}

fn process_has_exited(pid: u32) -> bool {
    process_liveness(pid).has_exited()
}

fn process_is_running(pid: u32) -> bool {
    let liveness = process_liveness(pid);
    liveness.is_running() || liveness.is_stopped()
}

fn process_matches_record(process: &DaemonProcess) -> bool {
    let Some(actual) = process_executable(process.pid) else {
        return false;
    };
    canonical_or_original(&actual) == canonical_or_original(&process.executable)
}

fn canonical_or_original(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether the daemon's executable path no longer holds the binary it runs:
/// it was rebuilt, updated in place, or deleted.
fn executable_is_outdated(process: &DaemonProcess) -> bool {
    let Ok(on_disk) = fs::metadata(&process.executable) else {
        return true;
    };
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        // `/proc/<pid>/exe` opens the inode the process runs, even unlinked.
        if let Ok(running) = fs::metadata(proc_path(process.pid).join("exe")) {
            return running.dev() != on_disk.dev() || running.ino() != on_disk.ino();
        }
    }
    on_disk
        .modified()
        .is_ok_and(|modified| Timestamp::try_from(modified).is_ok_and(|at| at > process.started_at))
}

#[cfg(target_os = "linux")]
fn proc_path(pid: u32) -> PathBuf {
    Path::new("/proc").join(pid.to_string())
}

#[cfg(target_os = "linux")]
fn process_executable(pid: u32) -> Option<PathBuf> {
    let path = fs::read_link(proc_path(pid).join("exe")).ok()?;
    // A replaced or deleted executable reads back as "<path> (deleted)".
    Some(
        path.to_str()
            .and_then(|raw| raw.strip_suffix(" (deleted)"))
            .map(PathBuf::from)
            .unwrap_or(path),
    )
}

/// Finds a healthy `daemon-run` process of this executable family serving
/// `config.data_dir` and rebuilds its pid file record from its arguments.
#[cfg(target_os = "linux")]
fn find_unrecorded_daemon(config: &Config) -> Option<DaemonProcess> {
    let data_dir = canonical_or_original(&config.data_dir);
    let own_pid = std::process::id();
    fs::read_dir("/proc")
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| *pid != own_pid)
        .find_map(|pid| {
            let executable = process_executable(pid)?;
            if !executable
                .file_name()?
                .to_str()?
                .starts_with("todex-agentd")
            {
                return None;
            }
            let cmdline = fs::read(proc_path(pid).join("cmdline")).ok()?;
            let args = cmdline
                .split(|byte| *byte == 0)
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect::<Vec<_>>();
            let process = daemon_record_from_args(pid, executable, &args, config)?;
            // A busy daemon may miss one short health timeout; it is only
            // checked once per recovery, so allow a few attempts.
            if canonical_or_original(&process.data_dir) != data_dir
                || !(0..3).any(|_| daemon_health_check(&process))
            {
                return None;
            }
            Some(DaemonProcess {
                started_at: process_started_at(pid).unwrap_or(process.started_at),
                ..process
            })
        })
}

#[cfg(not(target_os = "linux"))]
fn find_unrecorded_daemon(_config: &Config) -> Option<DaemonProcess> {
    // Elsewhere a replaced executable keeps matching its pid file record, so
    // the record is not lost in the first place.
    None
}

/// Parses `daemon-run` arguments as written by [`daemon_run_args`].
#[cfg(any(target_os = "linux", test))]
fn daemon_record_from_args(
    pid: u32,
    executable: PathBuf,
    args: &[String],
    config: &Config,
) -> Option<DaemonProcess> {
    if !args.iter().any(|arg| arg == "daemon-run") {
        return None;
    }
    let value = |flag: &str| {
        args.windows(2)
            .find(|pair| pair[0] == flag)
            .map(|pair| pair[1].clone())
    };
    let port = match value("--port") {
        Some(port) => port.parse::<u16>().ok()?,
        None => config.port,
    };
    if port == 0 {
        return None;
    }
    let workspace_roots = args
        .windows(2)
        .filter(|pair| pair[0] == "--workspace-root")
        .map(|pair| PathBuf::from(&pair[1]))
        .collect();
    let api_listen = value("--api-port").map(|api_port| {
        format!(
            "{}:{api_port}",
            value("--api-host").unwrap_or_else(|| config.api.host.clone())
        )
    });
    Some(DaemonProcess {
        pid,
        host: value("--host").unwrap_or_else(|| config.host.clone()),
        port,
        network_enabled: true,
        data_dir: value("--data-dir")
            .map(PathBuf::from)
            .unwrap_or_else(|| config.data_dir.clone()),
        workspace_roots,
        started_at: Timestamp::now(),
        executable,
        api_listen,
        ipc_path: None,
        outdated: false,
    })
}

/// Reads a process start time from `/proc/<pid>/stat` and the boot time.
#[cfg(target_os = "linux")]
fn process_started_at(pid: u32) -> Option<Timestamp> {
    let stat = fs::read_to_string(proc_path(pid).join("stat")).ok()?;
    // Field 22 (starttime); the fields after the parenthesized name start at 3.
    let start_ticks = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse::<u64>()
        .ok()?;
    let boot_time = fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse::<i64>()
        .ok()?;
    let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks_per_second <= 0 {
        return None;
    }
    let millis = (start_ticks as i64).checked_mul(1000)? / ticks_per_second as i64;
    Timestamp::from_millisecond(boot_time.checked_mul(1000)?.checked_add(millis)?).ok()
}

#[cfg(target_os = "macos")]
fn process_executable(pid: u32) -> Option<PathBuf> {
    let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    if length <= 0 {
        return None;
    }
    buffer.truncate(length as usize);
    Some(PathBuf::from(String::from_utf8_lossy(&buffer).into_owned()))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn process_executable(pid: u32) -> Option<PathBuf> {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
}

#[cfg(windows)]
fn process_executable(pid: u32) -> Option<PathBuf> {
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("(Get-Process -Id {pid} -ErrorAction Stop).Path"),
        ])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
}

fn process_liveness(pid: u32) -> ProcessLiveness {
    #[cfg(target_os = "linux")]
    {
        let status_path = Path::new("/proc").join(pid.to_string()).join("status");
        let raw = match fs::read_to_string(status_path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return ProcessLiveness::Missing;
            }
            Err(_) => return ProcessLiveness::Running,
        };
        let state = raw
            .lines()
            .find_map(|line| line.strip_prefix("State:"))
            .and_then(|value| value.trim().chars().next());
        match state {
            Some('T') | Some('t') => ProcessLiveness::Stopped,
            Some('Z') => ProcessLiveness::Zombie,
            Some(_) => ProcessLiveness::Running,
            None => ProcessLiveness::Running,
        }
    }

    #[cfg(target_os = "macos")]
    {
        // `ps` costs a fork+exec per call; the TUI polls liveness every tick
        // and each spawn triggers a fresh syspolicyd/XProtect evaluation of
        // this binary. `proc_pidinfo` answers the same question in-process.
        let Ok(pid) = libc::c_int::try_from(pid) else {
            return ProcessLiveness::Missing;
        };
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
            )
        };
        if written != std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int {
            // ESRCH means the pid is gone; anything else (for example EPERM on
            // a process owned by another user) means it exists but cannot be
            // inspected, which must not be reported as "exited".
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) => ProcessLiveness::Missing,
                _ => ProcessLiveness::Running,
            };
        }
        match info.pbi_status {
            libc::SSTOP => ProcessLiveness::Stopped,
            libc::SZOMB => ProcessLiveness::Zombie,
            _ => ProcessLiveness::Running,
        }
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let output = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "state="])
            .output();
        match output {
            Ok(output) if output.status.success() => {
                match String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .chars()
                    .next()
                {
                    Some('T') | Some('t') => ProcessLiveness::Stopped,
                    Some('Z') => ProcessLiveness::Zombie,
                    Some(_) => ProcessLiveness::Running,
                    None => ProcessLiveness::Missing,
                }
            }
            _ => ProcessLiveness::Missing,
        }
    }

    #[cfg(windows)]
    {
        if Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}")])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()))
            .unwrap_or(false)
        {
            ProcessLiveness::Running
        } else {
            ProcessLiveness::Missing
        }
    }
}

fn daemon_health_check(process: &DaemonProcess) -> bool {
    let Some(addr) = health_addr(&process.host, process.port) else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, HEALTH_TIMEOUT) else {
        return false;
    };

    let _ = stream.set_read_timeout(Some(HEALTH_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HEALTH_TIMEOUT));
    let request = format!("GET /v2/version HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }

    let mut response = String::new();
    match stream.read_to_string(&mut response) {
        Ok(_) => response.contains(" 200 ") && response.contains(r#""name":"todex-agentd""#),
        Err(_) => false,
    }
}

fn port_is_listening(host: &str, port: u16) -> bool {
    if port == 0 {
        return false;
    }
    health_addr(host, port)
        .and_then(|addr| TcpStream::connect_timeout(&addr, HEALTH_TIMEOUT).ok())
        .is_some()
}

fn health_addr(host: &str, port: u16) -> Option<SocketAddr> {
    let host = match host {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        value => value,
    };
    let addr = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    addr.parse().ok()
}

struct PidFileGuard {
    data_dir: PathBuf,
    pid: u32,
}

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        let should_remove = read_pid_file(&self.data_dir)
            .ok()
            .flatten()
            .map(|process| process.pid == self.pid)
            .unwrap_or(false);
        if should_remove {
            let _ = remove_pid_file(&self.data_dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{env, fs, net::TcpListener};

    #[cfg(unix)]
    use std::{process::Command, thread};

    use super::{
        daemon_record_from_args, daemon_run_args, pid_file_path, port_is_listening,
        process_is_running, process_matches_record, rotate_log_if_larger, status, DaemonProcess,
        IdleTimer, UPDATE_RESTART_IDLE_AFTER,
    };
    #[cfg(target_os = "linux")]
    use super::{executable_is_outdated, process_has_exited, process_started_at};
    #[cfg(unix)]
    use super::{process_liveness, ProcessLiveness};
    use crate::config::{AgentConfig, Config, PairingEncryption, SecurityConfig};
    use jiff::Timestamp;
    use std::time::{Duration, Instant};

    #[cfg(unix)]
    #[test]
    fn the_daemon_does_not_inherit_descriptors_its_launcher_leaked() {
        use std::os::fd::AsRawFd;

        // An inheritable descriptor at a number nothing else uses, like the
        // socket Chromium leaves open in the desktop app.
        let file = fs::File::open("/dev/null").unwrap();
        let leaked = (900..1000)
            // SAFETY: F_GETFD only reads the flags of a possibly unused fd.
            .find(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } == -1)
            .unwrap();
        // SAFETY: `leaked` is unused; dup2 never sets close-on-exec.
        assert_eq!(unsafe { libc::dup2(file.as_raw_fd(), leaked) }, leaked);
        let check = format!("[ -e /dev/fd/{leaked} ] && echo open || echo closed");
        let child_sees = |command: &mut Command| {
            let output = command.arg("-c").arg(&check).output().unwrap();
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };

        assert_eq!(child_sees(&mut Command::new("/bin/sh")), "open");
        let mut command = Command::new("/bin/sh");
        super::close_inherited_fds_on_exec(&mut command);
        assert_eq!(child_sees(&mut command), "closed");
        // SAFETY: `leaked` is the dup made above.
        unsafe { libc::close(leaked) };
    }

    #[test]
    fn status_report_json_has_every_field_whether_or_not_running() {
        assert_eq!(
            serde_json::to_value(super::StatusReport::new(None)).unwrap(),
            serde_json::json!({
                "running": false, "pid": null, "host": null, "port": null,
                "networkEnabled": null, "startedAt": null, "executable": null, "ipcPath": null,
                "outdated": false, "apiListen": null,
            })
        );
        let process = DaemonProcess {
            pid: 42,
            host: "127.0.0.1".to_owned(),
            port: 7345,
            network_enabled: true,
            data_dir: std::path::PathBuf::from("/data"),
            workspace_roots: Vec::new(),
            started_at: "2026-10-01T08:00:00Z".parse().unwrap(),
            executable: std::path::PathBuf::from("/bin/todex-agentd"),
            api_listen: None,
            ipc_path: Some(std::path::PathBuf::from("/data/agentd.sock")),
            outdated: true,
        };
        assert_eq!(
            serde_json::to_value(super::StatusReport::new(Some(&process))).unwrap(),
            serde_json::json!({
                "running": true, "pid": 42, "host": "127.0.0.1", "port": 7345,
                "networkEnabled": true,
                "startedAt": "2026-10-01T08:00:00+00:00",
                "executable": "/bin/todex-agentd", "ipcPath": "/data/agentd.sock",
                "outdated": true, "apiListen": null,
            })
        );
        // daemon.json keeps the bound path.
        let recorded: DaemonProcess =
            serde_json::from_str(&serde_json::to_string(&process).unwrap()).unwrap();
        assert_eq!(recorded.ipc_path, process.ipc_path);
    }

    #[test]
    fn daemon_log_rotates_past_the_limit_and_keeps_three() {
        let dir = unique_tmp_dir("todex-daemon-log-rotation");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("daemon.log");
        let rotated = |index: usize| dir.join(format!("daemon.log.{index}"));

        assert!(!rotate_log_if_larger(&log, 8, 3).unwrap(), "missing log");
        fs::write(&log, "12345678").unwrap();
        assert!(!rotate_log_if_larger(&log, 8, 3).unwrap(), "at the limit");

        for generation in 0..5 {
            fs::write(&log, format!("generation {generation}")).unwrap();
            assert!(rotate_log_if_larger(&log, 8, 3).unwrap());
            assert!(!log.exists());
        }
        assert_eq!(fs::read_to_string(rotated(1)).unwrap(), "generation 4");
        assert_eq!(fs::read_to_string(rotated(2)).unwrap(), "generation 3");
        assert_eq!(fs::read_to_string(rotated(3)).unwrap(), "generation 2");
        assert!(!rotated(4).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn idle_timer_restarts_whenever_an_agent_runs() {
        let start = Instant::now();
        let mut idle = IdleTimer::default();
        assert_eq!(idle.observe(true, start), Duration::ZERO);
        assert_eq!(
            idle.observe(true, start + UPDATE_RESTART_IDLE_AFTER),
            UPDATE_RESTART_IDLE_AFTER
        );
        assert_eq!(
            idle.observe(false, start + Duration::from_secs(301)),
            Duration::ZERO
        );
        let resumed = start + Duration::from_secs(302);
        assert_eq!(idle.observe(true, resumed), Duration::ZERO);
        assert_eq!(
            idle.observe(true, resumed + Duration::from_secs(60)),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn port_preflight_detects_an_existing_listener() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind listener");
        let port = listener.local_addr().expect("listener address").port();

        assert!(port_is_listening("127.0.0.1", port));
        assert!(port_is_listening("0.0.0.0", port));
        assert!(!port_is_listening("127.0.0.1", 0));
    }

    #[test]
    fn status_reports_current_process_from_pid_file() {
        let root = unique_tmp_dir("todex-daemon-status-running");
        let config = test_config(root.clone());
        fs::create_dir_all(&config.data_dir).expect("create data dir");
        let process = DaemonProcess {
            pid: std::process::id(),
            host: config.host.clone(),
            port: config.port,
            network_enabled: true,
            data_dir: config.data_dir.clone(),
            workspace_roots: config.workspace_roots.clone(),
            started_at: Timestamp::now(),
            executable: env::current_exe().unwrap(),
            api_listen: None,
            ipc_path: None,
            outdated: false,
        };
        fs::write(
            pid_file_path(&config.data_dir),
            serde_json::to_string_pretty(&process).unwrap(),
        )
        .expect("write pid file");

        let detected = status(&config).expect("read daemon status").unwrap();

        assert_eq!(detected.pid, std::process::id());
        assert!(process_is_running(detected.pid));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn status_ignores_stale_pid_file_without_deleting_it() {
        let root = unique_tmp_dir("todex-daemon-status-stale");
        let config = test_config(root.clone());
        fs::create_dir_all(&config.data_dir).expect("create data dir");
        let process = DaemonProcess {
            pid: u32::MAX,
            host: config.host.clone(),
            port: config.port,
            network_enabled: true,
            data_dir: config.data_dir.clone(),
            workspace_roots: config.workspace_roots.clone(),
            started_at: Timestamp::now(),
            executable: env::current_exe().unwrap(),
            api_listen: None,
            ipc_path: None,
            outdated: false,
        };
        fs::write(
            pid_file_path(&config.data_dir),
            serde_json::to_string_pretty(&process).unwrap(),
        )
        .expect("write pid file");

        assert!(status(&config).expect("read daemon status").is_none());
        assert!(pid_file_path(&config.data_dir).exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn daemon_identity_rejects_a_reused_pid_with_another_executable() {
        let process = DaemonProcess {
            pid: std::process::id(),
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            data_dir: std::env::temp_dir(),
            workspace_roots: vec![std::env::temp_dir()],
            started_at: Timestamp::now(),
            executable: std::env::temp_dir().join("definitely-not-todex-agentd"),
            api_listen: None,
            ipc_path: None,
            outdated: false,
        };
        assert!(!process_matches_record(&process));
    }

    #[test]
    fn daemon_record_round_trips_daemon_run_args() {
        let root = unique_tmp_dir("todex-daemon-run-args");
        let mut config = test_config(root.clone());
        config.api.enabled = true;
        let mut args = vec!["todex-agentd".to_owned(), "daemon-run".to_owned()];
        args.extend(
            daemon_run_args(&config)
                .into_iter()
                .map(|arg| arg.to_string_lossy().into_owned()),
        );

        let record =
            daemon_record_from_args(42, env::current_exe().unwrap(), &args, &config).unwrap();

        assert_eq!(record.pid, 42);
        assert_eq!(record.listen_addr(), "127.0.0.1:7345");
        assert_eq!(record.data_dir, config.data_dir);
        assert_eq!(record.workspace_roots, config.workspace_roots);
        assert_eq!(
            record.api_listen,
            Some(format!("{}:{}", config.api.host, config.api.port))
        );
        assert!(
            daemon_record_from_args(42, env::current_exe().unwrap(), &args[2..], &config).is_none()
        );
    }

    /// Rebuilding or updating the daemon binary must not make the running
    /// daemon look stopped (which used to delete its pid file); it should be
    /// reported as running and outdated instead.
    #[cfg(target_os = "linux")]
    #[test]
    fn replaced_executable_still_matches_and_is_outdated() {
        let root = unique_tmp_dir("todex-daemon-replaced-exe");
        fs::create_dir_all(&root).expect("create temp dir");
        let executable = root.join("todex-agentd");
        fs::copy("/bin/sleep", &executable).expect("copy sleep");
        let record = |pid| DaemonProcess {
            pid,
            host: "127.0.0.1".to_owned(),
            port: 0,
            network_enabled: true,
            data_dir: root.clone(),
            workspace_roots: Vec::new(),
            started_at: Timestamp::now(),
            executable: executable.clone(),
            api_listen: None,
            ipc_path: None,
            outdated: false,
        };
        // Stops the `sleep 30` helper however the test ends, panics included.
        struct Helper(std::process::Child);
        impl Drop for Helper {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        // Concurrent tests forking while the copy was open can briefly keep
        // a write handle alive, which fails exec with ETXTBSY, and under a
        // loaded full test run the helper occasionally dies before it is
        // inspected. Retry until a live helper runs the copied executable.
        let deadline = Instant::now() + Duration::from_secs(10);
        let (_helper, process) = loop {
            assert!(
                Instant::now() < deadline,
                "no live helper ran the copied executable"
            );
            let mut helper = match Command::new(&executable).arg("30").spawn() {
                Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) => {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                result => Helper(result.expect("spawn copied executable")),
            };
            let child = &mut helper.0;
            let process = record(child.id());
            let settle = Instant::now() + Duration::from_secs(1);
            while !process_matches_record(&process) && Instant::now() < settle {
                if child.try_wait().expect("poll helper").is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            if process_matches_record(&process) {
                break (helper, process);
            }
            match child.try_wait().expect("poll helper") {
                Some(status) => eprintln!("helper {} exited early: {status}", process.pid),
                None => panic!(
                    "live helper {} runs {:?}, not {}",
                    process.pid,
                    fs::read_link(format!("/proc/{}/exe", process.pid)),
                    executable.display()
                ),
            }
        };
        assert!(!executable_is_outdated(&process));

        fs::remove_file(&executable).expect("remove executable");
        assert!(process_matches_record(&process));
        assert!(executable_is_outdated(&process));

        fs::copy("/bin/sleep", &executable).expect("replace executable");
        assert!(process_matches_record(&process));
        assert!(executable_is_outdated(&process));
        assert!(
            process_started_at(process.pid).is_some_and(|started| Timestamp::now()
                .duration_since(started)
                .as_secs()
                .abs()
                < 60)
        );

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn status_ignores_stopped_pid_file() {
        let root = unique_tmp_dir("todex-daemon-status-stopped");
        let config = test_config(root.clone());
        fs::create_dir_all(&config.data_dir).expect("create data dir");
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .spawn()
            .expect("spawn sleeping process");
        let pid = child.id();
        send_signal("-STOP", pid);
        if process_liveness(pid) != ProcessLiveness::Stopped {
            send_signal("-CONT", pid);
            send_signal("-TERM", pid);
            let _ = child.wait();
            let _ = fs::remove_dir_all(root);
            return;
        }
        wait_for_liveness(pid, ProcessLiveness::Stopped);
        let process = DaemonProcess {
            pid,
            host: config.host.clone(),
            port: config.port,
            network_enabled: true,
            data_dir: config.data_dir.clone(),
            workspace_roots: config.workspace_roots.clone(),
            started_at: Timestamp::now(),
            executable: env::current_exe().unwrap(),
            api_listen: None,
            ipc_path: None,
            outdated: false,
        };
        fs::write(
            pid_file_path(&config.data_dir),
            serde_json::to_string_pretty(&process).unwrap(),
        )
        .expect("write pid file");

        assert!(status(&config).expect("read daemon status").is_none());

        send_signal("-CONT", pid);
        send_signal("-TERM", pid);
        let _ = child.wait();
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_has_exited_treats_zombies_as_exited() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn exiting process");
        let pid = child.id();
        wait_for_liveness(pid, ProcessLiveness::Zombie);

        assert!(process_has_exited(pid));

        let _ = child.wait();
    }

    #[cfg(unix)]
    fn send_signal(signal: &str, pid: u32) {
        let status = Command::new("kill")
            .arg(signal)
            .arg(pid.to_string())
            .status()
            .expect("send signal");
        assert!(status.success(), "failed to send {signal} to pid {pid}");
    }

    #[cfg(any(unix, target_os = "linux"))]
    fn wait_for_liveness(pid: u32, expected: ProcessLiveness) {
        for _ in 0..50 {
            if process_liveness(pid) == expected {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(process_liveness(pid), expected);
    }

    fn test_config(root: std::path::PathBuf) -> Config {
        Config {
            host: "127.0.0.1".to_owned(),
            port: 7345,
            network_enabled: true,
            pairing_encryption: PairingEncryption::default(),
            data_dir: root.join("data"),
            workspace_roots: vec![root.join("workspace")],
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
                acp_profiles: Default::default(),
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

    fn unique_tmp_dir(label: &str) -> std::path::PathBuf {
        env::temp_dir().join(format!("{label}-{}", std::process::id()))
    }
}
