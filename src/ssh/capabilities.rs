//! OpenSSH post-quantum capability probing (`ssh -V`, `ssh -Q kex`, `ssh -Q key`).
//!
//! Probes the host's configured `ssh` binary once per [`super::SshService`]
//! with short timeouts. Probe failures never fail startup or requests; they
//! simply degrade to reporting no post-quantum support and only classical key
//! algorithms.

use std::time::Duration;

use serde::Serialize;

use crate::external_command::{self, prepare_captured, CommandLimits};

const PROBE_LIMITS: CommandLimits = CommandLimits {
    timeout: Duration::from_secs(5),
    output_limit: 64 * 1024,
};

/// Known post-quantum (hybrid) OpenSSH KEX algorithms in preference order.
pub(crate) const KNOWN_PQ_KEX_ALGORITHMS: &[&str] = &[
    "mlkem768x25519-sha256",
    "mlkem768nistp256-sha256",
    "sntrup761x25519-sha512",
    "sntrup761x25519-sha512@openssh.com",
];

const CLASSIC_KEY_ALGORITHMS: &[&str] = &["ed25519", "rsa", "ecdsa"];
const PQ_KEY_OPENSSH_NAME: &str = "ssh-mldsa44-ed25519";
const PQ_KEY_API_NAME: &str = "mldsa44-ed25519";

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SshCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_ssh_version: Option<String>,
    pub post_quantum_kex_algorithms: Vec<String>,
    pub post_quantum_kex_supported: bool,
    pub supported_key_algorithms: Vec<String>,
    pub post_quantum_key_supported: bool,
}

impl Default for SshCapabilities {
    fn default() -> Self {
        Self {
            open_ssh_version: None,
            post_quantum_kex_algorithms: Vec::new(),
            post_quantum_kex_supported: false,
            supported_key_algorithms: CLASSIC_KEY_ALGORITHMS
                .iter()
                .map(|alg| (*alg).to_owned())
                .collect(),
            post_quantum_key_supported: false,
        }
    }
}

/// Whether an OpenSSH KEX algorithm name provides post-quantum protection.
pub(crate) fn is_post_quantum_kex_algorithm(algorithm: &str) -> bool {
    let lower = algorithm.trim().to_ascii_lowercase();
    lower.starts_with("mlkem") || lower.starts_with("sntrup")
}

/// Probes `ssh_bin` for version, supported KEX algorithms, and supported key
/// algorithms. Always returns a valid [`SshCapabilities`] even if `ssh_bin`
/// is missing, times out, or returns unexpected output.
pub(crate) async fn probe(ssh_bin: &str) -> SshCapabilities {
    let (version_out, kex_out, key_out) = tokio::join!(
        run_probe(ssh_bin, &["-V"]),
        run_probe(ssh_bin, &["-Q", "kex"]),
        run_probe(ssh_bin, &["-Q", "key"]),
    );

    let open_ssh_version = version_out.and_then(|output| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_version(&stderr, &stdout)
    });

    let post_quantum_kex_algorithms = kex_out
        .filter(|output| output.status.success())
        .map(|output| parse_pq_kex_algorithms(&String::from_utf8_lossy(&output.stdout)))
        .unwrap_or_default();

    let post_quantum_key_supported = key_out
        .filter(|output| output.status.success())
        .map(|output| parse_pq_key_supported(&String::from_utf8_lossy(&output.stdout)))
        .unwrap_or(false);

    let mut supported_key_algorithms: Vec<String> = CLASSIC_KEY_ALGORITHMS
        .iter()
        .map(|alg| (*alg).to_owned())
        .collect();
    if post_quantum_key_supported {
        supported_key_algorithms.push(PQ_KEY_API_NAME.to_owned());
    }

    SshCapabilities {
        open_ssh_version,
        post_quantum_kex_supported: !post_quantum_kex_algorithms.is_empty(),
        post_quantum_kex_algorithms,
        supported_key_algorithms,
        post_quantum_key_supported,
    }
}

async fn run_probe(ssh_bin: &str, args: &[&str]) -> Option<external_command::CommandOutput> {
    let mut command = external_command::secure_command(ssh_bin);
    command.args(args);
    prepare_captured(&mut command, false);
    external_command::run(command, None, PROBE_LIMITS)
        .await
        .ok()
}

