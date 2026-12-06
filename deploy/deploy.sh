#!/usr/bin/env bash
set -euo pipefail

# Build Kainote, start the daemon on this computer, and install Kainote on a reMarkable 1.
#
# Usage:
#   ./deploy/deploy.sh --check              # check everything, change nothing
#   ./deploy/deploy.sh                      # deploy over USB (tablet at 10.11.99.1)
#   ./deploy/deploy.sh 192.168.1.50         # deploy over Wi-Fi to that tablet address
#   ./deploy/deploy.sh --tablet-only [ip]   # the daemon runs elsewhere (Raspberry Pi, VPS):
#                                           # install only the tablet app; needs
#                                           # KAINOTE_SERVER_OVERRIDE and KAINOTE_DAEMON_SSH.
#                                           # See docs/self-hosting.md.
#
# Environment overrides:
#   RM1_HOST                 tablet address (same as the positional argument)
#   KAINOTE_CONFIG           daemon config (default ~/.kainote/config.toml)
#   KAINOTE_SERVER_OVERRIDE  exact comma-separated daemon URLs for the tablet to try
#   KAINOTE_CLOUD_URL        extra HTTPS URL appended to the list (a tunnel or relay you run)
#   KAINOTE_DAEMON_SSH       with --tablet-only: user@host of the daemon machine; its auth_token
#                            is read from there over SSH and never printed
#   KAINOTE_ALLOW_ANY_MODEL  set to 1 to skip the "is this a reMarkable 1" check (not recommended)
#
# What it changes on the tablet (all undone by ./deploy/rollback.sh):
#   /home/root/kainote-device, /home/root/kainote-boot.sh, /home/root/reinstall-kainote.sh,
#   /home/root/.kainote-persist/ (0700), /etc/kainote.env (0600),
#   /etc/systemd/system/kainote*.service; disables xochitl.service and rm-sync.service.

CHECK_ONLY=0
TABLET_ONLY=0
POSITIONAL=""
for arg in "$@"; do
  case "${arg}" in
    --check) CHECK_ONLY=1 ;;
    --tablet-only) TABLET_ONLY=1 ;;
    -h|--help) sed -n '3,28p' "$0"; exit 0 ;;
    *) POSITIONAL="${arg}" ;;
  esac
done

export PATH="$HOME/.cargo/bin:$PATH"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${REPO_ROOT}"

RM1_HOST="${POSITIONAL:-${RM1_HOST:-10.11.99.1}}"
CONFIG_PATH="${KAINOTE_CONFIG:-$HOME/.kainote/config.toml}"
TARGET="armv7-unknown-linux-musleabihf"
HOST_DAEMON_BIN="target/release/kainote-daemon"
DEVICE_BIN_PATH="target/${TARGET}/release/kainote-device"
SSH_PROBE=(-o BatchMode=yes -o ConnectTimeout=6 -o StrictHostKeyChecking=accept-new)

FAILED=0
ok()   { echo "  ok    $*"; }
warn() { echo "  warn  $*"; }
fail() { echo "  FAIL  $*"; FAILED=1; }

# ---------------------------------------------------------------------------
# Preflight: every check runs, then we stop if any failed.
# ---------------------------------------------------------------------------
echo "==> Checking this computer"
for tool in cargo rustup ssh scp clang; do
  if command -v "${tool}" >/dev/null 2>&1; then ok "${tool} found"; else fail "${tool} not found"; fi
done
if command -v rustup >/dev/null 2>&1; then
  if rustup target list --installed 2>/dev/null | grep -qx "${TARGET}"; then
    ok "Rust target ${TARGET} installed"
  else
    fail "Rust target ${TARGET} missing. Fix: rustup target add ${TARGET}"
  fi
