#!/usr/bin/env bash
# One-click manager for todex-agentd on macOS, Linux, and WSL.
#
#   install.sh                Install the latest release (or update an existing install)
#   install.sh install        Same as above
#   install.sh update         Update an existing install to the latest release
#   install.sh uninstall      Stop the daemon and remove the installed binary
#                             (its login autostart entry is removed too)
#   install.sh status         Show installed version, latest release, and daemon state
#
# Options:
#   --version X.Y.Z   Install a specific release instead of the latest
#   --prefix DIR      Install directory (default: ~/.local/bin, or $TODEX_INSTALL_DIR)
#   --purge           With uninstall: also remove the data directory (~/.todex-agent)
#   --with-browser    With install/update: also download the agent browser's Chromium now
#   --yes             Skip confirmations (required for --purge without a terminal)
#   --help            Show this help
#
# The script also works when piped to a shell:
#   curl -fsSL https://raw.githubusercontent.com/youtonghy/TodeX_backend/main/install.sh | bash
#   curl -fsSL .../install.sh | bash -s -- uninstall --purge --yes
#
# All work happens inside main(), which runs only after the whole file has been
# read, so a truncated download cannot execute a partial script.

set -euo pipefail

REPO="${TODEX_REPO:-youtonghy/TodeX_backend}"
BIN_NAME="todex-agentd"
MAX_BINARY_BYTES=$((256 * 1024 * 1024))
MAX_SUMS_BYTES=$((1024 * 1024))
MAX_SIG_BYTES=1024

# The release signing key (ci/release-signing.pub.pem; a backend test keeps
# this copy identical). SHA256SUMS is trusted only once SHA256SUMS.sig, an
# Ed25519 signature over "todex-release-v1\0" + tag + "\0" + SHA256SUMS,
# verifies under it (docs/RELEASING.md).
RELEASE_SIGNING_KEY_PEM='-----BEGIN PUBLIC KEY-----
MCowBQYDK2VwAyEAdKUgyyGFfByhDCxXFpvqlEO09bcxzYudjsoH5ise5Z0=
-----END PUBLIC KEY-----'
# Releases up to this one were published before signing and have no
# SHA256SUMS.sig; only their checksum can be checked.
LAST_UNSIGNED_VERSION="2.3.6"
# Releases up to this one (v2.1.4..v2.3.6) generated a Linux systemd user unit
# without the `daemon-run` subcommand.
LAST_BROKEN_LINUX_AUTOSTART_VERSION="2.3.6"
# A throwaway key whose signature (tag v9.9.9, the vector the updater tests
# use) tells an OpenSSL that can verify Ed25519 from one that cannot.
OPENSSL_PROBE_KEY_PEM='-----BEGIN PUBLIC KEY-----
MCowBQYDK2VwAyEAsbGbf0A8YCNCbJ+lEI7FeayIGzTxCU/OPwBsaAx1GS4=
-----END PUBLIC KEY-----'

COMMAND=""
PIN_VERSION=""
PURGE=0
ASSUME_YES=0
WITH_BROWSER=0
ALLOW_UNVERIFIED=0
INSTALL_DIR=""
DATA_DIR=""
BIN_PATH=""
PLATFORM=""
WSL=0

# Removed by the EXIT trap, so failures never leave temp files or a held lock.
WORK_DIR=""
LOCK_DIR=""

# ---------- output helpers ----------

if [[ -t 1 ]]; then
    C_INFO=$'\033[36m'; C_OK=$'\033[32m'; C_WARN=$'\033[33m'; C_ERR=$'\033[31m'; C_RESET=$'\033[0m'
else
    C_INFO=""; C_OK=""; C_WARN=""; C_ERR=""; C_RESET=""
fi

info()  { printf '%s==>%s %s\n' "$C_INFO" "$C_RESET" "$*"; }
ok()    { printf '%s==>%s %s\n' "$C_OK" "$C_RESET" "$*"; }
warn()  { printf '%swarn:%s %s\n' "$C_WARN" "$C_RESET" "$*" >&2; }
die()   { printf '%serror:%s %s\n' "$C_ERR" "$C_RESET" "$*" >&2; exit 1; }

