#!/bin/sh
set -eu

# Restore Kainote on reMarkable 1 after a stock OS update overwrites the root partition.
# Lives on the persistent /home/root partition alongside /home/root/.kainote-persist/.

PERSIST_DIR="/home/root/.kainote-persist"
DEVICE_BIN="/home/root/kainote-device"
BOOT_SCRIPT="/home/root/kainote-boot.sh"

if [ ! -f "${DEVICE_BIN}" ]; then
    echo "[kainote] ERROR: Missing ${DEVICE_BIN}. Re-run ./deploy/deploy.sh from your host." >&2
    exit 1
fi

if [ ! -d "${PERSIST_DIR}" ]; then
    echo "[kainote] ERROR: Missing ${PERSIST_DIR}. Re-run ./deploy/deploy.sh from your host." >&2
    exit 1
fi

if [ ! -f "${PERSIST_DIR}/kainote.env" ] || [ ! -f "${PERSIST_DIR}/kainote.service" ]; then
    echo "[kainote] ERROR: Incomplete state in ${PERSIST_DIR} (expected kainote.env and kainote.service)." >&2
    exit 1
fi

umask 077
cp "${PERSIST_DIR}/kainote.env" /etc/kainote.env
chmod 600 /etc/kainote.env

umask 022
cp "${PERSIST_DIR}/kainote.service" /etc/systemd/system/kainote.service
chmod 644 /etc/systemd/system/kainote.service

if [ -f "${PERSIST_DIR}/kainote-hotkey.service" ]; then
    cp "${PERSIST_DIR}/kainote-hotkey.service" /etc/systemd/system/kainote-hotkey.service
    chmod 644 /etc/systemd/system/kainote-hotkey.service
fi

chmod +x "${DEVICE_BIN}"
if [ -f "${BOOT_SCRIPT}" ]; then
    chmod +x "${BOOT_SCRIPT}"
fi

systemctl daemon-reload

if systemctl is-active xochitl.service >/dev/null 2>&1 || systemctl is-active xochitl >/dev/null 2>&1; then
    systemctl stop xochitl.service 2>/dev/null || systemctl stop xochitl 2>/dev/null || true
fi

systemctl disable xochitl.service rm-sync.service kainote-launcher.service 2>/dev/null || true
systemctl enable kainote.service
systemctl restart kainote.service

if [ -f /etc/systemd/system/kainote-hotkey.service ]; then
    systemctl enable kainote-hotkey.service
    systemctl restart kainote-hotkey.service
fi

if ! systemctl is-active kainote.service >/dev/null 2>&1; then
    echo "[kainote] ERROR: kainote.service failed to become active." >&2
    systemctl status kainote.service --no-pager -n 12 >&2 || true
    exit 1
fi

echo "[kainote] Restored Kainote after OS update; service is active."
