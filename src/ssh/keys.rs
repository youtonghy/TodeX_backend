//! SSH key inventory, import and generation in the backend user's `~/.ssh`.
//!
//! Imports are validated by the system `ssh-keygen`, so a key is accepted
//! exactly when the `ssh` TodeX connects with can load it; a passphrase
//! reaches it through the askpass helper, never argv or the environment.
//! Listing and generation use the RustCrypto `ssh-key` crate in-process; keys
//! it cannot read (legacy PEM, or layouts only OpenSSH tolerates) are listed
//! with whatever their `.pub` provides. Responses carry public material only.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    Engine as _,
};
use rand_core::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ssh_key::{public::KeyData, Algorithm, EcdsaCurve, HashAlg, LineEnding, PrivateKey, PublicKey};
use uuid::Uuid;
use zeroize::Zeroize;

use super::{SshService, ASKPASS_DIR};
use crate::{
    error::AppError,
    external_command::{self, prepare_captured, CommandLimits, ExternalCommandError},
    remote_fs::askpass::{self, AskpassSecret},
    secure_fs,
};

/// Key files are a few KiB at most; anything larger is not a key.
const MAX_KEY_FILE_BYTES: u64 = 64 * 1024;
const MAX_NAME_LEN: usize = 64;
const MAX_COMMENT_LEN: usize = 256;
const MAX_PASSPHRASE_LEN: usize = 1024;
const AGENT_LIMITS: CommandLimits = CommandLimits {
    timeout: Duration::from_secs(5),
    output_limit: 256 * 1024,
};
/// Generous: bcrypt-pbkdf with many rounds takes seconds on slow machines.
const KEYGEN_LIMITS: CommandLimits = CommandLimits {
    timeout: Duration::from_secs(30),
    output_limit: 64 * 1024,
};
const QUERY_LIMITS: CommandLimits = CommandLimits {
    timeout: Duration::from_secs(5),
    output_limit: 64 * 1024,
};
/// Files OpenSSH gives a meaning other than "key"; never listed or created.
const RESERVED_PREFIXES: &[&str] = &["config", "known_hosts", "authorized_keys", "environment"];