usage() {
    cat <<'EOF'
One-click manager for todex-agentd on macOS, Linux, and WSL.

  install.sh                Install the latest release (or update an existing install)
  install.sh install        Same as above
  install.sh update         Update an existing install to the latest release
  install.sh uninstall      Stop the daemon, remove the login autostart entry,
                            and remove the installed binary
  install.sh status         Show installed version, latest release, and daemon state

Options:
  --version X.Y.Z   Install a specific release instead of the latest
  --prefix DIR      Install directory (default: ~/.local/bin, or $TODEX_INSTALL_DIR)
  --purge           With uninstall: also remove the data directory (~/.todex-agent)
  --with-browser    With install/update: also download the agent browser's
                    Chromium now (otherwise it downloads on first use)
  --allow-unverified
                    Install even when the release signature cannot be checked
                    on this system (no OpenSSL 3 and no installed todex-agentd
                    that can verify); only the SHA-256 checksum is checked
  --yes             Skip confirmations (required for --purge without a terminal)
  --help            Show this help

Also works when piped: curl -fsSL <url>/install.sh | bash -s -- update
EOF
}

cleanup() {
    if [[ -n "$LOCK_DIR" ]]; then rm -rf "$LOCK_DIR"; fi
    if [[ -n "$WORK_DIR" ]]; then rm -rf "$WORK_DIR"; fi
}

# ---------- argument parsing ----------

parse_args() {
    while [[ $# -gt 0 ]]; do
        case "$1" in
            install|update|uninstall|status)
                [[ -z "$COMMAND" ]] || die "only one command may be given"
                COMMAND="$1" ;;
            --version)
                [[ $# -ge 2 ]] || die "--version requires a value"
                PIN_VERSION="${2#v}"; shift ;;
            --version=*) PIN_VERSION="${1#--version=}"; PIN_VERSION="${PIN_VERSION#v}" ;;
            --prefix)
                [[ $# -ge 2 && -n "$2" ]] || die "--prefix requires a value"
                INSTALL_DIR="$2"; shift ;;
            --prefix=*)
                INSTALL_DIR="${1#--prefix=}"
                [[ -n "$INSTALL_DIR" ]] || die "--prefix requires a value" ;;
            --purge) PURGE=1 ;;
            --with-browser) WITH_BROWSER=1 ;;
            --allow-unverified) ALLOW_UNVERIFIED=1 ;;
            --yes|-y) ASSUME_YES=1 ;;
            --help|-h) usage; exit 0 ;;
            *) die "unknown argument: $1 (try --help)" ;;
        esac
        shift
    done

    COMMAND="${COMMAND:-install}"

    if [[ "$PURGE" == 1 && "$COMMAND" != "uninstall" ]]; then
        die "--purge is only valid with uninstall"
    fi
    if [[ "$WITH_BROWSER" == 1 && "$COMMAND" != "install" && "$COMMAND" != "update" ]]; then
        die "--with-browser is only valid with install or update"
    fi
    [[ -z "$PIN_VERSION" ]] || [[ "$PIN_VERSION" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] \
        || die "--version must be a stable version like 1.2.3"
}

# ---------- paths ----------

# Expand a leading ~ and anchor relative paths at $PWD, as the daemon does.
absolute_path() {
    local path="$1"
    case "$path" in
        "~") path="$HOME" ;;
        "~/"*) path="$HOME/${path#"~/"}" ;;
    esac
    [[ "$path" == /* ]] || path="$PWD/${path#./}"
    while [[ "$path" == */ && "$path" != / ]]; do path="${path%/}"; done
    printf '%s\n' "$path"
}

# ---------- platform detection ----------

