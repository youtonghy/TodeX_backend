//! Updates are installed only at launch, so no in-flight agent work is interrupted.
//! A running daemon checks periodically and restarts itself once Agents are idle.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const REPOSITORY: &str = "youtonghy/TodeX_backend";
const MAX_BINARY: usize = 256 * 1024 * 1024;
const RELAUNCHED_ENV: &str = "TODEX_UPDATE_RELAUNCHED";
/// Set by an idle daemon on the launch that replaces it. The replacement
/// inherits it, so it can tell that this version already failed to install.
const HANDOFF_ENV: &str = "TODEX_UPDATE_HANDOFF_VERSION";
/// Rollback copies are removed once they are older than this.
const BACKUP_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Ed25519 keys whose signature an update's `SHA256SUMS.sig` must carry
/// (SPKI PEM, as `openssl pkey -pubout` writes). Any one is enough, so a
/// new key ships here before releases switch to it (docs/RELEASING.md).
const RELEASE_SIGNING_KEYS: &[&str] = &[include_str!("../ci/release-signing.pub.pem")];
/// What a release signature covers: this, the tag, NUL, then `SHA256SUMS`
/// exactly as published. The tag keeps one release's checksums from being
/// passed off under another.
const RELEASE_SIGNATURE_DOMAIN: &[u8] = b"todex-release-v1\0";
/// DER prefix of an Ed25519 SubjectPublicKeyInfo; the 32 key bytes follow.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// Repository, version, and update state shown by `about` and the TUI
/// about panel.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct About {
    pub name: &'static str,
    pub repository: &'static str,
    pub repository_url: String,
    pub current_version: &'static str,
    /// Whether this build can install updates at all (release build on a
    /// supported platform).
    pub update_enabled: bool,
    /// Whether automatic checks run at launch and in a running daemon.
    pub auto_update_enabled: bool,
    pub latest_version: Option<String>,
    pub update_available: bool,
    /// Why the latest-release lookup failed; absent before a check runs and
    /// when it succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    enabled: bool,
    current_version: &'static str,
    latest_version: Option<String>,
    update_available: bool,
    installed: bool,
    #[serde(skip)]
    backup: Option<PathBuf>,
    #[serde(skip)]
    executable: Option<PathBuf>,
}

impl UpdateStatus {
    /// Path to the newly installed executable when this run replaced it.
    pub fn installed_executable_path(&self) -> Option<&Path> {
        self.installed
            .then_some(self.executable.as_deref())
            .flatten()
    }
}

fn stable_version(value: &str) -> Option<[u64; 3]> {
    let parts: Vec<_> = value.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut version = [0; 3];
    for (index, part) in parts.into_iter().enumerate() {
        if part.is_empty()
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        version[index] = part.parse().ok()?;
    }
    Some(version)
}

/// The release asset label for this build; matches the release workflow matrix.
fn platform() -> Option<&'static str> {
    platform_for(
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "gnu"),
    )
}

fn platform_for(os: &str, arch: &str, gnu: bool) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") if gnu => Some("linux-x64-gnu"),
        ("linux", "aarch64") if gnu => Some("linux-arm64-gnu"),
        ("macos", "aarch64") => Some("macos-arm64"),
        ("windows", "x86_64") => Some("windows-x64"),
        ("windows", "aarch64") => Some("windows-arm64"),
        _ => None,
    }
}

fn eligible_version(version: &str) -> bool {
    stable_version(version).is_some_and(|value| value != [0, 0, 0])
}

pub fn enabled() -> bool {
    option_env!("TODEX_RELEASE_BUILD") == Some("1")
        && eligible_version(crate::version::APP_VERSION)
        && platform().is_some()
}

/// Automatic updates at launch and in a running daemon; `update` stays manual.
/// Off with `TODEX_AUTO_UPDATE=0` or `[update] auto_update = false`, and in a
/// container deployment whatever either says: the image is the update unit
/// there.
pub fn auto_update_enabled() -> bool {
    enabled()
        && std::env::var("TODEX_AUTO_UPDATE").as_deref() != Ok("0")
        && crate::config::auto_update_configured()
        && !crate::config::container_deployment()
}

/// Message for an install refused because the container image owns the binary.
pub const MANAGED_BY_IMAGE_MESSAGE: &str = "todex-agentd is managed by the container image; \
     nothing was changed. Update the image instead (for example `todexc upgrade`, or pull \
     the new image and recreate the container).";