const OPENSSH_HEADER: &str = "-----BEGIN OPENSSH PRIVATE KEY-----";
const OPENSSH_FOOTER: &str = "-----END OPENSSH PRIVATE KEY-----";
const OPENSSH_KEY_MAGIC: &[u8] = b"openssh-key-v1\0";
const PQ_KEY_OPENSSH_ALG: &str = "ssh-mldsa44-ed25519";
const PQ_KEY_KIND_NAME: &str = "mldsa44-ed25519";
const CLASSIC_KEY_KINDS: &[&str] = &["ed25519", "rsa", "ecdsa"];
/// Legacy PEM private keys: PKCS#1 RSA/DSA, SEC1 EC, PKCS#8 (plain/encrypted).
const PEM_HEADERS: &[(&str, &str)] = &[
    ("-----BEGIN RSA PRIVATE KEY-----", "ssh-rsa"),
    ("-----BEGIN DSA PRIVATE KEY-----", "ssh-dss"),
    ("-----BEGIN EC PRIVATE KEY-----", "ecdsa"),
    ("-----BEGIN PRIVATE KEY-----", "unknown"),
    ("-----BEGIN ENCRYPTED PRIVATE KEY-----", "unknown"),
];

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SshKeyView {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_key_path: Option<String>,
    pub algorithm: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bits: Option<u32>,
    /// Absent only for legacy PEM keys without a `.pub`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<bool>,
    pub loaded_in_agent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    pub used_by: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SshKeyList {
    pub ssh_directory: String,
    pub agent_available: bool,
    pub supported_algorithms: Vec<String>,
    pub keys: Vec<SshKeyView>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct KeyImportRequest {
    pub name: String,
    pub private_key: String,
    #[serde(default)]
    pub public_key: Option<String>,
    #[serde(default)]
    pub passphrase: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum KeyKind {
    #[default]
    Ed25519,
    Rsa,
    Ecdsa,
    #[serde(rename = "mldsa44-ed25519")]
    Mldsa44Ed25519,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct KeyGenerateRequest {
    pub name: String,
    #[serde(default)]
    pub algorithm: KeyKind,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub passphrase: Option<String>,
}

// Secrets are wiped on drop and redacted from `Debug`, so request structs can
// never leak key material or passphrases into logs.
impl Drop for KeyImportRequest {
    fn drop(&mut self) {
        self.private_key.zeroize();
        self.passphrase.zeroize();
    }
}

impl Drop for KeyGenerateRequest {
    fn drop(&mut self) {
        self.passphrase.zeroize();
    }
}

impl fmt::Debug for KeyImportRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyImportRequest")
            .field("name", &self.name)
            .field("public_key", &self.public_key)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for KeyGenerateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyGenerateRequest")
            .field("name", &self.name)
            .field("algorithm", &self.algorithm)
            .field("comment", &self.comment)
            .finish_non_exhaustive()
    }
}

impl SshService {
    fn ssh_dir(&self) -> Result<PathBuf, AppError> {
        self.inner
            .home
            .as_ref()
            .map(|home| home.join(".ssh"))
            .ok_or_else(|| AppError::Unsupported("home directory is unknown".to_owned()))
    }

    pub async fn list_keys(&self) -> Result<SshKeyList, AppError> {
        let dir = self.ssh_dir()?;
        let scan_dir = dir.clone();
        let scan = async {
            tokio::task::spawn_blocking(move || scan_keys(&scan_dir))
                .await
                .map_err(|error| AppError::Anyhow(error.into()))?
                .map_err(AppError::from)
        };
        let (scanned, agent, hosts, supported_algorithms) = tokio::join!(
            scan,
            self.agent_fingerprints(),
            self.list_hosts(),
            self.supported_key_algorithms()
        );
        let mut keys = scanned?;
        let identity_users = match hosts {
            Ok(hosts) => {
                let home = self.inner.home.clone().unwrap_or_default();
                let mut users: HashMap<PathBuf, Vec<String>> = HashMap::new();
                for host in hosts {
                    for file in host.resolved.iter().flat_map(|r| &r.identity_files) {
                        users
                            .entry(expand_home(file, &home))
                            .or_default()
                            .push(host.alias.clone());
                    }
                }
                users
            }
            Err(error) => {
                tracing::warn!(%error, "ssh hosts unavailable; key usage left empty");
                HashMap::new()
            }
        };
        for key in &mut keys {
            key.loaded_in_agent = match (&agent, &key.fingerprint) {
                (Some(loaded), Some(fingerprint)) => loaded.contains(fingerprint),
                _ => false,
            };
            let mut used_by: Vec<String> = [&key.private_key_path, &key.public_key_path]
                .into_iter()
                .flatten()
                .filter_map(|path| identity_users.get(Path::new(path)))
                .flatten()
                .cloned()
                .collect();
            used_by.sort();
            used_by.dedup();
            key.used_by = used_by;
        }
        Ok(SshKeyList {
            ssh_directory: dir.display().to_string(),
            agent_available: agent.is_some(),
            supported_algorithms,
            keys,
        })
    }

    /// Key generation algorithms supported right now on this backend host.
    /// Classical algorithms are always generated in-process; hybrid
    /// post-quantum `mldsa44-ed25519` is included when the local `ssh` binary
    /// advertises `ssh-mldsa44-ed25519` via `ssh -Q key`.
    pub(crate) async fn supported_key_algorithms(&self) -> Vec<String> {
        let mut algorithms: Vec<String> = CLASSIC_KEY_KINDS
            .iter()
            .map(|kind| (*kind).to_owned())
            .collect();
        if self.supports_pq_key().await {
            algorithms.push(PQ_KEY_KIND_NAME.to_owned());
        }
        algorithms
    }

    async fn supports_pq_key(&self) -> bool {
        let mut command = external_command::secure_command(&self.inner.ssh_bin);
        command.args(["-Q", "key"]);
        prepare_captured(&mut command, false);
        match external_command::run(command, None, QUERY_LIMITS).await {
            Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| line.trim() == PQ_KEY_OPENSSH_ALG),
            Ok(_) => false,
            Err(error) => {
                tracing::debug!(%error, "ssh -Q key failed; assuming classical key algorithms only");
                false
            }
        }
    }

    /// SHA256 fingerprints of the identities in the user's ssh-agent, or
    /// `None` when no agent is reachable.
    async fn agent_fingerprints(&self) -> Option<HashSet<String>> {
        // Windows' OpenSSH agent listens on a fixed named pipe instead.
        if cfg!(unix) && std::env::var_os("SSH_AUTH_SOCK").is_none_or(|sock| sock.is_empty()) {
            return None;
        }
        let mut command =
            external_command::secure_command(ssh_tool(&self.inner.ssh_bin, "ssh-add"));
        command.arg("-L");
        prepare_captured(&mut command, false);
        match external_command::run(command, None, AGENT_LIMITS).await {
            // Exit 1 with "The agent has no identities." is a reachable agent.
            Ok(output) if output.status.success() || output.status.code() == Some(1) => Some(
                agent_fingerprints_from(&String::from_utf8_lossy(&output.stdout)),
            ),
            Ok(_) => None,
            Err(error) => {
                tracing::debug!(%error, "ssh-add -L failed");
                None
            }
        }
    }

    pub async fn import_key(&self, request: KeyImportRequest) -> Result<SshKeyView, AppError> {
        valid_key_name(&request.name)?;
        let dir = self.ssh_dir()?;
        let (private, public) = self.prepare_import(&request).await?;
        let name = request.name.clone();
        drop(request);
        let file_name = name.clone();
        tokio::task::spawn_blocking(move || write_key_pair(&dir, &file_name, &private, &public))
            .await
            .map_err(|error| AppError::Anyhow(error.into()))??;
        self.key_view(&name).await
    }

    /// Validates an import with the system `ssh-keygen` and returns the
    /// private key file as submitted (LF line endings, still encrypted if it
    /// was) and the public key line.
    async fn prepare_import(
        &self,
        request: &KeyImportRequest,
    ) -> Result<(zeroize::Zeroizing<String>, String), AppError> {
        let invalid = |message: &str| AppError::InvalidRequest(message.to_owned());
        if request.private_key.len() as u64 > MAX_KEY_FILE_BYTES {
            return Err(invalid("privateKey is too large"));
        }
        let passphrase = checked_passphrase(request.passphrase.as_deref())?;
        let supplied = request
            .public_key
            .as_deref()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| {
                ParsedPublicKey::parse_openssh(line)
                    .ok_or_else(|| invalid("publicKey is not a valid OpenSSH public key"))
            })
            .transpose()?;
        let mut private =
            zeroize::Zeroizing::new(request.private_key.replace("\r\n", "\n").trim().to_owned());
        private.push('\n');

        let derived = match self.keygen(&["-y"], &private, passphrase).await? {
            Ok(stdout) => stdout,
            Err(stderr) if !is_wrong_passphrase(&stderr) => {
                return Err(AppError::InvalidRequest(format!(
                    "privateKey cannot be loaded by ssh-keygen: {}",
                    keygen_reason(&stderr)
                )))
            }
            Err(_) if passphrase.is_some() => {
                return Err(invalid("passphrase does not decrypt privateKey"))
            }
            Err(_) => {
                // Without the passphrase only the public half is readable
                // (OpenSSH format keeps it in clear); it must match publicKey.
                let Some(supplied) = supplied else {
                    return Err(invalid(
                        "privateKey is encrypted; enter its passphrase (or send its publicKey) to import it",
                    ));
                };
                let listed = self
                    .keygen(&["-l", "-E", "sha256"], &private, None)
                    .await?
                    .map_err(|_| invalid("privateKey is encrypted; provide its passphrase"))?;
                if listed.split_whitespace().nth(1) != Some(supplied.fingerprint.as_str()) {
                    return Err(invalid("publicKey does not match privateKey"));
                }
                return Ok((private, supplied.openssh_line));
            }
        };
        let derived = derived.lines().next().unwrap_or_default().trim();
        if derived.split_whitespace().count() < 2 {
            return Err(AppError::Anyhow(anyhow::anyhow!(
                "ssh-keygen printed no public key"
            )));
        }
        let public = match supplied {
            Some(supplied) => {
                // Type and key, without the comment.
                fn key_of(line: &str) -> Vec<&str> {
                    line.split_whitespace().take(2).collect()
                }
                if key_of(&supplied.openssh_line) != key_of(derived) {
                    return Err(invalid("publicKey does not match privateKey"));
                }
                supplied.openssh_line
            }
            None => derived.to_owned(),
        };
        Ok((private, public))
    }

    /// Runs `ssh-keygen <args> -f <copy>` on a one-shot owner-only copy of
    /// `private`. A passphrase prompt is answered by the askpass helper from
    /// a one-shot file (refused without `passphrase`), so the passphrase is in
    /// neither argv nor the environment. Returns stdout on success, stderr on
    /// failure.
    async fn keygen(
        &self,
        args: &[&str],
        private: &str,
        passphrase: Option<&str>,
    ) -> Result<Result<String, String>, AppError> {
        // Both files live with the askpass secrets: owner-only, deleted when
        // the guards drop, purged at startup after a crash.
        let dir = self.inner.dir.join(ASKPASS_DIR);
        let private = zeroize::Zeroizing::new(private.to_owned());
        let passphrase = zeroize::Zeroizing::new(passphrase.unwrap_or_default().to_owned());
        let (key_file, secret) = tokio::task::spawn_blocking(move || {
            // An empty secret makes the helper refuse the prompt.
            Ok::<_, io::Error>((
                AskpassSecret::create(&dir, &private)?,
                AskpassSecret::create(&dir, &passphrase)?,
            ))
        })
        .await
        .map_err(|error| AppError::Anyhow(error.into()))??;
        let mut command =
            external_command::secure_command(ssh_tool(&self.inner.ssh_bin, "ssh-keygen"));
        command
            .args(args)
            .arg("-f")
            .arg(key_file.path())
            .env("SSH_ASKPASS", keygen_askpass()?)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(askpass::FILE_ENV, secret.path());
        prepare_captured(&mut command, false);
        let output = external_command::run(command, None, KEYGEN_LIMITS)
            .await
            .map_err(|error| match error {
                ExternalCommandError::NotFound => {
                    AppError::Unsupported("ssh-keygen executable not found".to_owned())
                }
                error => AppError::Anyhow(anyhow::anyhow!("ssh-keygen failed: {error}")),
            })?;
        let path = key_file.path().display().to_string();
        drop((key_file, secret));
        Ok(if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).replace(&path, "privateKey"))
        })
    }

    pub async fn generate_key(&self, request: KeyGenerateRequest) -> Result<SshKeyView, AppError> {
        valid_key_name(&request.name)?;
        let comment = request.comment.as_deref().map(str::trim).unwrap_or("");
        if comment.len() > MAX_COMMENT_LEN || comment.chars().any(char::is_control) {
            return Err(AppError::InvalidRequest(format!(
                "comment must be at most {MAX_COMMENT_LEN} printable characters"
            )));
        }
        let comment = comment.to_owned();
        let passphrase = checked_passphrase(request.passphrase.as_deref())?
            .map(|value| zeroize::Zeroizing::new(value.to_owned()));
        let dir = self.ssh_dir()?;
        let name = request.name.clone();
        let kind = request.algorithm;
        drop(request);
        let file_name = name.clone();
        if kind == KeyKind::Mldsa44Ed25519 {
            if !self.supports_pq_key().await {
                return Err(AppError::Unsupported(format!(
                    "local OpenSSH does not support {PQ_KEY_OPENSSH_ALG} keys (requires OpenSSH 10.6+)"
                )));
            }
            let (private, public) = self
                .generate_pq_pair(&comment, passphrase.as_deref().map(String::as_str))
                .await?;
            drop(passphrase);
            tokio::task::spawn_blocking(move || {
                write_key_pair(&dir, &file_name, &private, &public)
            })
            .await
            .map_err(|error| AppError::Anyhow(error.into()))??;
            return self.key_view(&name).await;
        }
        tokio::task::spawn_blocking(move || -> Result<(), AppError> {
            let result = generate_pair(kind, &comment, passphrase.as_deref().map(String::as_str))
                .and_then(|(private, public)| write_key_pair(&dir, &file_name, &private, &public));
            drop(passphrase);
            result
        })
        .await
        .map_err(|error| AppError::Anyhow(error.into()))??;
        self.key_view(&name).await
    }

    /// Generates an `mldsa44-ed25519` key pair via the system `ssh-keygen`
    /// into an owner-only temporary path under [`ASKPASS_DIR`]. When a
    /// passphrase is provided, it is delivered strictly via `SSH_ASKPASS`
    /// from a one-shot owner-only file, never argv or the environment.
    async fn generate_pq_pair(
        &self,
        comment: &str,
        passphrase: Option<&str>,
    ) -> Result<(zeroize::Zeroizing<String>, String), AppError> {
        let askpass_dir = self.inner.dir.join(ASKPASS_DIR);
        let passphrase = passphrase.map(|value| zeroize::Zeroizing::new(value.to_owned()));
        let (guard, secret) = tokio::task::spawn_blocking(move || -> io::Result<_> {
            secure_fs::ensure_owner_only_dir(&askpass_dir)?;
            let base = askpass_dir.join(format!("keygen-{}", Uuid::new_v4().simple()));
            let guard = TempKeyPairGuard::new(base);
            let secret = match passphrase {
                Some(passphrase) => Some(AskpassSecret::create(&askpass_dir, &passphrase)?),
                None => None,
            };
            Ok((guard, secret))
        })
        .await
        .map_err(|error| AppError::Anyhow(error.into()))??;

        let mut command =
            external_command::secure_command(ssh_tool(&self.inner.ssh_bin, "ssh-keygen"));
        command
            .args(["-q", "-t", PQ_KEY_KIND_NAME, "-C"])
            .arg(comment)
            .arg("-f")
            .arg(&guard.private);
        if let Some(secret) = &secret {
            command
                .env("SSH_ASKPASS", keygen_askpass()?)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env(askpass::FILE_ENV, secret.path());
        } else {
            command.args(["-N", ""]);
        }
        prepare_captured(&mut command, false);
        let output = external_command::run(command, None, KEYGEN_LIMITS)
            .await
            .map_err(|error| match error {
                ExternalCommandError::NotFound => {
                    AppError::Unsupported("ssh-keygen executable not found".to_owned())
                }
                error => AppError::Anyhow(anyhow::anyhow!("ssh-keygen failed: {error}")),
            })?;
        drop(secret);
        if !output.status.success() {
            let path = guard.private.display().to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).replace(&path, "privateKey");
            drop(guard);
            return Err(AppError::Anyhow(anyhow::anyhow!(
                "ssh-keygen failed to generate {PQ_KEY_KIND_NAME} key: {}",
                keygen_reason(&stderr)
            )));
        }
        let result = tokio::task::spawn_blocking(move || -> io::Result<_> {
            let mut private = zeroize::Zeroizing::new(
                fs::read_to_string(&guard.private)?.replace("\r\n", "\n"),
            );
            if !private.ends_with('\n') {
                private.push('\n');
            }
            let public = fs::read_to_string(&guard.public)?.trim().to_owned();
            drop(guard);
            Ok((private, public))
        })
        .await
        .map_err(|error| AppError::Anyhow(error.into()))??;
        if ParsedPublicKey::parse_openssh(&result.1).is_none() {
            return Err(AppError::Anyhow(anyhow::anyhow!(
                "ssh-keygen wrote an unreadable public key"
            )));
        }
        Ok(result)
    }

    pub(super) async fn key_view(&self, name: &str) -> Result<SshKeyView, AppError> {
        self.list_keys()
            .await?
            .keys
            .into_iter()
            .find(|key| key.name == name)
            .ok_or_else(|| AppError::NotFound(format!("ssh key {name}")))
    }
}

