#!/usr/bin/env bash
set -euo pipefail

RM1_HOST="${RM1_HOST:-192.168.178.113}"

echo "==> Disabling boot selector + hotkey daemon and restoring stock xochitl on root@${RM1_HOST}..."
ssh "root@${RM1_HOST}" "systemctl disable --now inkloop-launcher.service inkloop-hotkey.service 2>/dev/null || true; systemctl enable xochitl.service rm-sync.service 2>/dev/null || true; systemctl daemon-reload; systemctl stop inkloop 2>/dev/null || true; systemctl start xochitl"
echo "==> Stock reMarkable software and default boot restored."