fn asset_url<'a>(release: &'a Release, name: &str) -> Result<&'a str> {
    let expected = format!(
        "https://github.com/{REPOSITORY}/releases/download/{}/{name}",
        release.tag_name
    );
    let mut matches = release.assets.iter().filter(|asset| asset.name == name);
    let asset = matches
        .next()
        .context("release is missing required update asset")?;
    if matches.next().is_some() || asset.browser_download_url != expected {
        bail!("release asset URL or identity is invalid");
    }
    Ok(&asset.browser_download_url)
}

async fn download(client: &reqwest::Client, url: &str, limit: usize) -> Result<Vec<u8>> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    if response
        .content_length()
        .is_some_and(|size| size > limit as u64)
    {
        bail!("update response exceeds size limit");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > limit {
            bail!("update response exceeds size limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn release_signing_key(pem: &str) -> Result<ed25519_dalek::VerifyingKey> {
    use base64::Engine as _;
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .context("release signing key is not base64")?;
    let key = der
        .strip_prefix(ED25519_SPKI_PREFIX.as_slice())
        .and_then(|key| <[u8; 32]>::try_from(key).ok())
        .context("release signing key is not an Ed25519 public key")?;
    ed25519_dalek::VerifyingKey::from_bytes(&key).context("release signing key is invalid")
}

/// Checks that one of `keys` signed `manifest` (`SHA256SUMS`) for `tag`.
fn verify_release_signature(
    tag: &str,
    manifest: &[u8],
    signature: &[u8],
    keys: &[&str],
) -> Result<()> {
    let signature = ed25519_dalek::Signature::from_slice(signature)
        .context("release signature is malformed")?;
    let message = [RELEASE_SIGNATURE_DOMAIN, tag.as_bytes(), b"\0", manifest].concat();
    for key in keys {
        if release_signing_key(key)?
            .verify_strict(&message, &signature)
            .is_ok()
        {
            return Ok(());
        }
    }
    bail!("release signature does not verify; refusing to install this update")
}

/// `verify-release`: whether `signature` (a downloaded `SHA256SUMS.sig`)
/// signs `manifest` for `tag` under this binary's release keys. Returns the
/// exit code: 0 verified, 3 not signed by a release key, 1 unreadable
/// (2 is clap's usage error).
pub fn verify_release_files(tag: &str, manifest: &Path, signature: &Path) -> i32 {
    let read =
        |path: &Path| fs::read(path).with_context(|| format!("cannot read {}", path.display()));
    let (manifest, signature) = match (read(manifest), read(signature)) {
        (Ok(manifest), Ok(signature)) => (manifest, signature),
        (Err(error), _) | (_, Err(error)) => {
            eprintln!("verify-release: {error:#}");
            return 1;
        }
    };
    match verify_release_signature(tag, &manifest, &signature, RELEASE_SIGNING_KEYS) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("verify-release: {error:#}");
            3
        }
    }
}

fn verify_checksum(manifest: &str, name: &str, bytes: &[u8]) -> Result<()> {
    let hashes: Vec<_> = manifest
        .lines()
        .filter_map(|line| {
            let (hash, file) = line.split_once(char::is_whitespace)?;
            (file.trim().trim_start_matches('*') == name).then_some(hash)
        })
        .collect();
    let actual = format!("{:x}", Sha256::digest(bytes));
    if hashes.len() != 1 || hashes[0] != actual {
        bail!("update SHA-256 checksum mismatch or missing checksum");
    }
    Ok(())
}

