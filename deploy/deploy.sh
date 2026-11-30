#!/usr/bin/env bash
set -euo pipefail

# Cross-compile static ARMv7 musl binary for reMarkable 1 and deploy over SSH.
# Usage:
#   RM1_HOST=10.11.99.1 KAINOTE_SERVER=http://10.11.99.2:8787 ./deploy/deploy.sh

RM1_HOST="${RM1_HOST:-10.11.99.1}"
KAINOTE_SERVER="${KAINOTE_SERVER:-http://10.11.99.2:8787}"
TARGET="armv7-unknown-linux-musleabihf"
BIN_PATH="target/${TARGET}/release/kainote-device"
CARGO_BIN="${CARGO_BIN:-$HOME/.cargo/bin/cargo}"
RUSTUP_BIN="${RUSTUP_BIN:-$HOME/.cargo/bin/rustup}"

echo "==> Building static kainote-device for reMarkable 1 (${TARGET})..."
"${RUSTUP_BIN}" target add "${TARGET}" >/dev/null 2>&1 || true
"${CARGO_BIN}" build --release --target "${TARGET}" -p kainote-device --no-default-features --features rm1

echo "==> Built binary:"
ls -lh "${BIN_PATH}"
file "${BIN_PATH}" || true

echo "==> Uploading binary, boot selector, and systemd units to root@${RM1_HOST}..."
scp "${BIN_PATH}" "root@${RM1_HOST}:/home/root/kainote-device.new"
scp deploy/kainote-boot.sh "root@${RM1_HOST}:/home/root/kainote-boot.sh"
scp deploy/kainote.service "root@${RM1_HOST}:/etc/systemd/system/kainote.service"
scp deploy/kainote-launcher.service "root@${RM1_HOST}:/etc/systemd/system/kainote-launcher.service"
scp deploy/kainote-hotkey.service "root@${RM1_HOST}:/etc/systemd/system/kainote-hotkey.service"

echo "==> Installing boot selector, hotkey daemon, and switching to kainote..."
ssh "root@${RM1_HOST}" bash -s <<EOF
set -euo pipefail
sed -i 's|Environment="KAINOTE_SERVER=.*"|Environment="KAINOTE_SERVER=${KAINOTE_SERVER}"|' /etc/systemd/system/kainote.service
systemctl stop kainote kainote-hotkey 2>/dev/null || true
mv /home/root/kainote-device.new /home/root/kainote-device
chmod +x /home/root/kainote-device /home/root/kainote-boot.sh
systemctl daemon-reload
systemctl disable xochitl.service rm-sync.service 2>/dev/null || true
systemctl enable kainote-launcher.service kainote-hotkey.service
systemctl start kainote-hotkey.service
systemctl stop xochitl 2>/dev/null || true
systemctl start kainote
systemctl status kainote kainote-hotkey --no-pager -n 6
EOF

echo "==> Done! Kainote is running, rebooting shows the Boot Selector, and Left+Right toggles OS anytime."
echo "    To restore stock boot anytime, run: ./deploy/rollback.sh"
