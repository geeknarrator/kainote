#!/usr/bin/env bash
set -euo pipefail

# Cross-compile static ARMv7 musl binary for reMarkable 1 and deploy over SSH.
# Usage:
#   RM1_HOST=10.11.99.1 INKLOOP_SERVER=http://10.11.99.2:8787 ./deploy/deploy.sh

RM1_HOST="${RM1_HOST:-10.11.99.1}"
INKLOOP_SERVER="${INKLOOP_SERVER:-http://10.11.99.2:8787}"
TARGET="armv7-unknown-linux-musleabihf"
BIN_PATH="target/${TARGET}/release/inkloop-device"
CARGO_BIN="${CARGO_BIN:-$HOME/.cargo/bin/cargo}"
RUSTUP_BIN="${RUSTUP_BIN:-$HOME/.cargo/bin/rustup}"

echo "==> Building static inkloop-device for reMarkable 1 (${TARGET})..."
"${RUSTUP_BIN}" target add "${TARGET}" >/dev/null 2>&1 || true
"${CARGO_BIN}" build --release --target "${TARGET}" -p inkloop-device --no-default-features --features rm1

echo "==> Built binary:"
ls -lh "${BIN_PATH}"
file "${BIN_PATH}" || true

echo "==> Uploading binary, boot selector, and systemd units to root@${RM1_HOST}..."
scp "${BIN_PATH}" "root@${RM1_HOST}:/home/root/inkloop-device.new"
scp deploy/inkloop-boot.sh "root@${RM1_HOST}:/home/root/inkloop-boot.sh"
scp deploy/inkloop.service "root@${RM1_HOST}:/etc/systemd/system/inkloop.service"
scp deploy/inkloop-launcher.service "root@${RM1_HOST}:/etc/systemd/system/inkloop-launcher.service"
scp deploy/inkloop-hotkey.service "root@${RM1_HOST}:/etc/systemd/system/inkloop-hotkey.service"

echo "==> Installing boot selector, hotkey daemon, and switching to inkloop..."
ssh "root@${RM1_HOST}" bash -s <<EOF
set -euo pipefail
sed -i 's|Environment="INKLOOP_SERVER=.*"|Environment="INKLOOP_SERVER=${INKLOOP_SERVER}"|' /etc/systemd/system/inkloop.service
systemctl stop inkloop inkloop-hotkey 2>/dev/null || true
mv /home/root/inkloop-device.new /home/root/inkloop-device
chmod +x /home/root/inkloop-device /home/root/inkloop-boot.sh
systemctl daemon-reload
systemctl disable xochitl.service rm-sync.service 2>/dev/null || true
systemctl enable inkloop-launcher.service inkloop-hotkey.service
systemctl start inkloop-hotkey.service
systemctl stop xochitl 2>/dev/null || true
systemctl start inkloop
systemctl status inkloop inkloop-hotkey --no-pager -n 6
EOF

echo "==> Done! Inkloop is running, rebooting shows the Boot Selector, and Left+Right toggles OS anytime."
echo "    To restore stock boot anytime, run: ./deploy/rollback.sh"
