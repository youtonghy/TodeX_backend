//! Registers the daemon to start when the user logs in: a launchd agent on
//! macOS, a systemd user service on Linux, and the Run registry key on
//! Windows. Every registration launches `daemon-run` in the foreground, so
//! the supervisor owns the process lifecycle while `daemon status`/`stop`
//! keep working through the pid file.

#[cfg(any(target_os = "macos", target_os = "linux"))]
use anyhow::Context;
use anyhow::Result;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::PathBuf;

use crate::config::Config;

/// Whether a login-time launch is registered, and where it lives.
#[derive(Debug)]
pub struct Registration {
    pub enabled: bool,
    /// The platform registration: a plist path, a systemd unit, or a
    /// registry value.
    pub location: String,
    /// A non-fatal caveat worth showing the user (for example, lingering
    /// could not be enabled).
    pub note: Option<String>,
}

/// Result of [`refresh`], which migrates or hardens an existing login
/// autostart registration without enabling one that is off or hijacking one
/// owned by a different installation.
#[derive(Debug, PartialEq, Eq)]
pub enum RefreshOutcome {
    NotEnabled {
        location: String,
    },
    DifferentExecutable {
        location: String,
        registered: std::path::PathBuf,
    },
    UpToDate {
        location: String,
    },
    Updated {
        location: String,
        stopped_loop: bool,
        note: Option<String>,
    },
}

pub fn status() -> Result<Registration> {
    platform::status()
}

pub fn enable(config: &Config) -> Result<Registration> {
    platform::enable(config)
}

pub fn disable() -> Result<Registration> {
    platform::disable()
}

pub fn refresh(config: &Config) -> Result<RefreshOutcome> {
    platform::refresh(config)
}

/// Best-effort startup self-healing: migrates an outdated or broken login
/// autostart registration that belongs to this executable without ever
/// blocking daemon startup or touching another installation's registration.
pub fn refresh_if_matching(config: &Config) {
    if cfg!(test) || config.deployment.kind == crate::config::Deployment::Container {
        return;
    }
    match refresh(config) {
        Ok(RefreshOutcome::Updated {
            location,
            stopped_loop,
            note,
        }) => {
            tracing::info!(
                %location,
                stopped_loop,
                "refreshed login autostart registration"
            );
            if let Some(note) = note {
                tracing::warn!(%location, %note, "login autostart refresh caveat");
            }
        }
        Ok(
            RefreshOutcome::NotEnabled { .. }
            | RefreshOutcome::DifferentExecutable { .. }
            | RefreshOutcome::UpToDate { .. },
        ) => {}
        Err(error) => {
            tracing::warn!(%error, "failed to refresh login autostart registration");
        }
    }
}

/// The launch arguments shared by `daemon start` and the login entry.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn daemon_run_args(config: &Config) -> Vec<String> {
    crate::daemon::daemon_run_args(config)
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| !home.as_os_str().is_empty())
        .context("$HOME is not set")
}

/// A launchd/systemd launch gets a sparse environment, so the registrations
/// snapshot the PATH the user installed providers under.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn inherited_path() -> Option<String> {
    std::env::var_os("PATH")
        .filter(|path| !path.is_empty())
        .map(|path| path.to_string_lossy().into_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn same_executable(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(any(target_os = "macos", test))]
mod plist_util {
    use std::path::{Path, PathBuf};

    pub(super) fn xml_escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }

    fn xml_unescape(value: &str) -> String {
        value
            .replace("&quot;", "\"")
            .replace("&gt;", ">")
            .replace("&lt;", "<")
            .replace("&amp;", "&")
    }

    pub(super) fn plist_xml(
        executable: &Path,
        args: &[String],
        log: &Path,
        path_env: Option<&str>,
    ) -> String {
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n<dict>\n\
             \t<key>Label</key>\n\
             \t<string>com.todex.agentd</string>\n\
             \t<key>ProgramArguments</key>\n\t<array>\n",
        );
        let executable = executable.to_string_lossy();
        xml.push_str(&format!(
            "\t\t<string>{}</string>\n",
            xml_escape(&executable)
        ));
        xml.push_str("\t\t<string>daemon-run</string>\n");
        for arg in args {
            xml.push_str(&format!("\t\t<string>{}</string>\n", xml_escape(arg)));
        }
        xml.push_str("\t</array>\n");
        if let Some(path_env) = path_env {
            xml.push_str("\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>PATH</key>\n");
            xml.push_str(&format!(
                "\t\t<string>{}</string>\n\t</dict>\n",
                xml_escape(path_env)
            ));
        }
        let log = xml_escape(&log.to_string_lossy());
        xml.push_str(&format!(
            "\t<key>RunAtLoad</key>\n\t<true/>\n\
             \t<key>StandardOutPath</key>\n\t<string>{log}</string>\n\
             \t<key>StandardErrorPath</key>\n\t<string>{log}</string>\n\
             </dict>\n</plist>\n"
        ));
        xml
    }

    /// Byte span of the inner text of the first `<string>…</string>` inside
    /// `<key>ProgramArguments</key> … <array>`.
    fn first_program_argument_span(xml: &str) -> Option<(usize, usize)> {
        let key_start = xml.find("<key>ProgramArguments</key>")?;
        let after_key = key_start + "<key>ProgramArguments</key>".len();
        let array_rel = xml[after_key..].find("<array>")?;
        let array_start = after_key + array_rel + "<array>".len();
        let array_end_rel = xml[array_start..].find("</array>")?;
        let array_body = &xml[array_start..array_start + array_end_rel];
        let str_rel = array_body.find("<string>")?;
        let content_start = array_start + str_rel + "<string>".len();
        let close_rel = xml[content_start..array_start + array_end_rel].find("</string>")?;
        Some((content_start, content_start + close_rel))
    }

    pub(super) fn parse_executable(xml: &str) -> Option<PathBuf> {
        let (start, end) = first_program_argument_span(xml)?;
        Some(PathBuf::from(xml_unescape(&xml[start..end])))
    }

    pub(super) fn replace_executable(xml: &str, executable: &Path) -> Option<String> {
        let (start, end) = first_program_argument_span(xml)?;
        let escaped = xml_escape(&executable.to_string_lossy());
        let mut updated = String::with_capacity(xml.len() + escaped.len());
        updated.push_str(&xml[..start]);
        updated.push_str(&escaped);
        updated.push_str(&xml[end..]);
        Some(updated)
    }
}