struct UpdateLock(PathBuf);
impl Drop for UpdateLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn install(
    executable: &Path,
    bytes: &[u8],
    expected_version: Option<&str>,
) -> Result<PathBuf> {
    let lock_path = executable.with_extension("update-lock");
    fs::create_dir(&lock_path)
        .context("cannot acquire update lock (another update may be running)")?;
    let _lock = UpdateLock(lock_path.clone());
    let staged = lock_path.join(if cfg!(windows) { "new.exe" } else { "new" });
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::set_permissions(&staged, fs::metadata(executable)?.permissions())?;
    if let Some(version) = expected_version {
        let output = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::process::Command::new(&staged)
                .arg("--version")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .context("downloaded executable validation timed out")??;
        if !output.status.success()
            || String::from_utf8_lossy(&output.stdout).trim() != format!("todex-agentd {version}")
        {
            bail!("downloaded executable version validation failed");
        }
    }
    // Same `previous-<UTC timestamp>-<id>` form as install.sh, so pruning can
    // date the copy by name; hard links and renames keep the old mtime.
    let backup = executable.with_extension(format!(
        "previous-{}-{}",
        jiff::Timestamp::now().strftime("%Y%m%d%H%M%S"),
        uuid::Uuid::new_v4()
    ));
    #[cfg(unix)]
    {
        // Preserve the old inode, then atomically replace the installed name.
        // A crash cannot leave the installed path missing on Unix.
        fs::hard_link(executable, &backup).context("cannot back up installed executable")?;
        if let Err(error) = fs::rename(&staged, executable) {
            let _ = fs::remove_file(&backup);
            return Err(error).context("cannot install new executable; original unchanged");
        }
    }
    #[cfg(not(unix))]
    {
        // Windows permits renaming the running image, but not overwriting it.
        fs::rename(executable, &backup).context("cannot back up installed executable")?;
        if let Err(error) = fs::rename(&staged, executable) {
            fs::rename(&backup, executable).context("update failed and backup restore failed")?;
            return Err(error).context("cannot install new executable; original restored");
        }
    }
    Ok(backup)
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("todex-agentd/{}", crate::version::APP_VERSION))
        .https_only(true)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(Into::into)
}

/// The newest published stable release and its `v`-stripped version tag.
async fn latest_release(client: &reqwest::Client) -> Result<(Release, String)> {
    let metadata = tokio::time::timeout(
        Duration::from_secs(10),
        download(
            client,
            &format!("https://api.github.com/repos/{REPOSITORY}/releases/latest"),
            2 * 1024 * 1024,
        ),
    )
    .await
    .context("release check timed out")??;
    let release: Release = serde_json::from_slice(&metadata)?;
    let version = release
        .tag_name
        .strip_prefix('v')
        .context("release tag must start with v")?
        .to_owned();
    stable_version(&version).context("release is not a stable version")?;
    if release.draft || release.prerelease {
        bail!("release is not published and stable");
    }
    Ok((release, version))
}

/// About fields that are known without contacting GitHub.
pub fn about_static() -> About {
    About {
        name: "todex-agentd",
        repository: REPOSITORY,
        repository_url: format!("https://github.com/{REPOSITORY}"),
        current_version: crate::version::APP_VERSION,
        update_enabled: enabled(),
        auto_update_enabled: auto_update_enabled(),
        latest_version: None,
        update_available: false,
        check_error: None,
    }
}

/// `about_static` plus the latest published release. Lookup failures are
/// recorded in `check_error` so the rest of the snapshot stays usable.
pub async fn about() -> About {
    let mut about = about_static();
    let check = async {
        let client = http_client()?;
        latest_release(&client).await.map(|(_, version)| version)
    }
    .await;
    match check {
        Ok(version) => {
            about.update_available = about.update_enabled
                && stable_version(&version)
                    .zip(stable_version(about.current_version))
                    .is_some_and(|(latest, current)| latest > current);
            about.latest_version = Some(version);
        }
        Err(error) => about.check_error = Some(format!("{error:#}")),
    }
    about
}

/// The installed executable path. After an in-place update Linux reports the
/// running binary as `<path> (deleted)`, while the path holds the new binary.
pub fn installed_executable() -> std::io::Result<PathBuf> {
    let path = std::env::current_exe()?;
    Ok(strip_deleted_suffix(&path).unwrap_or(path))
}

fn strip_deleted_suffix(path: &Path) -> Option<PathBuf> {
    path.to_str()
        .and_then(|raw| raw.strip_suffix(" (deleted)"))
        .map(PathBuf::from)
}