pub(super) fn valid_key_name(name: &str) -> Result<(), AppError> {
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && !name.starts_with(['.', '-'])
        && !name.ends_with(".pub")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !is_reserved(name);
    if valid {
        Ok(())
    } else {
        Err(AppError::InvalidRequest(format!(
            "key name must be 1-{MAX_NAME_LEN} of A-Z a-z 0-9 . _ -, must not start with . or -, \
             end with .pub, or name an OpenSSH file"
        )))
    }
}

fn is_reserved(name: &str) -> bool {
    // `~/.ssh/rc` is executed by sshd at login.
    name == "rc"
        || RESERVED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// An empty passphrase means "none"; oversized ones are rejected.
fn checked_passphrase(passphrase: Option<&str>) -> Result<Option<&str>, AppError> {
    match passphrase {
        Some(passphrase) if passphrase.len() > MAX_PASSPHRASE_LEN => Err(AppError::InvalidRequest(
            format!("passphrase must be at most {MAX_PASSPHRASE_LEN} bytes"),
        )),
        Some(passphrase) if !passphrase.is_empty() => Ok(Some(passphrase)),
        _ => Ok(None),
    }
}

/// An OpenSSH tool (`ssh-add`, `ssh-keygen`) from `PATH` for a bare
/// `ssh_bin`, otherwise its sibling file.
pub(super) fn ssh_tool(ssh_bin: &str, tool: &str) -> PathBuf {
    let ssh = Path::new(ssh_bin);
    match ssh.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            let mut name = std::ffi::OsString::from(tool);
            if let Some(extension) = ssh.extension() {
                name.push(".");
                name.push(extension);
            }
            parent.join(name)
        }
        _ => PathBuf::from(tool),
    }
}

/// Expands the `~` and `%d` forms `ssh -G` prints for `IdentityFile`.
pub(super) fn expand_home(file: &str, home: &Path) -> PathBuf {
    for prefix in ["~/", "%d/", "~\\", "%d\\"] {
        if let Some(rest) = file.strip_prefix(prefix) {
            return home.join(rest);
        }
    }
    if file == "~" || file == "%d" {
        return home.to_path_buf();
    }
    PathBuf::from(file)
}

pub(super) fn is_post_quantum_key_algorithm(algorithm: &str) -> bool {
    let lower = algorithm.trim().to_ascii_lowercase();
    lower == PQ_KEY_KIND_NAME
        || lower == PQ_KEY_OPENSSH_ALG
        || lower == "ssh-mldsa44-ed25519-cert"
        || lower.starts_with("ssh-mldsa")
}

struct TempKeyPairGuard {
    private: PathBuf,
    public: PathBuf,
}

impl TempKeyPairGuard {
    fn new(private: PathBuf) -> Self {
        let mut public = private.as_os_str().to_os_string();
        public.push(".pub");
        Self {
            private,
            public: PathBuf::from(public),
        }
    }
}

impl Drop for TempKeyPairGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.private);
        let _ = fs::remove_file(&self.public);
    }
}

fn agent_fingerprints_from(stdout: &str) -> HashSet<String> {
    stdout
        .lines()
        .filter_map(|line| ParsedPublicKey::parse_openssh(line.trim()))
        .map(|key| key.fingerprint)
        .collect()
}

fn sha256_fingerprint(key: &KeyData) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

fn sha256_blob_fingerprint(blob: &[u8]) -> String {
    format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(blob)))
}

fn split_first_ws(text: &str) -> Option<(&str, &str)> {
    let index = text.find(char::is_whitespace)?;
    Some((&text[..index], &text[index..]))
}

fn is_valid_openssh_key_algorithm(alg: &str) -> bool {
    if alg.is_empty() || alg.len() > 128 {
        return false;
    }
    let has_known_prefix =
        alg.starts_with("ssh-") || alg.starts_with("ecdsa-") || alg.starts_with("sk-");
    has_known_prefix
        && alg.split_once('-').is_some_and(|(_, tail)| !tail.is_empty())
        && alg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'@' | b'_'))
}

fn read_ssh_u32(buf: &[u8]) -> Option<(u32, &[u8])> {
    let bytes: [u8; 4] = buf.get(..4)?.try_into().ok()?;
    Some((u32::from_be_bytes(bytes), &buf[4..]))
}

fn read_ssh_string(buf: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = read_ssh_u32(buf)?;
    let len = usize::try_from(len).ok()?;
    if rest.len() < len {
        return None;
    }
    Some((&rest[..len], &rest[len..]))
}

#[derive(Clone, Debug)]
struct ParsedPublicKey {
    algorithm: String,
    bits: Option<u32>,
    fingerprint: String,
    comment: String,
    openssh_line: String,
}

impl ParsedPublicKey {
    fn from_ssh_key(key: &PublicKey) -> Option<Self> {
        let openssh_line = key.to_openssh().ok()?;
        Some(Self {
            algorithm: key.algorithm().as_str().to_owned(),
            bits: key_bits(key.key_data()),
            fingerprint: sha256_fingerprint(key.key_data()),
            comment: key.comment().to_owned(),
            openssh_line,
        })
    }

    fn parse_openssh(line: &str) -> Option<Self> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.contains(['\n', '\r', '\0']) {
            return None;
        }
        if let Ok(key) = PublicKey::from_openssh(trimmed) {
            return Self::from_ssh_key(&key);
        }
        let (alg, rest) = split_first_ws(trimmed)?;
        if !is_valid_openssh_key_algorithm(alg) {
            return None;
        }
        let rest = rest.trim_start();
        let (blob_str, comment) = match split_first_ws(rest) {
            Some((blob_str, tail)) => (blob_str, tail.trim()),
            None => (rest, ""),
        };
        if blob_str.is_empty() {
            return None;
        }
        let blob = STANDARD.decode(blob_str).ok()?;
        let (blob_alg, payload) = read_ssh_string(&blob)?;
        if blob_alg != alg.as_bytes() || payload.is_empty() {
            return None;
        }
        let canonical_b64 = STANDARD.encode(&blob);
        let openssh_line = if comment.is_empty() {
            format!("{alg} {canonical_b64}")
        } else {
            format!("{alg} {canonical_b64} {comment}")
        };
        Some(Self {
            algorithm: alg.to_owned(),
            bits: None,
            fingerprint: sha256_blob_fingerprint(&blob),
            comment: comment.to_owned(),
            openssh_line,
        })
    }

    fn from_blob(blob: &[u8]) -> Option<Self> {
        let (alg_bytes, payload) = read_ssh_string(blob)?;
        if payload.is_empty() {
            return None;
        }
        let alg = std::str::from_utf8(alg_bytes).ok()?;
        if !is_valid_openssh_key_algorithm(alg) {
            return None;
        }
        let canonical_b64 = STANDARD.encode(blob);
        let openssh_line = format!("{alg} {canonical_b64}");
        if let Ok(key) = PublicKey::from_openssh(&openssh_line) {
            return Self::from_ssh_key(&key);
        }
        Some(Self {
            algorithm: alg.to_owned(),
            bits: None,
            fingerprint: sha256_blob_fingerprint(blob),
            comment: String::new(),
            openssh_line,
        })
    }

    fn with_comment_if_empty(mut self, comment: &str) -> Self {
        let comment = comment.trim();
        if self.comment.is_empty() && !comment.is_empty() && !comment.contains(['\n', '\r', '\0']) {
            self.comment = comment.to_owned();
            self.openssh_line.push(' ');
            self.openssh_line.push_str(comment);
        }
        self
    }
}