#[cfg(any(target_os = "linux", test))]
mod systemd_unit {
    use std::path::{Path, PathBuf};

    use clap::Parser;

    use crate::config::ServeArgs;

    #[derive(Debug, Parser)]
    #[command(name = "daemon-run")]
    struct DaemonRunArgsParser {
        #[command(flatten)]
        _args: ServeArgs,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum MigrationPlan {
        DifferentExecutable(PathBuf),
        UpToDate,
        Rewrite(String),
    }

    #[derive(Debug, Default)]
    struct ParsedUnit {
        exec_start_raw: Option<String>,
        environment_lines: Vec<String>,
        has_restart: bool,
        has_start_limit_burst: bool,
        has_start_limit_interval: bool,
        has_restart_prevent_exit_status: bool,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct ParsedExecStart {
        pub executable: PathBuf,
        pub has_daemon_run: bool,
        pub is_serve: bool,
        pub args: Vec<String>,
        pub has_unescaped_dollar: bool,
    }

    /// Unit files expand `%` specifiers and parse quotes/backslashes in
    /// command lines, so values are always quoted with those escaped.
    pub(super) fn systemd_quote(value: &str) -> String {
        let mut quoted = String::with_capacity(value.len() + 2);
        quoted.push('"');
        for ch in value.chars() {
            match ch {
                '"' | '\\' => quoted.push('\\'),
                '%' => {
                    quoted.push('%');
                    quoted.push('%');
                    continue;
                }
                _ => {}
            }
            quoted.push(ch);
        }
        quoted.push('"');
        quoted
    }

    /// [`systemd_quote`] for `ExecStart=`, which also expands `$VAR` and
    /// `${VAR}` (even inside quotes); `$$` is a literal `$`.
    pub(super) fn systemd_exec_quote(value: &str) -> String {
        systemd_quote(value).replace('$', "$$")
    }

    pub(super) fn unit_text(executable: &Path, args: &[String], path_env: Option<&str>) -> String {
        let env_lines: Vec<String> = path_env
            .map(|path| format!("Environment={}", systemd_quote(&format!("PATH={path}"))))
            .into_iter()
            .collect();
        unit_text_with_env_lines(executable, args, &env_lines)
    }

    pub(super) fn unit_text_with_env_lines(
        executable: &Path,
        args: &[String],
        env_lines: &[String],
    ) -> String {
        let mut unit = String::from(
            "[Unit]\n\
             Description=TodeX agent daemon\n\
             StartLimitIntervalSec=60\n\
             StartLimitBurst=5\n\n\
             [Service]\n\
             Type=simple\n",
        );
        for line in env_lines {
            unit.push_str(line);
            unit.push('\n');
        }
        // Like the launchd plist and the Run value, the unit itself names
        // the `daemon-run` subcommand ahead of its arguments.
        let mut exec = systemd_exec_quote(&executable.to_string_lossy());
        exec.push_str(" \"daemon-run\"");
        for arg in args {
            exec.push(' ');
            exec.push_str(&systemd_exec_quote(arg));
        }
        // `RestartSec=3` exceeds systemd's default 10s/5-burst window (2s/try),
        // so without explicit StartLimit* and RestartPreventExitStatus=2 (clap
        // CLI error) a broken unit would crash-loop forever.
        unit.push_str(&format!(
            "ExecStart={exec}\n\
             Restart=on-failure\n\
             RestartSec=3\n\
             RestartPreventExitStatus=2\n\
             SyslogIdentifier=todex-agentd\n\n\
             [Install]\n\
             WantedBy=default.target\n"
        ));
        unit
    }