detect_platform() {
    local os arch
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Darwin)
            # A shell running under Rosetta reports x86_64 on Apple Silicon.
            if [[ "$arch" == arm64 || "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" == 1 ]]; then
                echo "macos-arm64"; return
            fi
            die "unsupported macOS architecture '$arch' (releases ship macos-arm64 only); build from source with: cargo build --release" ;;
        Linux)
            local label
            case "$arch" in
                x86_64) label="linux-x64-gnu" ;;
                aarch64|arm64)
                    # A 64-bit kernel can run a 32-bit userland (Raspberry Pi
                    # OS 32-bit), which cannot load the arm64 binary.
                    if [[ "$(getconf LONG_BIT 2>/dev/null || echo 64)" != 64 ]]; then
                        die "this Linux runs a 32-bit userland on a 64-bit ARM kernel; release binaries need a 64-bit (arm64) userland; build from source with: cargo build --release"
                    fi
                    label="linux-arm64-gnu" ;;
                *) die "unsupported Linux architecture '$arch' (releases ship linux-x64-gnu and linux-arm64-gnu); build from source with: cargo build --release" ;;
            esac
            if command -v ldd >/dev/null 2>&1; then
                # musl's ldd exits non-zero for --version, so capture instead of piping under pipefail.
                local libc
                libc="$(ldd --version 2>&1 || true)"
                if [[ "$libc" == *[Mm]usl* ]]; then
                    die "musl-based Linux is not supported by release binaries (glibc builds only); build from source with: cargo build --release"
                fi
            fi
            echo "$label"; return ;;
        *) die "unsupported operating system '$os'; on Windows use the windows-x64 or windows-arm64 release asset, or WSL" ;;
    esac
}

is_wsl() {
    [[ -n "${WSL_DISTRO_NAME:-}" ]] || grep -qi microsoft /proc/version 2>/dev/null
}

# ---------- dependency checks ----------

need_cmd() { command -v "$1" >/dev/null 2>&1 || die "missing required command: $1"; }