/// Parses an OpenSSH v1 private key container's clear-text header and first
/// public key blob when `ssh-key` cannot decode the algorithm or padding.
fn parse_openssh_private_generic(text: &str) -> Option<(ParsedPublicKey, bool)> {
    let mut lines = text.lines().map(str::trim);
    if lines.next()? != OPENSSH_HEADER {
        return None;
    }
    let mut body = zeroize::Zeroizing::new(String::new());
    let mut found_end = false;
    for line in lines {
        if line == OPENSSH_FOOTER {
            found_end = true;
            break;
        }
        if !line.is_empty() {
            body.push_str(line);
        }
    }
    if !found_end || body.is_empty() {
        return None;
    }
    let raw = zeroize::Zeroizing::new(STANDARD.decode(body.as_bytes()).ok()?);
    let rest = raw.strip_prefix(OPENSSH_KEY_MAGIC)?;
    let (cipher_bytes, rest) = read_ssh_string(rest)?;
    let cipher = std::str::from_utf8(cipher_bytes).ok()?;
    if cipher.is_empty() {
        return None;
    }
    let (_kdf_bytes, rest) = read_ssh_string(rest)?;
    let (_kdf_options, rest) = read_ssh_string(rest)?;
    let (num_keys, mut rest) = read_ssh_u32(rest)?;
    if num_keys == 0 || num_keys > 64 {
        return None;
    }
    let (pub_blob, after_first) = read_ssh_string(rest)?;
    rest = after_first;
    for _ in 1..num_keys {
        let (_, next) = read_ssh_string(rest)?;
        rest = next;
    }
    let (priv_blob, _) = read_ssh_string(rest)?;
    if priv_blob.is_empty() {
        return None;
    }
    let public = ParsedPublicKey::from_blob(pub_blob)?;
    let encrypted = cipher != "none";
    Some((public, encrypted))
}

fn key_bits(key: &KeyData) -> Option<u32> {
    if let Some(rsa) = key.rsa() {
        return mpint_bits(&rsa.n);
    }
    if let Some(dsa) = key.dsa() {
        return mpint_bits(&dsa.p);
    }
    if let Some(ecdsa) = key.ecdsa() {
        return Some(match ecdsa.curve() {
            EcdsaCurve::NistP256 => 256,
            EcdsaCurve::NistP384 => 384,
            EcdsaCurve::NistP521 => 521,
        });
    }
    (key.is_ed25519() || key.is_sk_ed25519() || key.is_sk_ecdsa_p256()).then_some(256)
}

fn mpint_bits(value: &ssh_key::Mpint) -> Option<u32> {
    let bytes = value.as_positive_bytes()?;
    let first = bytes.first()?;
    Some((bytes.len() as u32 - 1) * 8 + (8 - first.leading_zeros()))
}

fn encoding_error(error: ssh_key::Error) -> AppError {
    AppError::Anyhow(anyhow::anyhow!("could not encode ssh key: {error}"))
}

/// What a file's content says about it being a private key.
enum PrivateContent {
    OpenSsh(Box<PrivateKey>),
    /// OpenSSH container parsed via header/public-blob fallback (e.g.
    /// `ssh-mldsa44-ed25519` or non-standard padding).
    OpenSshGeneric {
        public: ParsedPublicKey,
        encrypted: bool,
    },
    /// OpenSSH armor whose body does not parse (corrupt or unsupported).
    OpenSshInvalid,
    Pem {
        algorithm: &'static str,
        encrypted: bool,
    },
}

fn classify_private(text: &str) -> Option<PrivateContent> {
    let text = text.trim();
    if text.starts_with(OPENSSH_HEADER) {
        return Some(match PrivateKey::from_openssh(text) {
            Ok(key) => PrivateContent::OpenSsh(Box::new(key)),
            Err(_) => match parse_openssh_private_generic(text) {
                Some((public, encrypted)) => PrivateContent::OpenSshGeneric { public, encrypted },
                None => PrivateContent::OpenSshInvalid,
            },
        });
    }
    PEM_HEADERS
        .iter()
        .find(|(header, _)| text.starts_with(header))
        .map(|(header, algorithm)| PrivateContent::Pem {
            algorithm,
            encrypted: header.contains("ENCRYPTED") || text.contains("Proc-Type: 4,ENCRYPTED"),
        })
}

/// Reads a candidate key file: regular files (or symlinks to files inside
/// `ssh_dir`) of at most [`MAX_KEY_FILE_BYTES`], as UTF-8.
fn read_candidate(ssh_dir: &Path, path: &Path) -> io::Result<Option<zeroize::Zeroizing<String>>> {
    let target = if fs::symlink_metadata(path)?.file_type().is_symlink() {
        let resolved = fs::canonicalize(path)?;
        if !resolved.starts_with(ssh_dir) {
            return Ok(None);
        }
        resolved
    } else {
        path.to_path_buf()
    };
    let metadata = fs::metadata(&target)?;
    if !metadata.is_file() || metadata.len() > MAX_KEY_FILE_BYTES {
        return Ok(None);
    }
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    fs::File::open(&target)?
        .take(MAX_KEY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_KEY_FILE_BYTES {
        return Ok(None);
    }
    Ok(std::str::from_utf8(&bytes)
        .ok()
        .map(|text| zeroize::Zeroizing::new(text.to_owned())))
}

#[derive(Default)]
struct ScannedPair {
    private: Option<(PathBuf, PrivateContent)>,
    public: Option<(PathBuf, ParsedPublicKey)>,
}

/// Lists key pairs in `dir` (non-recursive). Agent state and host usage are
/// filled in by the caller.
fn scan_keys(dir: &Path) -> io::Result<Vec<SshKeyView>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let canonical_dir = fs::canonicalize(dir)?;
    let mut pairs: BTreeMap<String, ScannedPair> = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        let Ok(file_name) = entry.file_name().into_string() else {
            continue;
        };
        if is_reserved(&file_name) {
            continue;
        }
        let path = entry.path();
        let text = match read_candidate(&canonical_dir, &path) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "skipping unreadable ssh file");
                continue;
            }
        };
        if let Some(stem) = file_name
            .strip_suffix(".pub")
            .filter(|stem| !stem.is_empty())
        {
            let line = text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'));
            if let Some(key) = line.and_then(ParsedPublicKey::parse_openssh) {
                pairs.entry(stem.to_owned()).or_default().public = Some((path, key));
            }
            continue;
        }
        if let Some(content) = classify_private(&text) {
            pairs.entry(file_name).or_default().private = Some((path, content));
        }
    }
    Ok(pairs
        .into_iter()
        .map(|(name, pair)| key_view(name, pair))
        .collect())
}

fn key_view(name: String, pair: ScannedPair) -> SshKeyView {
    let file_public = pair.public.as_ref().map(|(_, key)| key);
    let (public, encrypted, algorithm_hint) = match pair.private.as_ref().map(|(_, c)| c) {
        Some(PrivateContent::OpenSsh(private)) => {
            // OpenSSH keeps the public half in clear even for encrypted keys;
            // the comment is only readable when unencrypted.
            let public = ParsedPublicKey::from_ssh_key(private.public_key()).map(|parsed| {
                match file_public {
                    Some(file_public) => parsed.with_comment_if_empty(&file_public.comment),
                    None => parsed,
                }
            });
            (public, Some(private.is_encrypted()), None)
        }
        Some(PrivateContent::OpenSshGeneric { public, encrypted }) => {
            let mut public = public.clone();
            if let Some(file_public) = file_public {
                public = public.with_comment_if_empty(&file_public.comment);
            }
            (Some(public), Some(*encrypted), None)
        }
        Some(PrivateContent::OpenSshInvalid) => (file_public.cloned(), None, None),
        Some(PrivateContent::Pem {
            algorithm,
            encrypted,
        }) => (file_public.cloned(), Some(*encrypted), Some(*algorithm)),
        None => (file_public.cloned(), None, None),
    };
    let algorithm = match (&public, algorithm_hint) {
        (Some(public), _) => public.algorithm.clone(),
        (None, Some(hint)) => hint.to_owned(),
        (None, None) => "unknown".to_owned(),
    };
    SshKeyView {
        name,
        private_key_path: pair
            .private
            .as_ref()
            .map(|(path, _)| path.display().to_string()),
        public_key_path: pair
            .public
            .as_ref()
            .map(|(path, _)| path.display().to_string()),
        algorithm,
        bits: public.as_ref().and_then(|key| key.bits),
        fingerprint: public.as_ref().map(|key| key.fingerprint.clone()),
        comment: public
            .as_ref()
            .map(|key| key.comment.clone())
            .filter(|comment| !comment.is_empty()),
        encrypted,
        loaded_in_agent: false,
        public_key: public.as_ref().map(|key| key.openssh_line.clone()),
        used_by: Vec::new(),
    }
}

