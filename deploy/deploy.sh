#!/usr/bin/env bash
set -euo pipefail

# Unified host + reMarkable 1 deploy script:
#   1. Builds & reloads host kainote-daemon (populating auth_token in ~/.kainote/config.toml)
#   2. Discovers multi-endpoint failover URLs (USB -> Mac.fritz.box -> LAN IP -> Cloud)
#   3. Cross-compiles static ARMv7 musl kainote-device binary
#   4. Provisions /home/root/.kainote-persist/, /etc/kainote.env (0600),
#      /home/root/reinstall-kainote.sh (0700), and systemd units on reMarkable 1
#
# Usage:
#   ./deploy/deploy.sh                      # defaults to RM1_HOST=192.168.178.113
#   ./deploy/deploy.sh 10.11.99.1           # positional host override (e.g. USB)
#   RM1_HOST=10.11.99.1 ./deploy/deploy.sh  # env host override

export PATH="$HOME/.cargo/bin:$PATH"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${REPO_ROOT}"

if [[ $# -ge 1 && -n "${1}" ]]; then
  RM1_HOST="${1}"
else
  RM1_HOST="${RM1_HOST:-192.168.178.113}"
fi

CONFIG_PATH="${KAINOTE_CONFIG:-$HOME/.kainote/config.toml}"
TARGET="armv7-unknown-linux-musleabihf"
HOST_DAEMON_BIN="target/release/kainote-daemon"
DEVICE_BIN_PATH="target/${TARGET}/release/kainote-device"
CARGO_BIN="${CARGO_BIN:-$(command -v cargo)}"
RUSTUP_BIN="${RUSTUP_BIN:-$(command -v rustup || echo "$HOME/.cargo/bin/rustup")}"

extract_auth_token() {
  local cfg="$1"
  [[ -f "${cfg}" ]] || return 0
  sed -nE \
    -e 's/^[[:space:]]*auth_token[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' \
    -e "s/^[[:space:]]*auth_token[[:space:]]*=[[:space:]]*'([^']+)'.*/\1/p" \
    "${cfg}" | head -n 1
}

# ---------------------------------------------------------------------------
# Step 1 — Host kainote-daemon Build & Reload
# ---------------------------------------------------------------------------
echo "==> [1/4] Building host kainote-daemon (release)..."
"${CARGO_BIN}" build --release -p kainote-daemon
"./${HOST_DAEMON_BIN}" --help >/dev/null

if [[ "$(uname -s)" == "Darwin" ]]; then
  PLIST_PATH="${HOME}/Library/LaunchAgents/com.kainote.daemon.plist"
  if [[ -f "${PLIST_PATH}" ]]; then
    PLIST_BIN="$(/usr/libexec/PlistBuddy -c "Print :ProgramArguments:0" "${PLIST_PATH}" 2>/dev/null || true)"
    ABS_HOST_BIN="${REPO_ROOT}/${HOST_DAEMON_BIN}"
    if [[ -n "${PLIST_BIN}" && "${PLIST_BIN}" != "${ABS_HOST_BIN}" ]]; then
      echo "==> Updating LaunchAgent binary at ${PLIST_BIN}..."
      mkdir -p "$(dirname "${PLIST_BIN}")"
      cp "${ABS_HOST_BIN}" "${PLIST_BIN}.new"
      chmod +x "${PLIST_BIN}.new"
      mv "${PLIST_BIN}.new" "${PLIST_BIN}"
    fi
    echo "==> Reloading macOS LaunchAgent com.kainote.daemon..."
    if ! launchctl kickstart -k "gui/$(id -u)/com.kainote.daemon" 2>/dev/null; then
      launchctl bootstrap "gui/$(id -u)" "${PLIST_PATH}" 2>/dev/null || true
      launchctl kickstart -k "gui/$(id -u)/com.kainote.daemon" 2>/dev/null || true
    fi
    sleep 1
  fi
fi

AUTH_TOKEN="$(extract_auth_token "${CONFIG_PATH}")"
if [[ -z "${AUTH_TOKEN}" ]]; then
  echo "==> Generating initial config & auth_token via kainote-daemon backup..."
  "./${HOST_DAEMON_BIN}" backup >/dev/null
  AUTH_TOKEN="$(extract_auth_token "${CONFIG_PATH}")"
fi

if [[ -z "${AUTH_TOKEN}" ]]; then
  echo "ERROR: Failed to obtain a non-empty auth_token from ${CONFIG_PATH}." >&2
  exit 1
fi
echo "==> Loaded HMAC auth_token from ${CONFIG_PATH} (${#AUTH_TOKEN} chars, redacted)."

# ---------------------------------------------------------------------------
# Step 2 — Discover Failover Endpoints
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
  KAINOTE_SERVER="http://10.11.99.2:8787,http://Mac.fritz.box:8787"
  if [[ -n "${LAN_IP}" && "${LAN_IP}" != "10.11.99.2" ]]; then
    KAINOTE_SERVER="${KAINOTE_SERVER},http://${LAN_IP}:8787"
  fi
  if [[ -n "${KAINOTE_CLOUD_URL:-}" ]]; then
    KAINOTE_SERVER="${KAINOTE_SERVER},${KAINOTE_CLOUD_URL}"
  fi
fi
echo "==> [2/4] Configured failover endpoints: ${KAINOTE_SERVER}"

# ---------------------------------------------------------------------------
# Step 3 — Cross-Compile kainote-device (armv7-unknown-linux-musleabihf)
# ---------------------------------------------------------------------------
echo "==> [3/4] Cross-compiling static kainote-device (${TARGET})..."
"${RUSTUP_BIN}" target add "${TARGET}" >/dev/null 2>&1 || true
"${CARGO_BIN}" build --release --target "${TARGET}" -p kainote-device --no-default-features --features rm1

echo "==> Built binary:"
ls -lh "${DEVICE_BIN_PATH}"
file "${DEVICE_BIN_PATH}" || true

# ---------------------------------------------------------------------------
# Step 4 — Provision reMarkable 1
# ---------------------------------------------------------------------------
echo "==> [4/4] Provisioning root@${RM1_HOST}..."
SSH_CTL="/tmp/kainote-ssh-$$"
SSH_OPTS=(-o ControlMaster=auto -o "ControlPath=${SSH_CTL}" -o ControlPersist=30s)
cleanup_ssh() {
  ssh -O exit -o "ControlPath=${SSH_CTL}" "root@${RM1_HOST}" >/dev/null 2>&1 || true
  rm -f "${SSH_CTL}"
}
trap cleanup_ssh EXIT

ssh "${SSH_OPTS[@]}" "root@${RM1_HOST}" "umask 077 && mkdir -p /home/root/.kainote-persist && chmod 700 /home/root/.kainote-persist"

# Stream kainote.env over stdin so KAINOTE_TOKEN never appears in stdout or ps argv.
printf 'KAINOTE_SERVER="%s"\nKAINOTE_TOKEN="%s"\n' "${KAINOTE_SERVER}" "${AUTH_TOKEN}" | \
  ssh "${SSH_OPTS[@]}" "root@${RM1_HOST}" \
    "umask 077 && cat > /home/root/.kainote-persist/kainote.env && chmod 600 /home/root/.kainote-persist/kainote.env && cp /home/root/.kainote-persist/kainote.env /etc/kainote.env && chmod 600 /etc/kainote.env"

scp "${SSH_OPTS[@]}" "${DEVICE_BIN_PATH}" "root@${RM1_HOST}:/home/root/kainote-device.new"
scp "${SSH_OPTS[@]}" deploy/reinstall-kainote.sh "root@${RM1_HOST}:/home/root/reinstall-kainote.sh"
scp "${SSH_OPTS[@]}" deploy/kainote.service "root@${RM1_HOST}:/home/root/.kainote-persist/kainote.service"
scp "${SSH_OPTS[@]}" deploy/kainote.service "root@${RM1_HOST}:/etc/systemd/system/kainote.service"

if [[ -f deploy/kainote-hotkey.service ]]; then
  scp "${SSH_OPTS[@]}" deploy/kainote-hotkey.service "root@${RM1_HOST}:/home/root/.kainote-persist/kainote-hotkey.service"
  scp "${SSH_OPTS[@]}" deploy/kainote-hotkey.service "root@${RM1_HOST}:/etc/systemd/system/kainote-hotkey.service"
fi

if [[ -f deploy/kainote-boot.sh ]]; then
  scp "${SSH_OPTS[@]}" deploy/kainote-boot.sh "root@${RM1_HOST}:/home/root/kainote-boot.sh"
fi

if [[ -f deploy/kainote-launcher.service ]]; then
  scp "${SSH_OPTS[@]}" deploy/kainote-launcher.service "root@${RM1_HOST}:/etc/systemd/system/kainote-launcher.service"
fi

ssh "${SSH_OPTS[@]}" "root@${RM1_HOST}" bash -s <<'EOF'
set -euo pipefail
systemctl stop kainote.service kainote-hotkey.service 2>/dev/null || true
mv /home/root/kainote-device.new /home/root/kainote-device
chmod 755 /home/root/kainote-device
chmod 700 /home/root/reinstall-kainote.sh
chmod 600 /home/root/.kainote-persist/kainote.env /etc/kainote.env
chmod 644 /etc/systemd/system/kainote.service
if [[ -f /home/root/kainote-boot.sh ]]; then
  chmod 755 /home/root/kainote-boot.sh
fi
if [[ -f /etc/systemd/system/kainote-hotkey.service ]]; then
  chmod 644 /etc/systemd/system/kainote-hotkey.service
fi

systemctl daemon-reload
systemctl disable xochitl.service rm-sync.service 2>/dev/null || true
systemctl stop xochitl.service 2>/dev/null || true

if [[ -f /etc/systemd/system/kainote-launcher.service && -f /home/root/kainote-boot.sh ]]; then
  systemctl enable kainote-launcher.service
else
  systemctl enable kainote.service
fi

if [[ -f /etc/systemd/system/kainote-hotkey.service ]]; then
  systemctl enable kainote-hotkey.service
  systemctl restart kainote-hotkey.service
fi

systemctl restart kainote.service
systemctl is-active kainote.service
systemctl status kainote.service --no-pager -n 6
EOF

echo "==> Done! Kainote is running on ${RM1_HOST}, rebooting preserves your boot flow, and Left+Right toggles OS anytime."
echo "    After a stock reMarkable OS update, run: ssh root@${RM1_HOST} /home/root/reinstall-kainote.sh"
echo "    To restore stock boot anytime, run: ./deploy/rollback.sh"