pub async fn run(check_only: bool) -> Result<UpdateStatus> {
    let mut status = UpdateStatus {
        enabled: enabled(),
        current_version: crate::version::APP_VERSION,
        latest_version: None,
        update_available: false,
        installed: false,
        backup: None,
        executable: None,
    };
    if !status.enabled {
        return Ok(status);
    }
    let client = http_client()?;
    let (release, version) = latest_release(&client).await?;
    let latest = stable_version(&version).unwrap();
    status.latest_version = Some(version.clone());
    status.update_available = latest > stable_version(status.current_version).unwrap();
    if !status.update_available || check_only {
        return Ok(status);
    }
    let name = format!(
        "todex-agentd-v{version}-{}{}",
        platform().unwrap(),
        if cfg!(windows) { ".exe" } else { ".bin" }
    );
    let url = asset_url(&release, &name)?;
    let checksums_url = asset_url(&release, "SHA256SUMS")?;
    let manifest = download(&client, checksums_url, 1024 * 1024).await?;
    // Before the binary is fetched: the checksums are trusted only once
    // signed by a release key, not merely for coming from the release.
    let signature_url = asset_url(&release, "SHA256SUMS.sig")?;
    let signature = download(&client, signature_url, 1024).await?;
    verify_release_signature(
        &release.tag_name,
        &manifest,
        &signature,
        RELEASE_SIGNING_KEYS,
    )?;
    let bytes = download(&client, url, MAX_BINARY).await?;
    verify_checksum(std::str::from_utf8(&manifest)?, &name, &bytes)?;
    let executable = installed_executable()?;
    let backup = install(&executable, &bytes, Some(&version)).await?;
    eprintln!(
        "Installed backend {version}; previous executable: {}",
        backup.display()
    );
    status.executable = Some(executable);
    status.backup = Some(backup);
    status.installed = true;
    Ok(status)
}

/// Manual install of the latest release, as `update` does; the caller stops
/// the daemon first. Returns the installed version, or `None` when already
/// current.
pub async fn install_latest() -> Result<Option<String>> {
    if crate::config::container_deployment() {
        anyhow::bail!(MANAGED_BY_IMAGE_MESSAGE);
    }
    let status = run(false).await?;
    Ok(status.latest_version.filter(|_| status.installed))
}

fn restore_backup(backup: &Path, executable: &Path) -> Result<()> {
    fs::remove_file(executable).context("cannot remove failed update")?;
    fs::rename(backup, executable).context("cannot restore previous executable")
}

/// When the backup was made: from the timestamp in its name, or for the
/// older `previous-<uuid>` form, its modification time. `None` for files this
/// updater did not name, which are never removed.
fn backup_created_at(suffix: &str, modified: Option<SystemTime>) -> Option<SystemTime> {
    if let Some((stamp, id)) = suffix.split_once('-') {
        if stamp.len() == 14 && !id.is_empty() && stamp.bytes().all(|c| c.is_ascii_digit()) {
            let time = jiff::civil::DateTime::strptime("%Y%m%d%H%M%S", stamp).ok()?;
            return jiff::tz::Offset::UTC
                .to_timestamp(time)
                .ok()
                .map(SystemTime::from);
        }
    }
    uuid::Uuid::parse_str(suffix).ok().and(modified)
}

fn prune_backups_in(executable: &Path, now: SystemTime) -> Result<usize> {
    let stem = executable
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("executable name is not valid UTF-8")?;
    let prefix = format!("{stem}.previous-");
    let directory = executable
        .parent()
        .context("executable has no parent directory")?;
    let mut removed = 0;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        // Symlinks and directories are never rollback copies.
        let metadata = match entry.metadata() {
            Ok(metadata) if metadata.is_file() && path != executable => metadata,
            Ok(_) => continue,
            Err(error) => {
                eprintln!("Cannot inspect backend backup {}: {error}", path.display());
                continue;
            }
        };
        let Some(created) = backup_created_at(suffix, metadata.modified().ok()) else {
            continue;
        };
        if now
            .duration_since(created)
            .is_ok_and(|age| age > BACKUP_RETENTION)
        {
            match fs::remove_file(&path) {
                Ok(()) => {
                    eprintln!(
                        "Removed backend backup older than 30 days: {}",
                        path.display()
                    );
                    removed += 1;
                }
                Err(error) => {
                    eprintln!(
                        "Cannot remove old backend backup {}: {error}",
                        path.display()
                    )
                }
            }
        }
    }
    Ok(removed)
}

/// Removes rollback copies beside the executable once they exceed the
/// retention period. Failures are reported and retried at the next pass.
pub fn prune_backups() {
    if !enabled() {
        return;
    }
    let result = installed_executable()
        .context("cannot resolve the current executable")
        .and_then(|executable| prune_backups_in(&executable, SystemTime::now()));
    if let Err(error) = result {
        eprintln!("Old backend backups were not pruned: {error:#}");
    }
}