/// `ssh-keygen` reports a key it could not decrypt, with or without a
/// passphrase, this way (OpenSSH's `SSH_ERR_KEY_WRONG_PASSPHRASE`).
fn is_wrong_passphrase(stderr: &str) -> bool {
    stderr.contains("incorrect passphrase")
}

/// The reason in `ssh-keygen`'s last error line, e.g. `invalid format` from
/// `Load key "privateKey": invalid format`.
fn keygen_reason(stderr: &str) -> String {
    let line = stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("unknown error");
    let reason = line.rsplit_once("\": ").map_or(line, |(_, reason)| reason);
    reason.chars().take(200).collect()
}

/// The askpass program for `ssh-keygen`: the daemon itself, or in tests a
/// script answering like it.
fn keygen_askpass() -> Result<PathBuf, AppError> {
    #[cfg(all(test, unix))]
    return Ok(tests::askpass_script());
    #[cfg(not(all(test, unix)))]
    super::askpass_program()
}

fn generate_pair(
    kind: KeyKind,
    comment: &str,
    passphrase: Option<&str>,
) -> Result<(zeroize::Zeroizing<String>, String), AppError> {
    let algorithm = match kind {
        KeyKind::Ed25519 => Algorithm::Ed25519,
        // ssh-key generates 4096-bit RSA keys.
        KeyKind::Rsa => Algorithm::Rsa { hash: None },
        KeyKind::Ecdsa => Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP256,
        },
        KeyKind::Mldsa44Ed25519 => {
            return Err(AppError::Unsupported(format!(
                "{PQ_KEY_OPENSSH_ALG} keys must be generated via ssh-keygen"
            )));
        }
    };
    let mut private = PrivateKey::random(&mut OsRng, algorithm)
        .map_err(|error| AppError::Anyhow(anyhow::anyhow!("key generation failed: {error}")))?;
    private.set_comment(comment);
    let public_line = private.public_key().to_openssh().map_err(encoding_error)?;
    if let Some(passphrase) = passphrase {
        private = private
            .encrypt(&mut OsRng, passphrase)
            .map_err(|error| AppError::Anyhow(anyhow::anyhow!("key encryption failed: {error}")))?;
    }
    let private_file = private.to_openssh(LineEnding::LF).map_err(encoding_error)?;
    Ok((private_file, public_line))
}

/// Writes `<name>` (0600) and `<name>.pub` (0644) without replacing either;
/// creates `dir` owner-only if missing. On failure nothing new is left behind.
fn write_key_pair(dir: &Path, name: &str, private: &str, public: &str) -> Result<(), AppError> {
    if fs::symlink_metadata(dir).is_err() {
        secure_fs::ensure_owner_only_dir(dir)?;
    }
    let private_path = dir.join(name);
    let public_path = dir.join(format!("{name}.pub"));
    let exists = |path: &Path| AppError::Conflict(format!("{} already exists", path.display()));
    if fs::symlink_metadata(&public_path).is_ok() {
        return Err(exists(&public_path));
    }
    secure_fs::create_owner_only(&private_path, private.as_bytes()).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            exists(&private_path)
        } else {
            error.into()
        }
    })?;
    if let Err(error) = create_public_file(&public_path, format!("{public}\n").as_bytes()) {
        if let Err(remove_error) = fs::remove_file(&private_path) {
            tracing::warn!(
                path = %private_path.display(),
                error = %remove_error,
                "could not remove private key after failed public key write"
            );
        }
        return Err(if error.kind() == io::ErrorKind::AlreadyExists {
            exists(&public_path)
        } else {
            error.into()
        });
    }
    Ok(())
}

/// Like [`secure_fs::create_owner_only`] but world-readable (0644 before
/// umask), as OpenSSH writes `.pub` files.
fn create_public_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o644);
    }
    let mut file = options.open(path)?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    if result.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    result
}

#[cfg(test)]
mod pure_tests {
    use super::*;

    #[test]
    fn resolves_ssh_tools_next_to_ssh() {
        assert_eq!(ssh_tool("ssh", "ssh-add"), PathBuf::from("ssh-add"));
        assert_eq!(
            ssh_tool("/opt/ssh/bin/ssh", "ssh-keygen"),
            PathBuf::from("/opt/ssh/bin/ssh-keygen")
        );
        assert_eq!(
            ssh_tool("tools/ssh.exe", "ssh-add"),
            PathBuf::from("tools/ssh-add.exe")
        );
    }

    #[test]
    fn expands_identity_file_home_forms() {
        let home = Path::new("/home/u");
        assert_eq!(
            expand_home("~/.ssh/id_ed25519", home),
            home.join(".ssh/id_ed25519")
        );
        assert_eq!(expand_home("%d/.ssh/k", home), home.join(".ssh/k"));
        assert_eq!(expand_home("/etc/k", home), PathBuf::from("/etc/k"));
    }

    #[test]
    fn validates_key_names() {
        for name in ["id_ed25519", "work.key", "A-1_b"] {
            assert!(valid_key_name(name).is_ok(), "{name}");
        }
        let long = "a".repeat(65);
        for name in [
            "",
            ".hidden",
            "-x",
            "a/b",
            "../x",
            "x.pub",
            "config",
            "known_hosts2",
            "authorized_keys",
            "sp ace",
            &long,
        ] {
            assert!(
                matches!(valid_key_name(name), Err(AppError::InvalidRequest(_))),
                "{name}"
            );
        }
    }

    #[test]
    fn parses_agent_listing_and_key_sizes() {
        let (_, line) = generate_pair(KeyKind::Ed25519, "agent", None).unwrap();
        let key = PublicKey::from_openssh(&line).unwrap();
        let listed = agent_fingerprints_from(&format!("{line}\nnot a key\n"));
        assert_eq!(listed.len(), 1);
        assert!(listed.contains(&sha256_fingerprint(key.key_data())));
        assert_eq!(key_bits(key.key_data()), Some(256));
        let mpint = ssh_key::Mpint::from_positive_bytes(&[0x80, 0, 0]).unwrap();
        assert_eq!(mpint_bits(&mpint), Some(24));
        let mpint = ssh_key::Mpint::from_positive_bytes(&[0x01, 0]).unwrap();
        assert_eq!(mpint_bits(&mpint), Some(9));
    }

    #[test]
    fn request_debug_redacts_secrets() {
        let request: KeyImportRequest = serde_json::from_value(serde_json::json!({
            "name": "k",
            "privateKey": "-----BEGIN OPENSSH PRIVATE KEY-----SECRET",
            "passphrase": "hunter2",
        }))
        .unwrap();
        let debug = format!("{request:?}");
        assert!(
            !debug.contains("SECRET") && !debug.contains("hunter2"),
            "{debug}"
        );
        let unknown = serde_json::from_value::<KeyGenerateRequest>(serde_json::json!({
            "name": "k", "bits": 2048
        }));
        assert!(unknown.is_err());
        let pq: KeyGenerateRequest = serde_json::from_value(serde_json::json!({
            "name": "id_mldsa44_ed25519",
            "algorithm": "mldsa44-ed25519",
        }))
        .unwrap();
        assert_eq!(pq.algorithm, KeyKind::Mldsa44Ed25519);
    }

