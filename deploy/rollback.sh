#!/usr/bin/env bash
set -euo pipefail

# Restore the stock reMarkable software and stop Kainote from starting.
# Usage: ./deploy/rollback.sh [tablet address]   (default: 10.11.99.1, the USB address)
# Kainote's files stay on the tablet; run ./deploy/deploy.sh to switch back.

RM1_HOST="${1:-${RM1_HOST:-10.11.99.1}}"

echo "==> Restoring the stock reMarkable software on root@${RM1_HOST}"
ssh "root@${RM1_HOST}" "systemctl disable --now kainote-launcher.service kainote-hotkey.service 2>/dev/null || true; \
  systemctl stop kainote.service 2>/dev/null || true; \
  systemctl enable xochitl.service rm-sync.service 2>/dev/null || true; \
  systemctl daemon-reload; systemctl start xochitl.service"
echo "==> Done. The tablet runs the stock software and boots into it."