/// OpenSSH prints `ssh -V` to stderr (first line); falls back to stdout.
pub(crate) fn parse_version(stderr: &str, stdout: &str) -> Option<String> {
    first_non_empty_line(stderr).or_else(|| first_non_empty_line(stdout))
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(ToOwned::to_owned)
}

/// Filters `ssh -Q kex` output to supported post-quantum algorithms in
/// preference order (`KNOWN_PQ_KEX_ALGORITHMS` first, then any other valid
/// `mlkem*`/`sntrup*` algorithms reported by OpenSSH).
pub(crate) fn parse_pq_kex_algorithms(stdout: &str) -> Vec<String> {
    let reported: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && is_safe_algorithm_token(line))
        .collect();

    let mut result = Vec::new();
    for &known in KNOWN_PQ_KEX_ALGORITHMS {
        if reported.iter().any(|alg| alg.eq_ignore_ascii_case(known)) {
            result.push(known.to_owned());
        }
    }
    for alg in reported {
        if is_post_quantum_kex_algorithm(alg)
            && !result
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(alg))
        {
            result.push(alg.to_owned());
        }
    }
    result
}

/// Checks whether `ssh -Q key` includes `ssh-mldsa44-ed25519`.
pub(crate) fn parse_pq_key_supported(stdout: &str) -> bool {
    stdout
        .lines()
        .map(str::trim)
        .any(|line| line.eq_ignore_ascii_case(PQ_KEY_OPENSSH_NAME))
}

fn is_safe_algorithm_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 128
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_from_stderr_with_stdout_fallback() {
        assert_eq!(
            parse_version("OpenSSH_10.6p1, LibreSSL 3.3.6\nextra\n", "").as_deref(),
            Some("OpenSSH_10.6p1, LibreSSL 3.3.6")
        );
        assert_eq!(
            parse_version("\n  ", "OpenSSH_9.9p1, OpenSSL 3.2.0\n").as_deref(),
            Some("OpenSSH_9.9p1, OpenSSL 3.2.0")
        );
        assert_eq!(parse_version("", ""), None);
    }

    #[test]
    fn filters_and_orders_pq_kex_algorithms() {
        let output = "\
curve25519-sha256
mlkem768nistp256-sha256
sntrup761x25519-sha512@openssh.com
diffie-hellman-group14-sha256
sntrup761x25519-sha512
mlkem768x25519-sha256
mlkem1024x448-sha512
";
        assert_eq!(
            parse_pq_kex_algorithms(output),
            vec![
                "mlkem768x25519-sha256",
                "mlkem768nistp256-sha256",
                "sntrup761x25519-sha512",
                "sntrup761x25519-sha512@openssh.com",
                "mlkem1024x448-sha512",
            ]
        );
        assert!(
            parse_pq_kex_algorithms("curve25519-sha256\ndiffie-hellman-group14-sha256\n")
                .is_empty()
        );
    }

    #[test]
    fn identifies_pq_kex_and_key_support() {
        assert!(is_post_quantum_kex_algorithm("mlkem768x25519-sha256"));
        assert!(is_post_quantum_kex_algorithm("MLKEM768NISTP256-SHA256"));
        assert!(is_post_quantum_kex_algorithm(
            "sntrup761x25519-sha512@openssh.com"
        ));
        assert!(!is_post_quantum_kex_algorithm("curve25519-sha256"));
        assert!(!is_post_quantum_kex_algorithm("ecdh-sha2-nistp256"));

        assert!(parse_pq_key_supported(
            "ssh-ed25519\nssh-mldsa44-ed25519\nssh-rsa\n"
        ));
        assert!(!parse_pq_key_supported("ssh-ed25519\nssh-rsa\n"));
    }

    #[tokio::test]
    async fn missing_binary_degrades_gracefully() {
        let caps = probe("/nonexistent/todex-missing-ssh-binary").await;
        assert_eq!(caps, SshCapabilities::default());
        assert!(!caps.post_quantum_kex_supported);
        assert!(!caps.post_quantum_key_supported);
        assert_eq!(
            caps.supported_key_algorithms,
            vec!["ed25519", "rsa", "ecdsa"]
        );
    }
}