fi
if [[ "${TABLET_ONLY}" -eq 1 ]]; then
  echo "==> Checking the daemon machine (--tablet-only)"
  if [[ -z "${KAINOTE_SERVER_OVERRIDE:-}" ]]; then
    fail "KAINOTE_SERVER_OVERRIDE is not set. Set it to the daemon URL(s) the tablet should use,
          e.g. KAINOTE_SERVER_OVERRIDE=http://raspberrypi.local:8787 or https://kainote.example.com"
  else
    IFS=',' read -r -a SERVER_URLS <<< "${KAINOTE_SERVER_OVERRIDE}"
    for url in "${SERVER_URLS[@]}"; do
      if curl -fsS --max-time 6 "${url%/}/health" >/dev/null 2>&1; then
        ok "daemon answers at ${url}"
      else
        warn "no answer from ${url}/health from this computer (fine only if just the tablet can reach it)"
      fi
    done
  fi
  if [[ -z "${KAINOTE_DAEMON_SSH:-}" ]]; then
    fail "KAINOTE_DAEMON_SSH is not set. Set it to user@host of the daemon machine, e.g. pi@raspberrypi.local"
  elif ssh "${SSH_PROBE[@]}" "${KAINOTE_DAEMON_SSH}" true 2>/dev/null; then
    ok "SSH to ${KAINOTE_DAEMON_SSH} works"
  else
    fail "cannot SSH to ${KAINOTE_DAEMON_SSH} with a key. Fix: ssh-copy-id ${KAINOTE_DAEMON_SSH}"
  fi
else
  if [[ "$(uname -s)" == "Linux" ]]; then
    if command -v systemctl >/dev/null 2>&1; then
      ok "systemctl found (install-service sets up a systemd user service)"
    else
      warn "systemctl not found: start the daemon yourself with './${HOST_DAEMON_BIN} serve'"
    fi
  elif [[ "$(uname -s)" != "Darwin" ]]; then
    warn "Not macOS or Linux: the daemon may build, but start it yourself with './${HOST_DAEMON_BIN} serve'"
  fi
  if command -v claude >/dev/null 2>&1; then
    ok "claude CLI found (used by the default bot)"
  else
    warn "claude CLI not found: AI replies and the reader need a bot in [bots.*] of ${CONFIG_PATH}"
  fi
fi

echo "==> Checking the tablet at root@${RM1_HOST}"
if ssh "${SSH_PROBE[@]}" "root@${RM1_HOST}" true 2>/dev/null; then
  ok "SSH with key login works"
  MODEL="$(ssh "${SSH_PROBE[@]}" "root@${RM1_HOST}" 'cat /sys/devices/soc0/machine 2>/dev/null' || true)"
  FIRMWARE="$(ssh "${SSH_PROBE[@]}" "root@${RM1_HOST}" \
    "sed -n 's/^REMARKABLE_RELEASE_VERSION=//p' /usr/share/remarkable/update.conf 2>/dev/null" || true)"
  FREE_KB="$(ssh "${SSH_PROBE[@]}" "root@${RM1_HOST}" "df -k /home | awk 'NR==2 {print \$4}'" || echo 0)"
  case "${MODEL}" in
    *"reMarkable 1"*) ok "model: ${MODEL}" ;;
    *)
      if [[ "${KAINOTE_ALLOW_ANY_MODEL:-0}" == "1" ]]; then
        warn "model '${MODEL:-unknown}' is not a reMarkable 1; continuing because KAINOTE_ALLOW_ANY_MODEL=1"
      else
        fail "model '${MODEL:-unknown}' is not a reMarkable 1. Kainote drives the rM1 display directly and does not support other models."
      fi
      ;;
  esac
  if [[ -n "${FIRMWARE}" ]]; then ok "firmware: ${FIRMWARE} (Kainote is tested on 3.29.1)"; else warn "firmware version unknown"; fi
  if [[ "${FREE_KB:-0}" -ge 20480 ]]; then ok "free space on /home: $((FREE_KB / 1024)) MB"; else fail "less than 20 MB free on /home"; fi
else
  fail "cannot SSH to root@${RM1_HOST} with a key. See 'Connect your reMarkable' in README.md:
          1. Connect the tablet by USB (it is then 10.11.99.1), or pass its Wi-Fi address.
          2. Find the root password on the tablet: Settings > Help > Copyrights and licenses (GPLv3 Compliance).
          3. Run once, typing that password yourself: ssh-copy-id root@${RM1_HOST}"
fi

if [[ "${FAILED}" -ne 0 ]]; then
  echo "==> Preflight failed. Nothing was changed."
  exit 1
fi
if [[ "${CHECK_ONLY}" -eq 1 ]]; then
  echo "==> All checks passed. Nothing was changed (--check)."
  exit 0
fi

# ---------------------------------------------------------------------------
# Step 1: build and start the daemon on this computer
# ---------------------------------------------------------------------------
extract_auth_token() {
  [[ -f "$1" ]] || return 0
  sed -nE \
    -e 's/^[[:space:]]*auth_token[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' \
    -e "s/^[[:space:]]*auth_token[[:space:]]*=[[:space:]]*'([^']+)'.*/\1/p" \
    "$1" | head -n 1
}