check_dependencies() {
    need_cmd curl
    need_cmd uname
    command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1 \
        || die "missing required command: sha256sum or shasum"
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

# ---------- version helpers ----------

installed_version() {
    [[ -x "$BIN_PATH" ]] || return 1
    local out
    out="$("$BIN_PATH" --version 2>/dev/null)" || return 1
    out="${out#"$BIN_NAME "}"
    [[ "$out" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || return 1
    echo "$out"
}

semver_gt() {
    # semver_gt A B -> true if A > B (strict numeric X.Y.Z only)
    local a b i
    IFS='.' read -ra a <<< "$1"
    IFS='.' read -ra b <<< "$2"
    for i in 0 1 2; do
        if (( 10#${a[i]:-0} > 10#${b[i]:-0} )); then return 0; fi
        if (( 10#${a[i]:-0} < 10#${b[i]:-0} )); then return 1; fi
    done
    return 1
}

latest_version() {
    local body tag
    body="$(curl -fsSL --proto '=https' --tlsv1.2 --max-time 15 \
        -H 'Accept: application/vnd.github+json' \
        -H "User-Agent: todex-agentd-installer" \
        "https://api.github.com/repos/$REPO/releases/latest")" \
        || die "could not query the latest GitHub release for $REPO (network error, or no public release exists yet)"
    tag="$(printf '%s' "$body" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n1)"
    [[ -n "$tag" ]] || die "could not parse the latest release tag for $REPO"
    tag="${tag#v}"
    [[ "$tag" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] \
        || die "latest release tag '$tag' is not a stable version"
    echo "$tag"
}

# ---------- daemon helpers ----------

daemon_running() {
    [[ -x "$BIN_PATH" ]] || return 1
    "$BIN_PATH" daemon status 2>/dev/null | grep -q '^Daemon running:'
}

# Returns non-zero if the daemon is still running afterwards; callers decide how to abort.
stop_daemon() {
    info "Stopping the running daemon"
    "$BIN_PATH" daemon stop || warn "daemon stop reported an error"
    ! daemon_running
}

start_daemon() {
    info "Starting the daemon"
    # The binary was just installed deliberately, so skip the startup self-update.
    # A pinned --version also keeps the daemon from updating itself in the
    # background; the latest release still updates once Agents are idle.
    local skip_update="TODEX_UPDATE_RELAUNCHED=1"
    if [[ -n "$PIN_VERSION" ]]; then skip_update="TODEX_AUTO_UPDATE=0"; fi
    env "$skip_update" "$BIN_PATH" daemon start \
        || warn "daemon start failed; check $DATA_DIR/logs/todex-agentd-daemon.log"
}

refresh_autostart() {
    local version="$1"
    [[ -x "$BIN_PATH" ]] || return 0
    # Prefer the binary's own refresh command (preserves unit args/PATH,
    # skips registrations owned by another install, and clears failing loops).
    if "$BIN_PATH" daemon autostart refresh --help >/dev/null 2>&1; then
        local out
        if out="$("$BIN_PATH" daemon autostart refresh --data-dir "$DATA_DIR" 2>&1)"; then
            case "$out" in
                "Autostart refreshed:"*)
                    info "Refreshed login autostart registration"
                    printf '%s\n' "$out"
                    ;;
            esac
        else
            warn "could not refresh login autostart: $out"
        fi
        return 0
    fi

    # Fallback for releases (2.4.0..2.5.6) before `daemon autostart refresh`:
    # repair an enabled Linux unit from 2.1.4..2.3.6 that omitted `daemon-run`.
    [[ "$PLATFORM" == linux-* ]] || return 0
    semver_gt "$version" "$LAST_BROKEN_LINUX_AUTOSTART_VERSION" || return 0
    "$BIN_PATH" daemon autostart status 2>/dev/null | grep -q '^Autostart enabled:' || return 0

    local unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
    local unit_file="$unit_dir/todex-agentd.service"
    [[ -f "$unit_file" ]] || return 0
    local exec_line
    exec_line="$(grep -E '^[[:space:]]*ExecStart=' "$unit_file" | tail -n1 || true)"
    [[ -n "$exec_line" ]] || return 0
    # Leave units that already name `daemon-run` or `serve`, or belong to another binary.
    if printf '%s\n' "$exec_line" | grep -Eq '(^|[[:space:]])"?(daemon-run|serve)"?([[:space:]]|$)'; then
        return 0
    fi
    case "$exec_line" in
        *"$BIN_PATH"*) ;;
        *) return 0 ;;
    esac

    info "Repairing outdated systemd user unit ($unit_file)"
    if "$BIN_PATH" daemon autostart enable --data-dir "$DATA_DIR" >/dev/null 2>&1; then
        if command -v systemctl >/dev/null 2>&1; then
            local state
            state="$(systemctl --user show -p ActiveState --value todex-agentd.service 2>/dev/null || true)"
            if [[ "$state" == "activating" ]]; then
                systemctl --user stop todex-agentd.service >/dev/null 2>&1 || true
                systemctl --user reset-failed todex-agentd.service >/dev/null 2>&1 || true
            elif [[ "$state" == "failed" ]]; then
                systemctl --user reset-failed todex-agentd.service >/dev/null 2>&1 || true
            fi
        fi
    else
        warn "could not repair $unit_file; run '$BIN_PATH daemon autostart enable' manually"
    fi
}

# ---------- download & install ----------

download() {
    local url="$1" dest="$2" max_bytes="$3" progress="-sS"
    # A compact bar on terminals; no meter spam in logs or CI.
    if [[ -t 2 ]]; then progress="--progress-bar"; fi
    curl -fL "$progress" --proto '=https' --tlsv1.2 --max-time 300 --max-filesize "$max_bytes" \
        -H "User-Agent: todex-agentd-installer" \
        -o "$dest" "$url" \
        || die "download failed: $url"
    local size
    size="$(wc -c < "$dest" | tr -d ' ')"
    [[ "$size" -le "$max_bytes" ]] || die "downloaded file exceeds the size limit ($url)"
}

# The bytes a release signature covers: "todex-release-v1\0" tag "\0" manifest.
signed_message() {
    local tag="$1" manifest="$2" out="$3"
    printf 'todex-release-v1\0%s\0' "$tag" > "$out"
    cat "$manifest" >> "$out"
}

# Whether openssl can check Ed25519 signatures (OpenSSL 3; macOS ships
# LibreSSL, which cannot): it must accept a known-good signature.
openssl_can_verify() {
    command -v openssl >/dev/null 2>&1 || return 1
    [[ "$(openssl version 2>/dev/null)" == "OpenSSL 3."* ]] || return 1
    local probe="$WORK_DIR/probe"
    mkdir -p "$probe"
    printf '%s\n' "$OPENSSL_PROBE_KEY_PEM" > "$probe/key.pem"
    printf 'abc  todex-agentd-v9.9.9-linux-x64.bin\n' > "$probe/SHA256SUMS"
    signed_message "v9.9.9" "$probe/SHA256SUMS" "$probe/message"
    printf '%s' '4SRLsnVHZxYTNojV198uqeFn4WpPsHoU80dxwxE6LKW5MKIw/iBpfpkP2rgd0pQEIA3sVu/ymr6zb+xiZrykCg==' \
        | openssl base64 -d -A > "$probe/sig" 2>/dev/null || return 1
    openssl pkeyutl -verify -pubin -inkey "$probe/key.pem" -rawin \
        -in "$probe/message" -sigfile "$probe/sig" >/dev/null 2>&1
}

# Requires SHA256SUMS.sig to verify under the release key, before the binary
# is downloaded. Releases up to $LAST_UNSIGNED_VERSION were never signed.
verify_release_signature() {
    local version="$1" base="$2"
    if ! semver_gt "$version" "$LAST_UNSIGNED_VERSION"; then
        warn "v$version was published before releases were signed; only its SHA-256 checksum can be checked"
        return 0
    fi
    local sums="$WORK_DIR/SHA256SUMS" sig="$WORK_DIR/SHA256SUMS.sig" status=0
    download "$base/SHA256SUMS.sig" "$sig" "$MAX_SIG_BYTES"
    info "Verifying the release signature"
    # An installed todex-agentd checks with the keys it already trusts.
    if [[ -x "$BIN_PATH" ]] && "$BIN_PATH" verify-release --help >/dev/null 2>&1; then
        "$BIN_PATH" verify-release --tag "v$version" --manifest "$sums" --signature "$sig" || status=$?
        case "$status" in
            0) return 0 ;;
            3) die "SHA256SUMS.sig for v$version is not signed by the TodeX release key; refusing to install" ;;
            *) warn "the installed $BIN_NAME could not check the signature; trying OpenSSL" ;;
        esac
    fi
    if openssl_can_verify; then
        printf '%s\n' "$RELEASE_SIGNING_KEY_PEM" > "$WORK_DIR/release-key.pem"
        signed_message "v$version" "$sums" "$WORK_DIR/signed-message"
        openssl pkeyutl -verify -pubin -inkey "$WORK_DIR/release-key.pem" -rawin \
            -in "$WORK_DIR/signed-message" -sigfile "$sig" >/dev/null 2>&1 \
            || die "SHA256SUMS.sig for v$version is not signed by the TodeX release key; refusing to install"
        return 0
    fi
    if [[ "$ALLOW_UNVERIFIED" == 1 ]]; then
        warn "cannot check the release signature on this system; --allow-unverified: relying on the SHA-256 checksum alone"
        return 0
    fi
    die "cannot check the release signature: this system has no OpenSSL 3 (macOS ships LibreSSL, which cannot). Install it (e.g. brew install openssl@3, then put it first on PATH) and retry, or rerun with --allow-unverified to rely on the SHA-256 checksum alone"
}

# Download and verify a release into WORK_DIR without touching the install.
fetch_release() {
    local version="$1"
    local asset="${BIN_NAME}-v${version}-${PLATFORM}.bin"
    local base="https://github.com/$REPO/releases/download/v${version}"
    WORK_DIR="$(mktemp -d)"
    local bin="$WORK_DIR/$BIN_NAME"

    info "Downloading $asset"
    download "$base/SHA256SUMS" "$WORK_DIR/SHA256SUMS" "$MAX_SUMS_BYTES"
    verify_release_signature "$version" "$base"
    download "$base/$asset" "$bin" "$MAX_BINARY_BYTES"

    info "Verifying SHA-256 checksum"
    local expected actual
    expected="$(awk -v f="$asset" '
        { name = $NF; sub(/^\*/, "", name); if (name == f) { n++; hash = $1 } }
        END { if (n == 1) print hash }' "$WORK_DIR/SHA256SUMS")"
    [[ -n "$expected" ]] || die "SHA256SUMS does not list $asset exactly once; refusing to install"
    actual="$(sha256_of "$bin")"
    [[ "$actual" == "$expected" ]] || die "checksum mismatch for $asset (expected $expected, got $actual)"

    chmod 755 "$bin"
    local reported errors
    reported="$("$bin" --version 2>"$WORK_DIR/version.err" || true)"
    if [[ "$reported" != "$BIN_NAME $version" ]]; then
        errors="$(cat "$WORK_DIR/version.err")"
        if [[ "$errors" == *GLIBC_* ]]; then
            die "the $PLATFORM build needs a newer glibc than this system provides; build from source with: cargo build --release"$'\n'"$errors"
        fi
        die "downloaded binary reports '$reported', expected '$BIN_NAME $version'${errors:+$'\n'$errors}"
    fi
}

# Shares the built-in updater's lock so the two never replace the binary concurrently.
acquire_lock() {
    local lock="$BIN_PATH.update-lock"
    if ! mkdir "$lock" 2>/dev/null; then
        [[ -e "$lock" ]] || die "cannot write to $INSTALL_DIR"
        die "another update holds $lock; if none is running, remove that directory and retry"
    fi
    LOCK_DIR="$lock"
}

release_lock() {
    rm -rf "$LOCK_DIR"
    LOCK_DIR=""
}

# Keep only the newest rollback copy (ours or the built-in updater's).
prune_backups() {
    local keep="$1" old
    for old in "$BIN_PATH".previous-*; do
        [[ -e "$old" && "$old" != "$keep" ]] || continue
        rm -f "$old"
    done
}

# Like the built-in updater: hard-link the old binary as the rollback copy, then
# rename the staged file over the installed path, which therefore never goes missing.
replace_binary() {
    local staged="$1" backup=""
    if [[ -e "$BIN_PATH" ]]; then
        backup="$BIN_PATH.previous-$(date +%Y%m%d%H%M%S)-$$"
        ln "$BIN_PATH" "$backup" 2>/dev/null || cp -p "$BIN_PATH" "$backup" \
            || die "cannot back up $BIN_PATH; nothing was changed"
    fi
    if ! mv -f "$staged" "$BIN_PATH"; then
        if [[ -n "$backup" ]]; then rm -f "$backup"; fi
        return 1
    fi
    if [[ -n "$backup" ]]; then
        prune_backups "$backup"
        info "Previous binary saved to $backup"
    fi
}

check_path() {
    case ":$PATH:" in
        *":$INSTALL_DIR:"*|*":$INSTALL_DIR/:"*) ;;
        *)
            warn "$INSTALL_DIR is not in your PATH"
            printf '  Add it with:  export PATH="%s:$PATH"\n' "$INSTALL_DIR" >&2 ;;
    esac
}