    fn parse_unit(content: &str) -> ParsedUnit {
        let mut parsed = ParsedUnit::default();
        let mut section = "";
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line;
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            match (section, key) {
                ("[Unit]" | "[Service]", "StartLimitBurst") if !value.is_empty() => {
                    parsed.has_start_limit_burst = true;
                }
                ("[Unit]" | "[Service]", "StartLimitIntervalSec" | "StartLimitInterval")
                    if !value.is_empty() =>
                {
                    parsed.has_start_limit_interval = true;
                }
                ("[Service]", "ExecStart") if !value.is_empty() => {
                    parsed.exec_start_raw = Some(value.to_owned());
                }
                ("[Service]", "Environment") if !value.is_empty() => {
                    parsed.environment_lines.push(line.to_owned());
                }
                ("[Service]", "Restart") => {
                    parsed.has_restart = !value.is_empty() && value != "no";
                }
                ("[Service]", "RestartPreventExitStatus") if !value.is_empty() => {
                    parsed.has_restart_prevent_exit_status = true;
                }
                _ => {}
            }
        }
        parsed
    }

    pub(super) fn parse_exec_start(raw: &str) -> Option<ParsedExecStart> {
        let mut trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Strip systemd's optional unquoted command prefixes (-, @, +, !, :).
        if !trimmed.starts_with('"') && !trimmed.starts_with('\'') {
            trimmed = trimmed.trim_start_matches(['-', '@', '+', '!', ':']);
        }

        let mut tokens = Vec::new();
        let mut current = String::new();
        let mut in_token = false;
        let mut quote: Option<char> = None;
        let mut has_unescaped_dollar = false;
        let mut chars = trimmed.chars().peekable();

        while let Some(ch) = chars.next() {
            match quote {
                Some(q) => match ch {
                    '\\' => {
                        let next = chars.next()?;
                        current.push(next);
                    }
                    '%' if chars.peek() == Some(&'%') => {
                        chars.next();
                        current.push('%');
                    }
                    '$' => {
                        if chars.peek() == Some(&'$') {
                            chars.next();
                        } else {
                            has_unescaped_dollar = true;
                        }
                        current.push('$');
                    }
                    c if c == q => {
                        quote = None;
                    }
                    other => current.push(other),
                },
                None => match ch {
                    c if c.is_ascii_whitespace() => {
                        if in_token {
                            tokens.push(std::mem::take(&mut current));
                            in_token = false;
                        }
                    }
                    '"' | '\'' => {
                        quote = Some(ch);
                        in_token = true;
                    }
                    '\\' => {
                        let next = chars.next()?;
                        current.push(next);
                        in_token = true;
                    }
                    '%' if chars.peek() == Some(&'%') => {
                        chars.next();
                        current.push('%');
                        in_token = true;
                    }
                    '$' => {
                        if chars.peek() == Some(&'$') {
                            chars.next();
                        } else {
                            has_unescaped_dollar = true;
                        }
                        current.push('$');
                        in_token = true;
                    }
                    other => {
                        current.push(other);
                        in_token = true;
                    }
                },
            }
        }
        if quote.is_some() {
            return None;
        }
        if in_token {
            tokens.push(current);
        }
        let executable = PathBuf::from(tokens.first()?);
        let second = tokens.get(1).map(String::as_str);
        let has_daemon_run = second == Some("daemon-run");
        let is_serve = second == Some("serve");
        let args = if has_daemon_run || is_serve {
            tokens[2..].to_vec()
        } else {
            tokens[1..].to_vec()
        };
        Some(ParsedExecStart {
            executable,
            has_daemon_run,
            is_serve,
            args,
            has_unescaped_dollar,
        })
    }

    pub(super) fn valid_daemon_run_args(args: &[String]) -> bool {
        DaemonRunArgsParser::try_parse_from(
            std::iter::once("daemon-run").chain(args.iter().map(String::as_str)),
        )
        .is_ok()
    }

    pub(super) fn plan_migration(
        existing: &str,
        current_exe: &Path,
        fallback_args: &[String],
        fallback_path_env: Option<&str>,
        exe_exists: impl Fn(&Path) -> bool,
        same_exe: impl Fn(&Path, &Path) -> bool,
    ) -> MigrationPlan {
        let unit = parse_unit(existing);
        let env_lines: Vec<String> = if unit.environment_lines.is_empty() {
            fallback_path_env
                .map(|path| format!("Environment={}", systemd_quote(&format!("PATH={path}"))))
                .into_iter()
                .collect()
        } else {
            unit.environment_lines
        };

        let Some(exec) = unit.exec_start_raw.as_deref().and_then(parse_exec_start) else {
            return MigrationPlan::Rewrite(unit_text_with_env_lines(
                current_exe,
                fallback_args,
                &env_lines,
            ));
        };

        let same = same_exe(&exec.executable, current_exe);
        if !same && exe_exists(&exec.executable) {
            return MigrationPlan::DifferentExecutable(exec.executable);
        }

        // Preserve a unit the user hand-edited to run `serve`.
        if exec.is_serve && same {
            return MigrationPlan::UpToDate;
        }

        let exe_dangling = !same;
        let missing_subcommand = !exec.has_daemon_run;
        let unescaped_dollar = exec.has_unescaped_dollar;
        let missing_restart_limits = unit.has_restart
            && (!unit.has_start_limit_burst
                || !unit.has_start_limit_interval
                || !unit.has_restart_prevent_exit_status);
        let args_valid = valid_daemon_run_args(&exec.args);
        let invalid_daemon_run_args = exec.has_daemon_run && !args_valid;

        if !exe_dangling
            && !missing_subcommand
            && !unescaped_dollar
            && !missing_restart_limits
            && !invalid_daemon_run_args
        {
            return MigrationPlan::UpToDate;
        }

        let args = if args_valid {
            exec.args.as_slice()
        } else {
            fallback_args
        };
        MigrationPlan::Rewrite(unit_text_with_env_lines(current_exe, args, &env_lines))
    }
}

#[cfg(any(target_os = "windows", test))]
mod windows_run_util {
    use std::path::{Path, PathBuf};