if [[ "${TABLET_ONLY}" -eq 1 ]]; then
  echo "==> [1/4] Skipping the local daemon (--tablet-only); reading auth_token from ${KAINOTE_DAEMON_SSH}"
  # The remote shell expands ~; the token comes back over SSH and is never printed.
  AUTH_TOKEN="$(ssh "${SSH_PROBE[@]}" "${KAINOTE_DAEMON_SSH}" \
    "sed -nE 's/^[[:space:]]*auth_token[[:space:]]*=[[:space:]]*\"([^\"]+)\".*/\\1/p' \${KAINOTE_DATA_DIR:-\$HOME/.kainote}/config.toml | head -n 1" || true)"
  if [[ -z "${AUTH_TOKEN}" ]]; then
    echo "ERROR: no auth_token in ~/.kainote/config.toml on ${KAINOTE_DAEMON_SSH}." >&2
    echo "       Install and start the daemon there first (docs/self-hosting.md)." >&2
    exit 1
  fi
else
echo "==> [1/4] Building kainote-daemon (release)"
cargo build --release -p kainote-daemon

if [[ "$(uname -s)" == "Darwin" ]]; then
  PLIST_PATH="${HOME}/Library/LaunchAgents/com.kainote.daemon.plist"
  if [[ ! -f "${PLIST_PATH}" ]]; then
    echo "==> Installing the daemon as a LaunchAgent (starts at login, listens on port 8787)"
    "./${HOST_DAEMON_BIN}" install-service
  else
    PLIST_BIN="$(/usr/libexec/PlistBuddy -c "Print :ProgramArguments:0" "${PLIST_PATH}" 2>/dev/null || true)"
    ABS_HOST_BIN="${REPO_ROOT}/${HOST_DAEMON_BIN}"
    if [[ -n "${PLIST_BIN}" && "${PLIST_BIN}" != "${ABS_HOST_BIN}" ]]; then
      echo "==> Updating the LaunchAgent binary at ${PLIST_BIN}"
      mkdir -p "$(dirname "${PLIST_BIN}")"
      cp "${ABS_HOST_BIN}" "${PLIST_BIN}.new"
      chmod +x "${PLIST_BIN}.new"
      mv "${PLIST_BIN}.new" "${PLIST_BIN}"
    fi
    echo "==> Restarting the daemon"
    if ! launchctl kickstart -k "gui/$(id -u)/com.kainote.daemon" 2>/dev/null; then
      launchctl bootstrap "gui/$(id -u)" "${PLIST_PATH}" 2>/dev/null || true
      launchctl kickstart -k "gui/$(id -u)/com.kainote.daemon" 2>/dev/null || true
    fi
  fi
  sleep 1
elif [[ "$(uname -s)" == "Linux" ]] && command -v systemctl >/dev/null 2>&1; then
  echo "==> Installing or restarting the daemon as a systemd user service (listens on port 8787)"
  "./${HOST_DAEMON_BIN}" install-service
  sleep 1
else
  echo "==> Start the daemon yourself on this machine: ./${HOST_DAEMON_BIN} serve"
fi

AUTH_TOKEN="$(extract_auth_token "${CONFIG_PATH}")"
if [[ -z "${AUTH_TOKEN}" ]]; then
  # Any daemon command creates the config with a fresh random auth_token (file mode 0600).
  "./${HOST_DAEMON_BIN}" backup >/dev/null
  AUTH_TOKEN="$(extract_auth_token "${CONFIG_PATH}")"
fi
if [[ -z "${AUTH_TOKEN}" ]]; then
  echo "ERROR: no auth_token in ${CONFIG_PATH}." >&2
  exit 1
fi
echo "==> Using the auth_token from ${CONFIG_PATH} (${#AUTH_TOKEN} characters, not shown)"
fi

# ---------------------------------------------------------------------------
# Step 2: addresses the tablet will try, in order
# ---------------------------------------------------------------------------
LAN_IP=""
if [[ "$(uname -s)" == "Darwin" ]]; then
  LAN_IP="$(ipconfig getifaddr en0 2>/dev/null || ipconfig getifaddr en1 2>/dev/null || true)"
elif command -v hostname >/dev/null 2>&1; then
  LAN_IP="$(hostname -I 2>/dev/null | awk '{print $1}' || true)"
fi
LAN_IP="${LAN_IP//[[:space:]]/}"

if [[ -n "${KAINOTE_SERVER_OVERRIDE:-}" ]]; then
  KAINOTE_SERVER="${KAINOTE_SERVER_OVERRIDE}"