confirm() {
    local prompt="$1" reply
    if [[ "$ASSUME_YES" == 1 ]]; then return 0; fi
    # When piped, stdin is the script itself, so ask the terminal directly.
    if ! { : </dev/tty; } 2>/dev/null; then
        warn "no terminal available to confirm; re-run with --yes to proceed"
        return 1
    fi
    printf '%s%s [y/N]%s ' "$C_WARN" "$prompt" "$C_RESET" >&2
    read -r reply </dev/tty || return 1
    [[ "$reply" =~ ^[Yy]$ ]]
}

# The daemon follows a data_dir key in the default directory's config.toml
# (only when TODEX_AGENTD_DATA_DIR is unset). Print a target outside DATA_DIR, if any.
redirected_data_dir() {
    [[ -z "${TODEX_AGENTD_DATA_DIR:-}" && -f "$DATA_DIR/config.toml" ]] || return 0
    local raw target
    raw="$(awk -v sq="'" '
        /^[[:space:]]*\[/ { exit }
        /^[[:space:]]*data_dir[[:space:]]*=/ {
            v = $0; sub(/^[^=]*=[[:space:]]*/, "", v); q = substr(v, 1, 1)
            if (q == "\"" || q == sq) { v = substr(v, 2); i = index(v, q); if (i) print substr(v, 1, i - 1) }
            exit
        }' "$DATA_DIR/config.toml")"
    [[ -n "$raw" ]] || return 0
    case "$raw" in
        "~"|"~/"*|/*) target="$(absolute_path "$raw")" ;;
        *) target="$(absolute_path "$DATA_DIR/$raw")" ;;
    esac
    case "$target/" in
        "$DATA_DIR"/*) ;;
        *) printf '%s\n' "$target" ;;
    esac
}

purge_data_dir() {
    local home redirected
    home="$(absolute_path "$HOME")"
    case "$home/" in
        "$DATA_DIR"/*) die "refusing to delete $DATA_DIR because it contains your home directory; check TODEX_AGENTD_DATA_DIR" ;;
    esac
    [[ "$DATA_DIR" != / ]] || die "refusing to delete /; check TODEX_AGENTD_DATA_DIR"

    redirected="$(redirected_data_dir)"
    if [[ -n "$redirected" ]]; then
        warn "$DATA_DIR/config.toml redirects data_dir to $redirected; --purge does not remove that directory, delete it manually after checking its contents"
    fi
    if confirm "Permanently delete the data directory $DATA_DIR (conversations, devices, config)?"; then
        rm -rf "$DATA_DIR"
        ok "Removed $DATA_DIR"
    else
        info "Kept $DATA_DIR"
    fi
}

# ---------- commands ----------

cmd_install() {
    local current target
    current="$(installed_version || true)"
    target="$PIN_VERSION"
    if [[ -z "$target" ]]; then
        info "Checking the latest release"
        target="$(latest_version)"
    fi

    if [[ -n "$current" ]]; then
        if [[ "$current" == "$target" ]]; then
            ok "$BIN_NAME $current is already installed and up to date ($BIN_PATH)"
            refresh_autostart "$current"
            return
        fi
        if semver_gt "$current" "$target" && [[ -z "$PIN_VERSION" ]]; then
            ok "Installed version $current is newer than the latest release $target; nothing to do"
            refresh_autostart "$current"
            return
        fi
        info "Updating $BIN_NAME $current -> $target"
    else
        if [[ -e "$BIN_PATH" ]]; then
            warn "Existing binary at $BIN_PATH does not report a stable release version; replacing it"
        fi
        info "Installing $BIN_NAME $target"
    fi

    # Nothing on disk or in the running daemon changes until the release is verified.
    fetch_release "$target"

    mkdir -p "$INSTALL_DIR"
    acquire_lock
    local staged="$LOCK_DIR/new"
    cp "$WORK_DIR/$BIN_NAME" "$staged"
    chmod 755 "$staged"

    local was_running=0
    if daemon_running; then
        was_running=1
        stop_daemon || die "could not stop the running daemon; $BIN_PATH was left unchanged"
    fi
    if ! replace_binary "$staged"; then
        if [[ "$was_running" == 1 ]]; then start_daemon; fi
        die "could not install $BIN_PATH; the previous binary is unchanged"
    fi
    release_lock

    ok "Installed $BIN_NAME $target to $BIN_PATH"
    check_path
    refresh_autostart "$target"
    if [[ "$was_running" == 1 ]]; then start_daemon; fi
    if [[ -n "$PIN_VERSION" ]]; then
        info "serve, tui, and daemon start update to the latest release on launch; set TODEX_AUTO_UPDATE=0 to stay on $target"
    fi
    if [[ -z "$current" ]]; then
        printf '\nNext steps:\n'
        printf '  %s tui            # interactive daemon controller\n' "$BIN_NAME"
        printf '  %s daemon start   # run in the background\n' "$BIN_NAME"
        printf '  %s serve          # run in the foreground\n' "$BIN_NAME"
    fi
}

cmd_update() {
    [[ -x "$BIN_PATH" ]] || die "$BIN_NAME is not installed at $BIN_PATH; run the install command first"
    cmd_install
}

cmd_uninstall() {
    local found=0

    if [[ -e "$BIN_PATH" ]]; then
        found=1
        acquire_lock
        # A leftover launchd/systemd entry would try to start a deleted binary.
        "$BIN_PATH" daemon autostart disable >/dev/null 2>&1 || true
        if daemon_running; then
            stop_daemon || die "could not stop the running daemon; stop it manually, then retry"
        fi
        # Also drop rollback copies left by updates.
        rm -f "$BIN_PATH" "$BIN_PATH".previous-*
        release_lock
        ok "Removed $BIN_PATH"
    fi

    if [[ -d "$DATA_DIR" ]]; then
        found=1
        if [[ "$PURGE" == 1 ]]; then
            purge_data_dir
        else
            info "Data directory kept at $DATA_DIR (use uninstall --purge to remove it)"
        fi
    fi

    [[ "$found" == 1 ]] || warn "Nothing to uninstall: $BIN_PATH not found"
}

cmd_status() {
    local current latest=""
    current="$(installed_version || true)"
    printf 'Install dir : %s\n' "$INSTALL_DIR"
    printf 'Binary      : %s\n' "$BIN_PATH"
    printf 'Platform    : %s%s\n' "$PLATFORM" "$([[ "$WSL" == 1 ]] && echo ' (WSL)')"
    if [[ -n "$current" ]]; then
        printf 'Installed   : %s\n' "$current"
    elif [[ -e "$BIN_PATH" ]]; then
        printf 'Installed   : %s\n' "$("$BIN_PATH" --version 2>/dev/null || echo 'unrecognized binary')"
    else
        printf 'Installed   : not installed\n'
    fi
    if latest="$(latest_version 2>/dev/null)"; then
        printf 'Latest      : %s\n' "$latest"
        if [[ -n "$current" ]] && semver_gt "$latest" "$current"; then
            printf 'Update      : %s -> %s available\n' "$current" "$latest"
        fi
    else
        printf 'Latest      : unavailable (no public release or network error)\n'
    fi
    if daemon_running; then
        "$BIN_PATH" daemon status || true
    else
        printf 'Daemon      : not running\n'
    fi
    if [[ -x "$BIN_PATH" ]]; then
        printf 'Autostart   : %s\n' \
            "$("$BIN_PATH" daemon autostart status 2>/dev/null | sed -n 's/^Autostart //p' | head -n1 || true)"
    fi
    printf 'Data dir    : %s\n' "$DATA_DIR"
}

# The agent browser's pinned Chromium (verified by the daemon binary).
install_browser() {
    [[ "$WITH_BROWSER" == 1 ]] || return 0
    info "Downloading the agent browser (Chromium)"
    "$BIN_PATH" browser install --data-dir "$DATA_DIR" \
        || warn "Chromium could not be installed now; it downloads on first use"
}

main() {
    parse_args "$@"
    : "${HOME:?HOME must be set}"

    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM

    INSTALL_DIR="$(absolute_path "${INSTALL_DIR:-${TODEX_INSTALL_DIR:-$HOME/.local/bin}}")"
    DATA_DIR="$(absolute_path "${TODEX_AGENTD_DATA_DIR:-$HOME/.todex-agent}")"
    BIN_PATH="$INSTALL_DIR/$BIN_NAME"

    check_dependencies
    PLATFORM="$(detect_platform)"
    if [[ "$PLATFORM" == linux-* ]] && is_wsl; then
        WSL=1
        info "WSL detected; using the $PLATFORM build"
    fi

    case "$COMMAND" in
        install)   cmd_install; install_browser ;;
        update)    cmd_update; install_browser ;;
        uninstall) cmd_uninstall ;;
        status)    cmd_status ;;
    esac
}

main "$@"