    pub(super) fn format_command_line(executable: &Path, args: &[String]) -> String {
        let mut command_line = format!("\"{}\"", executable.to_string_lossy());
        command_line.push_str(" \"daemon-run\"");
        for arg in args {
            command_line.push_str(&format!(" \"{arg}\""));
        }
        command_line
    }

    pub(super) fn parse_reg_query_value(stdout: &str, value_name: &str) -> Option<String> {
        for line in stdout.lines() {
            let trimmed = line.trim();
            let Some(rest) = trimmed.strip_prefix(value_name) else {
                continue;
            };
            let rest = rest.trim_start();
            let Some(rest) = rest.strip_prefix("REG_SZ") else {
                continue;
            };
            let value = rest.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
        None
    }

    pub(super) fn split_leading_executable(command_line: &str) -> Option<(PathBuf, &str)> {
        let trimmed = command_line.trim();
        if let Some(rest) = trimmed.strip_prefix('"') {
            let close = rest.find('"')?;
            return Some((PathBuf::from(&rest[..close]), &rest[close + 1..]));
        }
        let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        if end == 0 {
            return None;
        }
        Some((PathBuf::from(&trimmed[..end]), &trimmed[end..]))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    use anyhow::{Context, Result};

    use super::{
        daemon_run_args, home_dir, inherited_path, plist_util, same_executable, RefreshOutcome,
        Registration,
    };
    use crate::config::Config;
    use crate::daemon::log_file_path;

    const LABEL: &str = "com.todex.agentd";

    fn plist_path() -> Result<PathBuf> {
        Ok(home_dir()?
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{LABEL}.plist")))
    }

    /// launchctl's persisted per-user overrides, keyed `gui/<uid>/<label>`.
    fn launchctl_target() -> String {
        format!("gui/{}/{LABEL}", unsafe { libc::getuid() })
    }

    pub fn status() -> Result<Registration> {
        let path = plist_path()?;
        Ok(Registration {
            enabled: path.is_file(),
            location: format!("LaunchAgent {}", path.display()),
            note: None,
        })
    }

    pub fn enable(config: &Config) -> Result<Registration> {
        let executable = crate::update::installed_executable()
            .context("failed to resolve current executable")?;
        let log = log_file_path(&config.data_dir);
        if let Some(directory) = log.parent() {
            fs::create_dir_all(directory).with_context(|| {
                format!("failed to create log directory {}", directory.display())
            })?;
        }
        let path = plist_path()?;
        let directory = path
            .parent()
            .context("LaunchAgents directory has no parent")?;
        fs::create_dir_all(directory).with_context(|| {
            format!(
                "failed to create LaunchAgents directory {}",
                directory.display()
            )
        })?;
        fs::write(
            &path,
            plist_util::plist_xml(
                &executable,
                &daemon_run_args(config),
                &log,
                inherited_path().as_deref(),
            ),
        )
        .with_context(|| format!("failed to write {}", path.display()))?;

        // A `launchctl disable` override survives a new plist; clear it so the
        // registration actually loads at the next login. Failure only means
        // the stale override stays, so report it instead of aborting.
        let cleared = Command::new("launchctl")
            .args(["enable", &launchctl_target()])
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        let mut registration = status()?;
        if !cleared {
            registration.note = Some(
                "could not clear a previous `launchctl disable` override; if autostart was \
                 disabled before, run `launchctl enable gui/$(id -u)/com.todex.agentd`"
                    .to_owned(),
            );
        }
        Ok(registration)
    }

    pub fn disable() -> Result<Registration> {
        // Persist the disabled state without booting out (and killing) a
        // daemon launchd may be running right now.
        let _ = Command::new("launchctl")
            .args(["disable", &launchctl_target()])
            .status();
        let path = plist_path()?;
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("failed to remove {}", path.display()))
            }
        }
        status()
    }