    fn encode_ssh_string(data: &[u8]) -> Vec<u8> {
        let mut out = (data.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(data);
        out
    }

    fn synthetic_pq_public_blob() -> Vec<u8> {
        let mut blob = encode_ssh_string(PQ_KEY_OPENSSH_ALG.as_bytes());
        blob.extend(encode_ssh_string(&[0x42u8; 48]));
        blob
    }

    fn synthetic_pq_private_pem(cipher: &str) -> String {
        let pub_blob = synthetic_pq_public_blob();
        let mut raw = OPENSSH_KEY_MAGIC.to_vec();
        raw.extend(encode_ssh_string(cipher.as_bytes()));
        raw.extend(encode_ssh_string(if cipher == "none" {
            b"none"
        } else {
            b"bcrypt"
        }));
        raw.extend(encode_ssh_string(&[]));
        raw.extend(1u32.to_be_bytes());
        raw.extend(encode_ssh_string(&pub_blob));
        raw.extend(encode_ssh_string(&[0x99u8; 32]));
        let encoded = STANDARD.encode(&raw);
        let lines: Vec<&str> = encoded
            .as_bytes()
            .chunks(70)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        format!("{OPENSSH_HEADER}\n{}\n{OPENSSH_FOOTER}\n", lines.join("\n"))
    }

    #[test]
    fn parses_generic_openssh_public_and_private_keys() {
        let blob = synthetic_pq_public_blob();
        let b64 = STANDARD.encode(&blob);
        let expected_fp = sha256_blob_fingerprint(&blob);
        let line = format!("{PQ_KEY_OPENSSH_ALG} {b64} alice@pq host");

        let parsed = ParsedPublicKey::parse_openssh(&line).unwrap();
        assert_eq!(parsed.algorithm, PQ_KEY_OPENSSH_ALG);
        assert_eq!(parsed.fingerprint, expected_fp);
        assert_eq!(parsed.comment, "alice@pq host");
        assert_eq!(parsed.openssh_line, line);
        assert!(is_post_quantum_key_algorithm(&parsed.algorithm));

        let agent = agent_fingerprints_from(&format!("{line}\ninvalid line\n"));
        assert!(agent.contains(&expected_fp));

        // Reject mismatched algorithm prefix, invalid algorithm name, bad base64, newlines.
        assert!(ParsedPublicKey::parse_openssh(&format!("ssh-ed25519 {b64}")).is_none());
        assert!(ParsedPublicKey::parse_openssh(&format!("bad-alg {b64}")).is_none());
        assert!(ParsedPublicKey::parse_openssh(&format!("{PQ_KEY_OPENSSH_ALG} !!!")).is_none());
        assert!(ParsedPublicKey::parse_openssh(&format!("{line}\nextra")).is_none());

        let plain_pem = synthetic_pq_private_pem("none");
        let (priv_pub, encrypted) = parse_openssh_private_generic(&plain_pem).unwrap();
        assert!(!encrypted);
        assert_eq!(priv_pub.algorithm, PQ_KEY_OPENSSH_ALG);
        assert_eq!(priv_pub.fingerprint, expected_fp);

        let enc_pem = synthetic_pq_private_pem("aes256-ctr");
        let (enc_pub, encrypted) = parse_openssh_private_generic(&enc_pem).unwrap();
        assert!(encrypted);
        assert_eq!(enc_pub.fingerprint, expected_fp);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ssh::tests::{askpass_files, fixture, Fixture};
    use std::os::unix::fs::PermissionsExt;

    fn ssh_dir(fixture: &Fixture) -> PathBuf {
        fixture.root.join("home/.ssh")
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn generate(name: &str, algorithm: KeyKind, passphrase: Option<&str>) -> KeyGenerateRequest {
        KeyGenerateRequest {
            name: name.into(),
            algorithm,
            comment: Some(format!("{name}@test")),
            passphrase: passphrase.map(str::to_owned),
        }
    }

    fn import(name: &str, private_key: &str) -> KeyImportRequest {
        KeyImportRequest {
            name: name.into(),
            private_key: private_key.into(),
            public_key: None,
            passphrase: None,
        }
    }

    /// A stand-in for the daemon's askpass helper: answers with the secret
    /// file's content and refuses when it is empty.
    pub(super) fn askpass_script() -> PathBuf {
        static SCRIPT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        SCRIPT
            .get_or_init(|| {
                let path = std::env::temp_dir().join(format!(
                    "todex-test-askpass-{}",
                    uuid::Uuid::new_v4().simple()
                ));
                fs::write(
                    &path,
                    "#!/bin/sh\n[ -s \"$TODEX_SSH_ASKPASS_FILE\" ] || exit 1\n\
                     cat \"$TODEX_SSH_ASKPASS_FILE\"; echo\n",
                )
                .unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                path
            })
            .clone()
    }

    /// The real `ssh-keygen` from `PATH`.
    fn system_keygen() -> PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("ssh-keygen"))
            .find(|path| path.is_file())
            .expect("ssh-keygen on PATH")
    }

    /// [`fixture`] with the real `ssh-keygen` next to its fake `ssh`.
    async fn keygen_fixture() -> Fixture {
        let fixture = fixture("").await;
        std::os::unix::fs::symlink(system_keygen(), fixture.root.join("ssh-keygen")).unwrap();
        fixture
    }

    #[tokio::test]
    async fn generates_and_lists_keys_without_secrets() {
        let fixture = fixture("Host web\n").await;
        let service = &fixture.service;
        let ed = service
            .generate_key(generate("id_ed25519", KeyKind::Ed25519, None))
            .await
            .unwrap();
        assert_eq!(ed.algorithm, "ssh-ed25519");
        assert_eq!(ed.bits, Some(256));
        assert_eq!(ed.encrypted, Some(false));
        assert_eq!(ed.comment.as_deref(), Some("id_ed25519@test"));
        assert_eq!(ed.used_by, ["web"]);
        assert!(ed.fingerprint.as_deref().unwrap().starts_with("SHA256:"));

        let ec = service
            .generate_key(generate("work", KeyKind::Ecdsa, Some("s3cret-pass")))
            .await
            .unwrap();
        assert_eq!(ec.algorithm, "ecdsa-sha2-nistp256");
        assert_eq!(ec.bits, Some(256));
        assert_eq!(ec.encrypted, Some(true));
        assert_eq!(ec.comment.as_deref(), Some("work@test"), "taken from .pub");
        assert!(ec.used_by.is_empty());

        let dir = ssh_dir(&fixture);
        assert_eq!(mode(&dir.join("work")), 0o600);
        assert_eq!(mode(&dir.join("work.pub")), 0o644);
        let stored = fs::read_to_string(dir.join("work")).unwrap();
        let decrypted = PrivateKey::from_openssh(&stored)
            .unwrap()
            .decrypt("s3cret-pass")
            .unwrap();
        assert_eq!(
            sha256_fingerprint(decrypted.public_key().key_data()),
            ec.fingerprint.clone().unwrap()
        );

        assert!(matches!(
            service
                .generate_key(generate("work", KeyKind::Ed25519, None))
                .await
                .unwrap_err(),
            AppError::Conflict(_)
        ));
        assert_eq!(fs::read_to_string(dir.join("work")).unwrap(), stored);

        let list = service.list_keys().await.unwrap();
        assert!(!list.agent_available, "no ssh-add next to the fake ssh");
        let names: Vec<&str> = list.keys.iter().map(|key| key.name.as_str()).collect();
        assert_eq!(names, ["id_ed25519", "work"]);
        let json = serde_json::to_string(&list).unwrap();
        assert!(!json.contains("PRIVATE KEY") && !json.contains("s3cret-pass"));
    }

    #[tokio::test]
    async fn scans_pairs_orphans_and_legacy_keys_by_content() {
        let fixture = fixture("").await;
        let dir = ssh_dir(&fixture);
        let (solo, _) = generate_pair(KeyKind::Ed25519, "solo@host", None).unwrap();
        fs::write(dir.join("solo"), solo.as_bytes()).unwrap();
        let (_, lonely) = generate_pair(KeyKind::Ecdsa, "lonely@host", None).unwrap();
        fs::write(dir.join("lonely.pub"), format!("{lonely}\n")).unwrap();
        let (locked, _) = generate_pair(KeyKind::Ed25519, "hidden", Some("pw")).unwrap();
        fs::write(dir.join("locked"), locked.as_bytes()).unwrap();
        fs::write(
            dir.join("legacy"),
            "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nAAAA\n-----END RSA PRIVATE KEY-----\n",
        )
        .unwrap();
        // Not keys: plain text named like a key, OpenSSH files, oversized
        // files, directories, and symlinks leaving ~/.ssh.
        fs::write(dir.join("id_rsa"), "hello").unwrap();
        fs::write(dir.join("known_hosts"), "x").unwrap();
        let mut big = solo.to_string();
        big.push_str(&" ".repeat(70 * 1024));
        fs::write(dir.join("big"), big).unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        let outside = fixture.root.join("outside");
        fs::write(&outside, solo.as_bytes()).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("linked")).unwrap();
        std::os::unix::fs::symlink(dir.join("solo"), dir.join("inner")).unwrap();

        let list = fixture.service.list_keys().await.unwrap();
        let names: Vec<&str> = list.keys.iter().map(|key| key.name.as_str()).collect();
        assert_eq!(names, ["inner", "legacy", "locked", "lonely", "solo"]);
        let by_name = |name: &str| list.keys.iter().find(|key| key.name == name).unwrap();

        let solo_view = by_name("solo");
        assert!(solo_view.public_key_path.is_none());
        assert_eq!(solo_view.comment.as_deref(), Some("solo@host"));
        assert!(solo_view
            .public_key
            .as_deref()
            .unwrap()
            .starts_with("ssh-ed25519 "));
        assert_eq!(by_name("inner").fingerprint, solo_view.fingerprint);

        let lonely_view = by_name("lonely");
        assert!(lonely_view.private_key_path.is_none());
        assert_eq!(lonely_view.encrypted, None);
        assert_eq!(lonely_view.algorithm, "ecdsa-sha2-nistp256");

        let locked_view = by_name("locked");
        assert_eq!(locked_view.encrypted, Some(true));
        assert!(locked_view.fingerprint.is_some(), "public half is in clear");
        assert_eq!(locked_view.comment, None);

        let legacy = by_name("legacy");
        assert_eq!(legacy.algorithm, "ssh-rsa");
        assert_eq!(legacy.encrypted, Some(true));
        assert_eq!(legacy.fingerprint, None);
    }