/// Periodic check from a running daemon: the release to restart into, or
/// `None` when there is nothing new to install.
pub async fn check_for_daemon() -> Option<String> {
    prune_backups();
    if !auto_update_enabled() {
        return None;
    }
    let status = match run(true).await {
        Ok(status) => status,
        Err(error) => {
            eprintln!("Backend update check failed; retrying later: {error:#}");
            return None;
        }
    };
    let latest = status.latest_version.filter(|_| status.update_available)?;
    if std::env::var(HANDOFF_ENV).as_deref() == Ok(latest.as_str()) {
        // The restart meant to install this version came back unchanged
        // (see its startup log); restarting again would fail the same way.
        eprintln!(
            "Backend {latest} did not install on the last restart; staying on {} until a newer release or a manual restart",
            status.current_version
        );
        return None;
    }
    Some(latest)
}

/// Marks `command` as the fresh launch that replaces an idle daemon, so its
/// startup update runs even if this daemon was itself a relaunch.
pub fn prepare_handoff(command: &mut std::process::Command, version: &str) {
    command.env_remove(RELAUNCHED_ENV).env(HANDOFF_ENV, version);
}

/// Called only at an explicit service launch, never from a running server.
pub async fn before_start() -> Result<()> {
    prune_backups();
    if !auto_update_enabled() || std::env::var_os(RELAUNCHED_ENV).is_some() {
        return Ok(());
    }
    match run(false).await {
        Ok(status) if status.installed => {
            let mut command = std::process::Command::new(status.executable.as_deref().unwrap());
            command
                .args(std::env::args_os().skip(1))
                .env(RELAUNCHED_ENV, "1");
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                let error = command.exec();
                restore_backup(
                    status.backup.as_deref().unwrap(),
                    status.executable.as_deref().unwrap(),
                )?;
                eprintln!("Updated executable could not start; original restored: {error}");
            }
            #[cfg(not(unix))]
            {
                match command.status() {
                    Ok(exit) => std::process::exit(exit.code().unwrap_or(1)),
                    Err(error) => {
                        restore_backup(
                            status.backup.as_deref().unwrap(),
                            status.executable.as_deref().unwrap(),
                        )?;
                        eprintln!("Updated executable could not start; original restored: {error}");
                    }
                }
            }
        }
        Ok(_) => {}
        Err(error) => eprintln!("Backend update skipped; continuing current version: {error:#}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_stable_numeric_versions_are_eligible() {
        for invalid in [
            "DEV0.0.0",
            "v1.2.3",
            "1.2.3-beta.1",
            "1.2.3+build",
            "01.2.3",
            "1.2",
            "1.2.3.4",
            "1.2.-3",
            "1.2.999999999999999999999999",
        ] {
            assert!(stable_version(invalid).is_none(), "{invalid}");
        }
        assert!(stable_version("1.10.0") > stable_version("1.9.9"));
        assert!(!eligible_version("0.0.0"));
        assert!(!eligible_version("DEV0.0.0"));
        assert!(eligible_version("0.0.1"));
    }

    #[test]
    fn platform_labels_match_release_assets() {
        for (os, arch, label) in [
            ("linux", "x86_64", "linux-x64-gnu"),
            ("linux", "aarch64", "linux-arm64-gnu"),
            ("macos", "aarch64", "macos-arm64"),
            ("windows", "x86_64", "windows-x64"),
            ("windows", "aarch64", "windows-arm64"),
        ] {
            assert_eq!(platform_for(os, arch, true), Some(label), "{os}/{arch}");
        }
        assert!(platform_for("linux", "x86_64", false).is_none());
        assert!(platform_for("linux", "aarch64", false).is_none());
        assert!(platform_for("macos", "x86_64", false).is_none());
        assert!(platform_for("freebsd", "x86_64", false).is_none());
    }

    #[test]
    fn replaced_executable_resolves_to_installed_path() {
        assert_eq!(
            strip_deleted_suffix(Path::new("/opt/todex-agentd (deleted)")),
            Some(PathBuf::from("/opt/todex-agentd"))
        );
        assert_eq!(strip_deleted_suffix(Path::new("/opt/todex-agentd")), None);
    }

    #[test]
    fn about_static_reports_repository_version_and_flags() {
        let about = about_static();
        assert_eq!(about.name, "todex-agentd");
        assert_eq!(about.repository, REPOSITORY);
        assert_eq!(
            about.repository_url,
            format!("https://github.com/{REPOSITORY}")
        );
        assert_eq!(about.current_version, crate::version::APP_VERSION);
        assert_eq!(about.update_enabled, enabled());
        assert_eq!(about.auto_update_enabled, auto_update_enabled());
        assert!(about.latest_version.is_none());
        assert!(!about.update_available);
        assert!(about.check_error.is_none());
    }

    /// Signed with a throwaway key by `openssl pkeyutl -sign -rawin`, as the
    /// release workflow signs: the formats must agree.
    const OPENSSL_TEST_KEY: &str = "-----BEGIN PUBLIC KEY-----
MCowBQYDK2VwAyEAsbGbf0A8YCNCbJ+lEI7FeayIGzTxCU/OPwBsaAx1GS4=
-----END PUBLIC KEY-----
";
    const OPENSSL_TEST_MANIFEST: &[u8] = b"abc  todex-agentd-v9.9.9-linux-x64.bin\n";
    const OPENSSL_TEST_SIGNATURE: &str =
        "4SRLsnVHZxYTNojV198uqeFn4WpPsHoU80dxwxE6LKW5MKIw/iBpfpkP2rgd0pQEIA3sVu/ymr6zb+xiZrykCg==";

    #[test]
    fn releases_must_be_signed_by_a_release_key_for_their_tag() {
        use base64::Engine as _;
        let signature = base64::engine::general_purpose::STANDARD
            .decode(OPENSSL_TEST_SIGNATURE)
            .unwrap();
        let keys = [OPENSSL_TEST_KEY];
        assert!(
            verify_release_signature("v9.9.9", OPENSSL_TEST_MANIFEST, &signature, &keys).is_ok()
        );
        // Another release's tag, edited checksums, a corrupt or missing
        // signature, or only an unrelated key: all refused.
        assert!(
            verify_release_signature("v9.9.8", OPENSSL_TEST_MANIFEST, &signature, &keys).is_err()
        );
        assert!(verify_release_signature("v9.9.9", b"abd", &signature, &keys).is_err());
        let mut flipped = signature.clone();
        flipped[0] ^= 1;
        assert!(
            verify_release_signature("v9.9.9", OPENSSL_TEST_MANIFEST, &flipped, &keys).is_err()
        );
        assert!(verify_release_signature("v9.9.9", OPENSSL_TEST_MANIFEST, &[], &keys).is_err());
        assert!(verify_release_signature(
            "v9.9.9",
            OPENSSL_TEST_MANIFEST,
            &signature,
            RELEASE_SIGNING_KEYS
        )
        .is_err());
        // Any listed key may sign (rotation).
        assert!(verify_release_signature(
            "v9.9.9",
            OPENSSL_TEST_MANIFEST,
            &signature,
            &[RELEASE_SIGNING_KEYS[0], OPENSSL_TEST_KEY]
        )
        .is_ok());
    }

    #[test]
    fn verify_release_files_reports_its_verdict_as_an_exit_code() {
        let directory = std::env::temp_dir().join(format!("todex-verify-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let manifest = directory.join("SHA256SUMS");
        let signature = directory.join("SHA256SUMS.sig");
        fs::write(&manifest, OPENSSL_TEST_MANIFEST).unwrap();
        fs::write(&signature, [0_u8; 64]).unwrap();
        // Not signed by a shipped release key.
        assert_eq!(verify_release_files("v9.9.9", &manifest, &signature), 3);
        assert_eq!(
            verify_release_files("v9.9.9", &manifest, &directory.join("missing")),
            1
        );
        let _ = fs::remove_dir_all(directory);
    }

    /// `install.sh` verifies with its own copy of the release key; it must be
    /// the one the daemon ships.
    #[test]
    fn install_sh_carries_the_shipped_release_key() {
        let script = include_str!("../install.sh");
        for key in RELEASE_SIGNING_KEYS {
            for line in key.lines().filter(|line| !line.trim().is_empty()) {
                assert!(script.contains(line.trim()), "install.sh lacks {line}");
            }
        }
    }

    #[test]
    fn the_shipped_release_keys_parse() {
        assert!(!RELEASE_SIGNING_KEYS.is_empty());
        for key in RELEASE_SIGNING_KEYS {
            release_signing_key(key).unwrap();
        }
    }

    #[test]
    fn checksum_rejects_missing_duplicate_and_corrupt_assets() {
        let manifest = format!("{:x}  binary\n", Sha256::digest(b"good"));
        assert!(verify_checksum(&manifest, "binary", b"good").is_ok());
        assert!(verify_checksum(&manifest, "binary", b"bad").is_err());
        assert!(verify_checksum(&manifest, "other", b"good").is_err());
        assert!(verify_checksum(&manifest.repeat(2), "binary", b"good").is_err());
    }

    #[test]
    fn asset_origin_and_name_must_match_release() {
        let mut release = Release {
            tag_name: "v1.2.3".into(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: "binary".into(),
                browser_download_url: format!(
                    "https://github.com/{REPOSITORY}/releases/download/v1.2.3/binary"
                ),
            }],
        };
        assert!(asset_url(&release, "binary").is_ok());
        release.assets[0].browser_download_url = "https://evil.example/binary".into();
        assert!(asset_url(&release, "binary").is_err());
    }

    #[test]
    fn backup_age_comes_from_its_name_or_legacy_mtime() {
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let stamped = SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_000);
        // Built-in updater and install.sh (`<timestamp>-<pid>`) names.
        let id = uuid::Uuid::new_v4();
        assert_eq!(
            backup_created_at(&format!("20260920T{id}"), Some(mtime)),
            None
        );
        assert_eq!(
            backup_created_at(&format!("20260921141320-{id}"), Some(mtime)),
            Some(stamped)
        );
        assert_eq!(
            backup_created_at("20260921141320-4242", None),
            Some(stamped)
        );
        // Earlier builds named copies `previous-<uuid>` only.
        assert_eq!(backup_created_at(&id.to_string(), Some(mtime)), Some(mtime));
        assert_eq!(backup_created_at("manual-copy", Some(mtime)), None);
        assert_eq!(backup_created_at("20269999999999-1", Some(mtime)), None);
    }

    #[test]
    fn pruning_removes_only_expired_rollback_copies() {
        let dir = std::env::temp_dir().join(format!("todex-prune-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let exe = dir.join("todex-agentd.exe");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_000);
        let legacy_expired = dir.join(format!("todex-agentd.previous-{}", uuid::Uuid::new_v4()));
        let kept = [
            exe.clone(),
            dir.join("todex-agentd.previous-20260901000000-1"),
            dir.join("todex-agentd.previous-notes"),
            dir.join("other.previous-20200101000000-1"),
        ];
        let expired = [
            dir.join("todex-agentd.previous-20260801000000-1"),
            legacy_expired.clone(),
        ];
        for path in kept.iter().chain(&expired) {
            fs::write(path, b"binary").unwrap();
        }
        fs::create_dir(dir.join("todex-agentd.previous-20200101000000-dir")).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&legacy_expired)
            .unwrap()
            .set_modified(now - BACKUP_RETENTION - Duration::from_secs(1))
            .unwrap();

        assert_eq!(prune_backups_in(&exe, now).unwrap(), 2);
        assert!(kept.iter().all(|path| path.exists()));
        assert!(expired.iter().all(|path| !path.exists()));
        assert!(dir
            .join("todex-agentd.previous-20200101000000-dir")
            .is_dir());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn installation_preserves_backup_and_refuses_concurrent_update() {
        let dir = std::env::temp_dir().join(format!("todex-update-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let exe = dir.join("agent");
        fs::write(&exe, b"old").unwrap();
        let backup = install(&exe, b"new", None).await.unwrap();
        let suffix = backup.file_name().unwrap().to_str().unwrap();
        assert!(backup_created_at(suffix.strip_prefix("agent.previous-").unwrap(), None).is_some());
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(fs::read(backup).unwrap(), b"old");
        assert!(install(&exe, b"not an executable", Some("1.2.3"))
            .await
            .is_err());
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        fs::create_dir(exe.with_extension("update-lock")).unwrap();
        assert!(install(&exe, b"bad", None).await.is_err());
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        fs::remove_dir_all(dir).unwrap();
    }
}