    pub fn refresh(config: &Config) -> Result<RefreshOutcome> {
        let path = plist_path()?;
        let location = format!("LaunchAgent {}", path.display());
        if !path.is_file() {
            return Ok(RefreshOutcome::NotEnabled { location });
        }
        let executable = crate::update::installed_executable()
            .context("failed to resolve current executable")?;
        let existing = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if let Some(registered) = plist_util::parse_executable(&existing) {
            if same_executable(&registered, &executable) {
                return Ok(RefreshOutcome::UpToDate { location });
            }
            if registered.exists() {
                return Ok(RefreshOutcome::DifferentExecutable {
                    location,
                    registered,
                });
            }
            if let Some(updated) = plist_util::replace_executable(&existing, &executable) {
                fs::write(&path, updated)
                    .with_context(|| format!("failed to write {}", path.display()))?;
                return Ok(RefreshOutcome::Updated {
                    location,
                    stopped_loop: false,
                    note: None,
                });
            }
        }
        let registration = enable(config)?;
        Ok(RefreshOutcome::Updated {
            location: registration.location,
            stopped_loop: false,
            note: registration.note,
        })
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    use anyhow::{bail, Context, Result};

    use super::{
        daemon_run_args, home_dir, inherited_path, same_executable, systemd_unit, RefreshOutcome,
        Registration,
    };
    use crate::config::Config;

    const UNIT_NAME: &str = "todex-agentd.service";

    fn unit_dir() -> Result<PathBuf> {
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .map_or_else(|| home_dir().map(|home| home.join(".config")), Ok)?;
        Ok(config_home.join("systemd").join("user"))
    }

    fn unit_path() -> Result<PathBuf> {
        Ok(unit_dir()?.join(UNIT_NAME))
    }

    /// `systemctl --user enable` records this symlink.
    fn enabled_link() -> Result<PathBuf> {
        Ok(unit_dir()?.join("default.target.wants").join(UNIT_NAME))
    }

    fn systemctl(args: &[&str]) -> Result<()> {
        let status = Command::new("systemctl")
            .args(args)
            .status()
            .context("systemctl not found; autostart needs systemd user services")?;
        if !status.success() {
            bail!("`systemctl {}` failed", args.join(" "));
        }
        Ok(())
    }

    fn active_state() -> Option<String> {
        let output = Command::new("systemctl")
            .args(["--user", "show", "-p", "ActiveState", "--value", UNIT_NAME])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// Stops a unit stuck in `activating` (auto-restart crash loop) and clears
    /// a `failed` state, while leaving a healthy `active` daemon untouched.
    fn clear_failing_unit_state() -> bool {
        match active_state().as_deref() {
            Some("activating") => {
                let _ = systemctl(&["--user", "stop", UNIT_NAME]);
                let _ = systemctl(&["--user", "reset-failed", UNIT_NAME]);
                true
            }
            Some("failed") => {
                let _ = systemctl(&["--user", "reset-failed", UNIT_NAME]);
                false
            }
            _ => false,
        }
    }

    pub fn status() -> Result<Registration> {
        Ok(Registration {
            enabled: enabled_link()?.exists(),
            location: format!("systemd user unit {}", unit_path()?.display()),
            note: None,
        })
    }

    pub fn enable(config: &Config) -> Result<Registration> {
        let executable = crate::update::installed_executable()
            .context("failed to resolve current executable")?;
        let path = unit_path()?;
        let directory = path
            .parent()
            .context("systemd user directory has no parent")?;
        fs::create_dir_all(directory).with_context(|| {
            format!(
                "failed to create systemd user directory {}",
                directory.display()
            )
        })?;
        fs::write(
            &path,
            systemd_unit::unit_text(
                &executable,
                &daemon_run_args(config),
                inherited_path().as_deref(),
            ),
        )
        .with_context(|| format!("failed to write {}", path.display()))?;

        systemctl(&["--user", "daemon-reload"])?;
        systemctl(&["--user", "enable", UNIT_NAME])?;
        clear_failing_unit_state();

        // User services normally run only while a session is open; lingering
        // starts the daemon at boot and keeps it across logins.
        let lingering = Command::new("loginctl")
            .args(["enable-linger"])
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        let mut registration = status()?;
        if !lingering {
            registration.note = Some(
                "loginctl enable-linger failed; the daemon will start at login, not at boot"
                    .to_owned(),
            );
        }
        Ok(registration)
    }

    pub fn disable() -> Result<Registration> {
        // `disable` (not `stop`): a running daemon stays up until `daemon stop`.
        if unit_path()?.exists() {
            let _ = systemctl(&["--user", "disable", UNIT_NAME]);
        }
        match fs::remove_file(unit_path()?) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("failed to remove systemd user unit"),
        }
        let _ = systemctl(&["--user", "daemon-reload"]);
        status()
    }

    pub fn refresh(config: &Config) -> Result<RefreshOutcome> {
        let path = unit_path()?;
        let location = format!("systemd user unit {}", path.display());
        if !enabled_link()?.exists() {
            return Ok(RefreshOutcome::NotEnabled { location });
        }
        let executable = crate::update::installed_executable()
            .context("failed to resolve current executable")?;
        let existing = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let fallback_args = daemon_run_args(config);
        let fallback_path = inherited_path();
        match systemd_unit::plan_migration(
            &existing,
            &executable,
            &fallback_args,
            fallback_path.as_deref(),
            |candidate| candidate.exists(),
            same_executable,
        ) {
            systemd_unit::MigrationPlan::DifferentExecutable(registered) => {
                Ok(RefreshOutcome::DifferentExecutable {
                    location,
                    registered,
                })
            }
            systemd_unit::MigrationPlan::UpToDate => Ok(RefreshOutcome::UpToDate { location }),
            systemd_unit::MigrationPlan::Rewrite(updated) => {
                fs::write(&path, updated)
                    .with_context(|| format!("failed to write {}", path.display()))?;
                systemctl(&["--user", "daemon-reload"]).with_context(|| {
                    format!(
                        "updated {}, but `systemctl --user daemon-reload` failed",
                        path.display()
                    )
                })?;
                let stopped_loop = clear_failing_unit_state();
                Ok(RefreshOutcome::Updated {
                    location,
                    stopped_loop,
                    note: None,
                })
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::process::Command;

    use anyhow::{bail, Context, Result};

    use super::{daemon_run_args, same_executable, windows_run_util, RefreshOutcome, Registration};
    use crate::config::Config;

    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "TodeXAgentd";

    fn location() -> String {
        format!("{RUN_KEY}\\{VALUE_NAME}")
    }

    fn query_value() -> Option<String> {
        let output = Command::new("reg")
            .args(["query", RUN_KEY, "/v", VALUE_NAME])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        windows_run_util::parse_reg_query_value(
            &String::from_utf8_lossy(&output.stdout),
            VALUE_NAME,
        )
    }

    fn write_value(command_line: &str) -> Result<()> {
        let reg = Command::new("reg")
            .args([
                "add",
                RUN_KEY,
                "/v",
                VALUE_NAME,
                "/t",
                "REG_SZ",
                "/d",
                command_line,
                "/f",
            ])
            .status()
            .context("failed to run `reg add`")?;
        if !reg.success() {
            bail!("`reg add` failed for {}", location());
        }
        Ok(())
    }

    pub fn status() -> Result<Registration> {
        let enabled = Command::new("reg")
            .args(["query", RUN_KEY, "/v", VALUE_NAME])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        Ok(Registration {
            enabled,
            location: location(),
            note: None,
        })
    }

    pub fn enable(config: &Config) -> Result<Registration> {
        let executable = crate::update::installed_executable()
            .context("failed to resolve current executable")?;
        let command_line =
            windows_run_util::format_command_line(&executable, &daemon_run_args(config));
        write_value(&command_line)?;
        status()
    }

    pub fn disable() -> Result<Registration> {
        let reg = Command::new("reg")
            .args(["delete", RUN_KEY, "/v", VALUE_NAME, "/f"])
            .status()
            .context("failed to run `reg delete`")?;
        if !reg.success() && status()?.enabled {
            bail!("`reg delete` failed for {}", location());
        }
        status()
    }

    pub fn refresh(config: &Config) -> Result<RefreshOutcome> {
        let location = location();
        let Some(existing) = query_value() else {
            return Ok(RefreshOutcome::NotEnabled { location });
        };
        let executable = crate::update::installed_executable()
            .context("failed to resolve current executable")?;
        if let Some((registered, remainder)) = windows_run_util::split_leading_executable(&existing)
        {
            if same_executable(&registered, &executable) {
                return Ok(RefreshOutcome::UpToDate { location });
            }
            if registered.exists() {
                return Ok(RefreshOutcome::DifferentExecutable {
                    location,
                    registered,
                });
            }
            let updated = format!("\"{}\"{remainder}", executable.to_string_lossy());
            write_value(&updated)?;
            return Ok(RefreshOutcome::Updated {
                location,
                stopped_loop: false,
                note: None,
            });
        }
        let registration = enable(config)?;
        Ok(RefreshOutcome::Updated {
            location: registration.location,
            stopped_loop: false,
            note: registration.note,
        })
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod platform {
    use anyhow::{bail, Result};

    use super::{RefreshOutcome, Registration};
    use crate::config::Config;

    pub fn status() -> Result<Registration> {
        bail!("login autostart is not supported on this platform")
    }

    pub fn enable(_config: &Config) -> Result<Registration> {
        bail!("login autostart is not supported on this platform")
    }

    pub fn disable() -> Result<Registration> {
        bail!("login autostart is not supported on this platform")
    }

    pub fn refresh(_config: &Config) -> Result<RefreshOutcome> {
        bail!("login autostart is not supported on this platform")
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{plist_util, systemd_unit, windows_run_util};

    #[test]
    fn plist_runs_daemon_run_at_login_and_replaces_dangling_executable() {
        let args = vec![
            "--host".to_owned(),
            "127.0.0.1".to_owned(),
            "--data-dir".to_owned(),
            "/Users/a&b/.todex-agent".to_owned(),
        ];
        let xml = plist_util::plist_xml(
            Path::new("/opt/todex agent/todex-agentd"),
            &args,
            Path::new("/data/logs/todex-agentd-daemon.log"),
            Some("/opt/bin:/usr/bin"),
        );
        assert!(xml.contains("<string>com.todex.agentd</string>"));
        assert!(xml.contains("<string>daemon-run</string>"));
        assert!(xml.contains("<string>/Users/a&amp;b/.todex-agent</string>"));
        assert!(xml.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(xml.contains("<string>/data/logs/todex-agentd-daemon.log</string>"));
        assert!(xml.contains("<string>/opt/bin:/usr/bin</string>"));

        assert_eq!(
            plist_util::parse_executable(&xml),
            Some(PathBuf::from("/opt/todex agent/todex-agentd"))
        );
        let updated = plist_util::replace_executable(&xml, Path::new("/new/a&b/todex-agentd"))
            .expect("replace executable");
        assert_eq!(
            plist_util::parse_executable(&updated),
            Some(PathBuf::from("/new/a&b/todex-agentd"))
        );
        assert!(updated.contains("<string>daemon-run</string>"));
        assert!(updated.contains("<string>/Users/a&amp;b/.todex-agent</string>"));
        assert!(updated.contains("<string>/opt/bin:/usr/bin</string>"));
    }

    #[test]
    fn unit_quotes_args_escapes_specifiers_and_bounds_restarts() {
        assert_eq!(systemd_unit::systemd_quote("/a b/c"), "\"/a b/c\"");
        assert_eq!(systemd_unit::systemd_quote("100%"), "\"100%%\"");
        assert_eq!(systemd_unit::systemd_quote("a\"b\\c"), "\"a\\\"b\\\\c\"");

        let unit = systemd_unit::unit_text(
            Path::new("/opt/todex agent/todex-agentd"),
            &["--data-dir".to_owned(), "/d $dir".to_owned()],
            Some("/bin"),
        );
        assert!(unit.contains("StartLimitIntervalSec=60\n"));
        assert!(unit.contains("StartLimitBurst=5\n"));
        assert!(unit.contains(
            "ExecStart=\"/opt/todex agent/todex-agentd\" \"daemon-run\" \"--data-dir\" \"/d $$dir\"\n"
        ));
        assert!(unit.contains("Environment=\"PATH=/bin\"\n"));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("RestartSec=3\n"));
        assert!(unit.contains("RestartPreventExitStatus=2\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
    }

    #[test]
    fn migrates_legacy_pre_2_4_unit_missing_daemon_run_and_dollar_escaping() {
        // Exact shape produced by v2.1.4..v2.3.6 (before commit 84d8733).
        let legacy = "\
[Unit]
Description=TodeX agent daemon

[Service]
Type=simple
Environment=\"PATH=/home/u/.nvm/bin:/home/u/.local/bin:/usr/bin\"
ExecStart=\"/home/u/.local/bin/todex-agentd\" \"--host\" \"0.0.0.0\" \"--port\" \"8443\" \"--data-dir\" \"/home/u/$data\" \"--workspace-root\" \"/srv/100%% work\"
Restart=on-failure
RestartSec=3
SyslogIdentifier=todex-agentd

[Install]
WantedBy=default.target
";
        let exe = Path::new("/home/u/.local/bin/todex-agentd");
        let fallback_args = vec!["--host".to_owned(), "127.0.0.1".to_owned()];
        let plan = systemd_unit::plan_migration(
            legacy,
            exe,
            &fallback_args,
            Some("/usr/bin"),
            |_| true,
            |a, b| a == b,
        );
        let systemd_unit::MigrationPlan::Rewrite(rewritten) = plan else {
            panic!("expected Rewrite, got {plan:?}");
        };
        assert!(rewritten.contains("StartLimitIntervalSec=60\n"));
        assert!(rewritten.contains("StartLimitBurst=5\n"));
        assert!(rewritten.contains("RestartPreventExitStatus=2\n"));
        // Preserves custom args and original PATH instead of overwriting with defaults.
        assert!(rewritten
            .contains("Environment=\"PATH=/home/u/.nvm/bin:/home/u/.local/bin:/usr/bin\"\n"));
        assert!(rewritten.contains(
            "ExecStart=\"/home/u/.local/bin/todex-agentd\" \"daemon-run\" \"--host\" \"0.0.0.0\" \"--port\" \"8443\" \"--data-dir\" \"/home/u/$$data\" \"--workspace-root\" \"/srv/100%% work\"\n"
        ));
        // Second pass is an idempotent no-op.
        let second = systemd_unit::plan_migration(
            &rewritten,
            exe,
            &fallback_args,
            Some("/usr/bin"),
            |_| true,
            |a, b| a == b,
        );
        assert_eq!(second, systemd_unit::MigrationPlan::UpToDate);
    }

    #[test]
    fn upgrades_v2_4_to_v2_5_6_unit_to_add_restart_limits_and_preserves_env() {
        let v256 = "\
[Unit]
Description=TodeX agent daemon

[Service]
Type=simple
Environment=\"PATH=/custom/bin:/usr/bin\"
Environment=\"HTTP_PROXY=http://127.0.0.1:7890\"
ExecStart=\"/home/u/.local/bin/todex-agentd\" \"daemon-run\" \"--host\" \"127.0.0.1\" \"--port\" \"7345\" \"--data-dir\" \"/home/u/.todex-agent\"
Restart=on-failure
RestartSec=3
SyslogIdentifier=todex-agentd

[Install]
WantedBy=default.target
";
        let exe = Path::new("/home/u/.local/bin/todex-agentd");
        let plan =
            systemd_unit::plan_migration(v256, exe, &[], Some("/usr/bin"), |_| true, |a, b| a == b);
        let systemd_unit::MigrationPlan::Rewrite(rewritten) = plan else {
            panic!("expected Rewrite, got {plan:?}");
        };
        assert!(rewritten.contains("StartLimitIntervalSec=60\n"));
        assert!(rewritten.contains("StartLimitBurst=5\n"));
        assert!(rewritten.contains("RestartPreventExitStatus=2\n"));
        assert!(rewritten.contains("Environment=\"PATH=/custom/bin:/usr/bin\"\n"));
        assert!(rewritten.contains("Environment=\"HTTP_PROXY=http://127.0.0.1:7890\"\n"));
        assert!(rewritten.contains(
            "ExecStart=\"/home/u/.local/bin/todex-agentd\" \"daemon-run\" \"--host\" \"127.0.0.1\" \"--port\" \"7345\" \"--data-dir\" \"/home/u/.todex-agent\"\n"
        ));
    }

    #[test]
    fn preserves_compliant_unit_with_user_customizations_and_skips_other_installs() {
        let customized = "\
[Unit]
Description=TodeX agent daemon
StartLimitIntervalSec=120
StartLimitBurst=3

[Service]
Type=simple
Environment=\"PATH=/usr/bin\"
ExecStart=\"/home/u/.local/bin/todex-agentd\" \"daemon-run\" \"--host\" \"127.0.0.1\" \"--port\" \"7345\"
Restart=on-failure
RestartSec=10
RestartPreventExitStatus=2
MemoryMax=2G

[Install]
WantedBy=default.target
";
        let exe = Path::new("/home/u/.local/bin/todex-agentd");
        assert_eq!(
            systemd_unit::plan_migration(customized, exe, &[], None, |_| true, |a, b| a == b),
            systemd_unit::MigrationPlan::UpToDate
        );

        // A different binary (e.g. cargo run or Desktop-managed build) never hijacks an existing install.
        let other = Path::new("/repo/target/debug/todex-agentd");
        assert_eq!(
            systemd_unit::plan_migration(customized, other, &[], None, |_| true, |a, b| a == b),
            systemd_unit::MigrationPlan::DifferentExecutable(exe.to_path_buf())
        );

        // If the registered executable no longer exists, refresh repairs the dangling path.
        let dangling =
            systemd_unit::plan_migration(customized, other, &[], None, |_| false, |a, b| a == b);
        let systemd_unit::MigrationPlan::Rewrite(rewritten) = dangling else {
            panic!("expected Rewrite for dangling executable, got {dangling:?}");
        };
        assert!(rewritten.contains(
            "ExecStart=\"/repo/target/debug/todex-agentd\" \"daemon-run\" \"--host\" \"127.0.0.1\" \"--port\" \"7345\"\n"
        ));
    }

    #[test]
    fn falls_back_to_config_args_when_legacy_flags_cannot_parse_and_leaves_hand_written_serve() {
        let bad_args = "\
[Unit]
Description=TodeX agent daemon

[Service]
Type=simple
ExecStart=\"/bin/todex-agentd\" \"--removed-legacy-flag\" \"1\"
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
";
        let fallback = vec![
            "--host".to_owned(),
            "127.0.0.1".to_owned(),
            "--port".to_owned(),
            "7345".to_owned(),
        ];
        let plan = systemd_unit::plan_migration(
            bad_args,
            Path::new("/bin/todex-agentd"),
            &fallback,
            Some("/usr/bin"),
            |_| true,
            |a, b| a == b,
        );
        let systemd_unit::MigrationPlan::Rewrite(rewritten) = plan else {
            panic!("expected Rewrite, got {plan:?}");
        };
        assert!(rewritten.contains(
            "ExecStart=\"/bin/todex-agentd\" \"daemon-run\" \"--host\" \"127.0.0.1\" \"--port\" \"7345\"\n"
        ));

        let custom_serve = "\
[Unit]
Description=Custom

[Service]
ExecStart=/bin/todex-agentd serve --host 127.0.0.1
Restart=on-failure
";
        assert_eq!(
            systemd_unit::plan_migration(
                custom_serve,
                Path::new("/bin/todex-agentd"),
                &fallback,
                None,
                |_| true,
                |a, b| a == b,
            ),
            systemd_unit::MigrationPlan::UpToDate
        );
    }

    #[test]
    fn windows_run_key_parsing_and_formatting() {
        let cmd = windows_run_util::format_command_line(
            Path::new(r"C:\Program Files\TodeX\todex-agentd.exe"),
            &["--host".to_owned(), "127.0.0.1".to_owned()],
        );
        assert_eq!(
            cmd,
            "\"C:\\Program Files\\TodeX\\todex-agentd.exe\" \"daemon-run\" \"--host\" \"127.0.0.1\""
        );
        let reg_out = format!(
            "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Run\r\n    TodeXAgentd    REG_SZ    {cmd}\r\n"
        );
        let parsed = windows_run_util::parse_reg_query_value(&reg_out, "TodeXAgentd")
            .expect("parse reg query");
        assert_eq!(parsed, cmd);
        let (exe, rest) =
            windows_run_util::split_leading_executable(&parsed).expect("split leading exe");
        assert_eq!(
            exe,
            PathBuf::from(r"C:\Program Files\TodeX\todex-agentd.exe")
        );
        assert_eq!(rest, " \"daemon-run\" \"--host\" \"127.0.0.1\"");
    }
}