else
  KAINOTE_SERVER="http://10.11.99.2:8787"   # this computer, as seen over USB
  if [[ -n "${LAN_IP}" && "${LAN_IP}" != "10.11.99.2" ]]; then
    KAINOTE_SERVER="${KAINOTE_SERVER},http://${LAN_IP}:8787"   # this computer on Wi-Fi, right now
  fi
  if [[ -n "${KAINOTE_CLOUD_URL:-}" ]]; then
    KAINOTE_SERVER="${KAINOTE_SERVER},${KAINOTE_CLOUD_URL}"
  fi
fi
echo "==> [2/4] The tablet will try: ${KAINOTE_SERVER}"

# ---------------------------------------------------------------------------
# Step 3: cross-compile the tablet app (static ARMv7 binary)
# ---------------------------------------------------------------------------
echo "==> [3/4] Building kainote-device for the reMarkable 1"
cargo build --release --target "${TARGET}" -p kainote-device --no-default-features --features rm1
ls -lh "${DEVICE_BIN_PATH}"

# ---------------------------------------------------------------------------
# Step 4: install on the tablet
# ---------------------------------------------------------------------------
echo "==> [4/4] Installing on root@${RM1_HOST}"
SSH_CTL="/tmp/kainote-ssh-$$"
SSH_OPTS=(-o ControlMaster=auto -o "ControlPath=${SSH_CTL}" -o ControlPersist=30s -o BatchMode=yes)
cleanup_ssh() {
  ssh -O exit -o "ControlPath=${SSH_CTL}" "root@${RM1_HOST}" >/dev/null 2>&1 || true
  rm -f "${SSH_CTL}"
}
trap cleanup_ssh EXIT

ssh "${SSH_OPTS[@]}" "root@${RM1_HOST}" "umask 077 && mkdir -p /home/root/.kainote-persist && chmod 700 /home/root/.kainote-persist"

# Sent over stdin, so the token never appears in output or in a process list.
printf 'KAINOTE_SERVER="%s"\nKAINOTE_TOKEN="%s"\n' "${KAINOTE_SERVER}" "${AUTH_TOKEN}" | \
  ssh "${SSH_OPTS[@]}" "root@${RM1_HOST}" \
    "umask 077 && cat > /home/root/.kainote-persist/kainote.env && cp /home/root/.kainote-persist/kainote.env /etc/kainote.env && chmod 600 /home/root/.kainote-persist/kainote.env /etc/kainote.env"

scp "${SSH_OPTS[@]}" "${DEVICE_BIN_PATH}" "root@${RM1_HOST}:/home/root/kainote-device.new"
scp "${SSH_OPTS[@]}" deploy/reinstall-kainote.sh deploy/kainote-boot.sh "root@${RM1_HOST}:/home/root/"
scp "${SSH_OPTS[@]}" deploy/kainote.service deploy/kainote-hotkey.service deploy/kainote-launcher.service \
  "root@${RM1_HOST}:/home/root/.kainote-persist/"
scp "${SSH_OPTS[@]}" deploy/kainote.service deploy/kainote-hotkey.service deploy/kainote-launcher.service \
  "root@${RM1_HOST}:/etc/systemd/system/"

ssh "${SSH_OPTS[@]}" "root@${RM1_HOST}" bash -s <<'EOF'
set -euo pipefail
systemctl stop kainote.service kainote-hotkey.service 2>/dev/null || true
mv /home/root/kainote-device.new /home/root/kainote-device
chmod 755 /home/root/kainote-device /home/root/kainote-boot.sh
chmod 700 /home/root/reinstall-kainote.sh
chmod 644 /etc/systemd/system/kainote.service /etc/systemd/system/kainote-hotkey.service /etc/systemd/system/kainote-launcher.service

systemctl daemon-reload
systemctl disable xochitl.service rm-sync.service 2>/dev/null || true
systemctl stop xochitl.service 2>/dev/null || true
systemctl enable kainote-launcher.service kainote-hotkey.service
systemctl restart kainote-hotkey.service
systemctl restart kainote.service
systemctl is-active kainote.service
EOF

echo "==> Done. Kainote is running on the tablet."
echo "    Switch between Kainote and the stock software at any time: hold Left + Right."
echo "    Go back to stock for good:       ./deploy/rollback.sh ${RM1_HOST}"
echo "    After a reMarkable OS update:    ssh root@${RM1_HOST} /home/root/reinstall-kainote.sh"