    #[tokio::test]
    async fn import_validates_and_never_overwrites() {
        let fixture = keygen_fixture().await;
        let service = &fixture.service;
        let dir = ssh_dir(&fixture);
        let (private, public) = generate_pair(KeyKind::Ed25519, "me@laptop", None).unwrap();

        for request in [
            import("../escape", &private),
            import("ok", "not a key"),
            import(
                "ok",
                "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----\n",
            ),
        ] {
            assert!(matches!(
                service.import_key(request).await.unwrap_err(),
                AppError::InvalidRequest(_)
            ));
        }
        let (_, other_public) = generate_pair(KeyKind::Ed25519, "", None).unwrap();
        let mut mismatched = import("ok", &private);
        mismatched.public_key = Some(other_public);
        assert!(matches!(
            service.import_key(mismatched).await.unwrap_err(),
            AppError::InvalidRequest(_)
        ));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "only config");

        // Other tools wrap at 64 columns; pastes add CRLF and stray spaces.
        let lines: Vec<&str> = private.lines().collect();
        let body = lines[1..lines.len() - 1].concat();
        let mut rewrapped = vec![lines[0].to_owned()];
        rewrapped.extend(
            body.as_bytes()
                .chunks(64)
                .map(|c| format!("  {} ", std::str::from_utf8(c).unwrap())),
        );
        rewrapped.push(lines[lines.len() - 1].to_owned());
        let key = service
            .import_key(import("laptop", &rewrapped.join("\r\n")))
            .await
            .unwrap();
        assert_eq!(key.comment.as_deref(), Some("me@laptop"));
        assert_eq!(key.public_key.as_deref(), Some(public.as_str()));
        // Stored as submitted, minus the CRLF: OpenSSH reads it as is.
        assert_eq!(
            fs::read_to_string(dir.join("laptop")).unwrap(),
            rewrapped.join("\n") + "\n"
        );
        assert_eq!(mode(&dir.join("laptop")), 0o600);
        assert_eq!(mode(&dir.join("laptop.pub")), 0o644);
        assert!(matches!(
            service
                .import_key(import("laptop", &private))
                .await
                .unwrap_err(),
            AppError::Conflict(_)
        ));

        // An existing .pub blocks the import without leaving a private file.
        fs::write(dir.join("taken.pub"), "x").unwrap();
        assert!(matches!(
            service
                .import_key(import("taken", &private))
                .await
                .unwrap_err(),
            AppError::Conflict(_)
        ));
        assert!(!dir.join("taken").exists());

        let (locked, _) = generate_pair(KeyKind::Ed25519, "locked@host", Some("pw")).unwrap();
        let mut wrong = import("locked", &locked);
        wrong.passphrase = Some("nope".into());
        assert!(matches!(
            service.import_key(wrong).await.unwrap_err(),
            AppError::InvalidRequest(_)
        ));
        let mut right = import("locked", &locked);
        right.passphrase = Some("pw".into());
        let key = service.import_key(right).await.unwrap();
        assert_eq!(key.encrypted, Some(true));
        assert_eq!(key.comment.as_deref(), Some("locked@host"));
        assert_eq!(fs::read_to_string(dir.join("locked")).unwrap(), *locked);
    }

    /// Pads an unencrypted key's private section with a whole extra block,
    /// as Termius does. OpenSSH accepts it; `ssh-key` 0.6 does not.
    fn pad_extra_block(private: &str) -> String {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let body: String = private
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect();
        let mut blob = STANDARD.decode(body).unwrap();
        // The private section is the blob's last string.
        let len_at = (0..blob.len() - 4)
            .rev()
            .find(|&at| {
                u32::from_be_bytes(blob[at..at + 4].try_into().unwrap()) as usize
                    == blob.len() - at - 4
            })
            .unwrap();
        let last = *blob.last().unwrap();
        let padding = if blob.ends_with(&(1..=last).collect::<Vec<_>>()) {
            last
        } else {
            0
        };
        blob.extend(padding + 1..=padding + 8);
        let len = (blob.len() - len_at - 4) as u32;
        blob[len_at..len_at + 4].copy_from_slice(&len.to_be_bytes());
        let lines: Vec<String> = STANDARD
            .encode(&blob)
            .as_bytes()
            .chunks(70)
            .map(|chunk| String::from_utf8(chunk.to_vec()).unwrap())
            .collect();
        format!(
            "{OPENSSH_HEADER}\n{}\n-----END OPENSSH PRIVATE KEY-----\n",
            lines.join("\n")
        )
    }

    #[tokio::test]
    async fn import_accepts_what_openssh_accepts() {
        let fixture = keygen_fixture().await;
        let service = &fixture.service;

        let (private, public) = generate_pair(KeyKind::Ed25519, "termius", None).unwrap();
        let padded = pad_extra_block(&private);
        assert!(PrivateKey::from_openssh(&padded).is_err());
        let key = service
            .import_key(import("termius", &padded))
            .await
            .unwrap();
        assert_eq!(key.public_key.as_deref(), Some(public.as_str()));

        // Legacy PEM, which ssh loads but `ssh-key` cannot.
        let pem = fixture.root.join("pem");
        let status = std::process::Command::new(system_keygen())
            .args(["-q", "-t", "rsa", "-b", "2048", "-m", "PEM", "-N", ""])
            .arg("-f")
            .arg(&pem)
            .status()
            .unwrap();
        assert!(status.success());
        let key = service
            .import_key(import("legacy", &fs::read_to_string(&pem).unwrap()))
            .await
            .unwrap();
        assert_eq!(key.algorithm, "ssh-rsa");
        assert!(
            key.fingerprint.is_some(),
            "listed from the .pub ssh-keygen derived"
        );

        // Without its passphrase an encrypted key needs a matching publicKey.
        let (locked, locked_public) =
            generate_pair(KeyKind::Ed25519, "locked@host", Some("pw")).unwrap();
        let (_, other_public) = generate_pair(KeyKind::Ed25519, "", None).unwrap();
        for public_key in [None, Some(other_public)] {
            let mut request = import("locked", &locked);
            request.public_key = public_key;
            assert!(matches!(
                service.import_key(request).await.unwrap_err(),
                AppError::InvalidRequest(_)
            ));
        }
        let mut request = import("locked", &locked);
        request.public_key = Some(locked_public.clone());
        let key = service.import_key(request).await.unwrap();
        assert_eq!(key.public_key.as_deref(), Some(locked_public.as_str()));
        assert!(askpass_files(&fixture).is_empty());
    }

    /// Seconds in dev builds thanks to the `rsa`/`num-bigint-dig` opt-level
    /// override in Cargo.toml.
    #[tokio::test]
    async fn generates_rsa_4096() {
        let fixture = fixture("").await;
        let key = fixture
            .service
            .generate_key(generate("id_rsa", KeyKind::Rsa, None))
            .await
            .unwrap();
        assert_eq!(key.algorithm, "ssh-rsa");
        assert_eq!(key.bits, Some(4096));
    }

    #[tokio::test]
    async fn creates_missing_ssh_dir_owner_only() {
        let fixture = fixture("").await;
        let dir = ssh_dir(&fixture);
        fs::remove_dir_all(&dir).unwrap();
        assert!(fixture.service.list_keys().await.unwrap().keys.is_empty());
        fixture
            .service
            .generate_key(generate("fresh", KeyKind::Ed25519, None))
            .await
            .unwrap();
        assert_eq!(mode(&dir), 0o700);
    }

    fn system_ssh() -> PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("ssh"))
            .find(|path| path.is_file())
            .expect("ssh on PATH")
    }

    fn local_ssh_supports_mldsa() -> bool {
        std::process::Command::new(system_ssh())
            .args(["-Q", "key"])
            .output()
            .ok()
            .is_some_and(|out| {
                out.status.success()
                    && String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .any(|line| line.trim() == PQ_KEY_OPENSSH_ALG)
            })
    }

    /// Configures a fixture with a fake `ssh` that reports either classic-only
    /// or PQ-enabled `-Q key`, paired with the real `ssh-keygen`.
    async fn pq_fixture(support_pq: bool) -> Fixture {
        let fixture = keygen_fixture().await;
        let root = fixture.root.display().to_string();
        let q_keys = if support_pq {
            "ssh-ed25519\\nssh-rsa\\necdsa-sha2-nistp256\\nssh-mldsa44-ed25519\\n"
        } else {
            "ssh-ed25519\\nssh-rsa\\necdsa-sha2-nistp256\\n"
        };
        let script = format!(
            r#"#!/bin/sh
last=""; for arg in "$@"; do last="$arg"; done
case " $* " in
  *" -Q key "*) printf '{q_keys}'; exit 0;;
  *" -G "*) printf 'hostname %s.example\nuser ops\nport 22\nidentityfile ~/.ssh/id_mldsa44_ed25519\n' "$last"; exit 0;;
  *" -O check "*) exit 255;;
esac
exit 0
"#
        );
        let fake = fixture.root.join("fake-ssh");
        fs::write(&fake, script).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = root;
        fixture
    }

    #[tokio::test]
    async fn rejects_mldsa44_ed25519_generation_when_unsupported() {
        let fixture = pq_fixture(false).await;
        let list = fixture.service.list_keys().await.unwrap();
        assert_eq!(list.supported_algorithms, ["ed25519", "rsa", "ecdsa"]);

        let err = fixture
            .service
            .generate_key(generate("id_mldsa44_ed25519", KeyKind::Mldsa44Ed25519, None))
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::Unsupported(_)), "{err:?}");
        assert!(!ssh_dir(&fixture).join("id_mldsa44_ed25519").exists());
    }

    #[tokio::test]
    async fn generates_scans_imports_and_tracks_agent_for_mldsa44_ed25519() {
        if !local_ssh_supports_mldsa() {
            return;
        }
        let fixture = pq_fixture(true).await;
        let service = &fixture.service;
        let dir = ssh_dir(&fixture);

        let initial = service.list_keys().await.unwrap();
        assert_eq!(
            initial.supported_algorithms,
            ["ed25519", "rsa", "ecdsa", "mldsa44-ed25519"]
        );

        // 1. Generate unencrypted PQ key.
        let plain = service
            .generate_key(generate("id_mldsa44_ed25519", KeyKind::Mldsa44Ed25519, None))
            .await
            .unwrap();
        assert_eq!(plain.algorithm, PQ_KEY_OPENSSH_ALG);
        assert_eq!(plain.encrypted, Some(false));
        assert_eq!(plain.comment.as_deref(), Some("id_mldsa44_ed25519@test"));
        assert!(plain.fingerprint.as_deref().unwrap().starts_with("SHA256:"));
        assert!(plain
            .public_key
            .as_deref()
            .unwrap()
            .starts_with("ssh-mldsa44-ed25519 "));
        assert_eq!(mode(&dir.join("id_mldsa44_ed25519")), 0o600);
        assert_eq!(mode(&dir.join("id_mldsa44_ed25519.pub")), 0o644);
        assert!(askpass_files(&fixture).is_empty());

        // Fingerprint matches `ssh-keygen -l -E sha256`.
        let fp_out = std::process::Command::new(system_keygen())
            .args(["-l", "-E", "sha256", "-f"])
            .arg(dir.join("id_mldsa44_ed25519.pub"))
            .output()
            .unwrap();
        assert!(fp_out.status.success());
        let expected_fp = String::from_utf8_lossy(&fp_out.stdout)
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_owned();
        assert_eq!(plain.fingerprint.as_deref(), Some(expected_fp.as_str()));

        // Duplicate name is rejected without overwriting.
        assert!(matches!(
            service
                .generate_key(generate("id_mldsa44_ed25519", KeyKind::Mldsa44Ed25519, None))
                .await
                .unwrap_err(),
            AppError::Conflict(_)
        ));

        // 2. Generate encrypted PQ key via askpass (never argv/env) and verify passphrase works.
        let locked = service
            .generate_key(generate(
                "pq_locked",
                KeyKind::Mldsa44Ed25519,
                Some("pq-s3cret-pass"),
            ))
            .await
            .unwrap();
        assert_eq!(locked.algorithm, PQ_KEY_OPENSSH_ALG);
        assert_eq!(locked.encrypted, Some(true));
        assert_eq!(locked.comment.as_deref(), Some("pq_locked@test"));
        assert!(locked.fingerprint.as_deref().unwrap().starts_with("SHA256:"));
        assert!(askpass_files(&fixture).is_empty());

        let locked_priv = fs::read_to_string(dir.join("pq_locked")).unwrap();
        let locked_pub = fs::read_to_string(dir.join("pq_locked.pub"))
            .unwrap()
            .trim()
            .to_owned();
        let ok_derived = service
            .keygen(&["-y"], &locked_priv, Some("pq-s3cret-pass"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ok_derived.split_whitespace().take(2).collect::<Vec<_>>(),
            locked_pub.split_whitespace().take(2).collect::<Vec<_>>()
        );
        let wrong_derived = service
            .keygen(&["-y"], &locked_priv, Some("wrong-pass"))
            .await
            .unwrap();
        assert!(wrong_derived.is_err());

        // 3. Scan private-only PQ keys (both plain and encrypted) without .pub.
        let plain_priv = fs::read_to_string(dir.join("id_mldsa44_ed25519")).unwrap();
        let plain_pub = fs::read_to_string(dir.join("id_mldsa44_ed25519.pub"))
            .unwrap()
            .trim()
            .to_owned();
        fs::write(dir.join("solo_pq_plain"), &plain_priv).unwrap();
        fs::write(dir.join("solo_pq_locked"), &locked_priv).unwrap();
        let scanned = service.list_keys().await.unwrap();
        let solo_plain = scanned
            .keys
            .iter()
            .find(|k| k.name == "solo_pq_plain")
            .unwrap();
        assert_eq!(solo_plain.algorithm, PQ_KEY_OPENSSH_ALG);
        assert_eq!(solo_plain.encrypted, Some(false));
        assert_eq!(solo_plain.fingerprint, plain.fingerprint);
        assert!(solo_plain.public_key.is_some());

        let solo_locked = scanned
            .keys
            .iter()
            .find(|k| k.name == "solo_pq_locked")
            .unwrap();
        assert_eq!(solo_locked.algorithm, PQ_KEY_OPENSSH_ALG);
        assert_eq!(solo_locked.encrypted, Some(true));
        assert_eq!(solo_locked.fingerprint, locked.fingerprint);
        assert!(solo_locked.public_key.is_some());

        // 4. Agent fingerprint matching recognizes ssh-mldsa44-ed25519.
        let agent_fps = agent_fingerprints_from(&format!("{plain_pub}\n"));
        assert!(agent_fps.contains(plain.fingerprint.as_ref().unwrap()));
        assert!(!agent_fps.contains(locked.fingerprint.as_ref().unwrap()));

        // 5. Import PQ keys: plain, plain+publicKey, encrypted+passphrase, encrypted+publicKey.
        let imp_plain = service
            .import_key(import("imp_pq_plain", &plain_priv))
            .await
            .unwrap();
        assert_eq!(imp_plain.algorithm, PQ_KEY_OPENSSH_ALG);
        assert_eq!(imp_plain.fingerprint, plain.fingerprint);

        let mut imp_plain_pub = import("imp_pq_plain_pub", &plain_priv);
        imp_plain_pub.public_key = Some(plain_pub.clone());
        let imp_plain_pub = service.import_key(imp_plain_pub).await.unwrap();
        assert_eq!(imp_plain_pub.comment.as_deref(), Some("id_mldsa44_ed25519@test"));

        let mut imp_enc_pass = import("imp_pq_enc_pass", &locked_priv);
        imp_enc_pass.passphrase = Some("pq-s3cret-pass".into());
        let imp_enc_pass = service.import_key(imp_enc_pass).await.unwrap();
        assert_eq!(imp_enc_pass.algorithm, PQ_KEY_OPENSSH_ALG);
        assert_eq!(imp_enc_pass.encrypted, Some(true));
        assert_eq!(imp_enc_pass.fingerprint, locked.fingerprint);

        let mut imp_enc_pub = import("imp_pq_enc_pub", &locked_priv);
        imp_enc_pub.public_key = Some(locked_pub.clone());
        let imp_enc_pub = service.import_key(imp_enc_pub).await.unwrap();
        assert_eq!(imp_enc_pub.algorithm, PQ_KEY_OPENSSH_ALG);
        assert_eq!(imp_enc_pub.encrypted, Some(true));
        assert_eq!(imp_enc_pub.public_key.as_deref(), Some(locked_pub.as_str()));

        // Mismatched publicKey is rejected for encrypted PQ key too.
        let mut imp_mismatch = import("imp_pq_mismatch", &locked_priv);
        imp_mismatch.public_key = Some(plain_pub);
        assert!(matches!(
            service.import_key(imp_mismatch).await.unwrap_err(),
            AppError::InvalidRequest(_)
        ));
        assert!(askpass_files(&fixture).is_empty());
    }
}
