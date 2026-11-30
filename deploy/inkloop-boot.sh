#!/bin/sh
# Fail-safe boot OS selector wrapper for reMarkable 1.
# Exit 10 = Inkloop, Exit 20 = Stock reMarkable OS (xochitl).
# Any unexpected error/crash automatically falls back to stock xochitl.

BIN="/home/root/inkloop-device"
if [ ! -x "$BIN" ]; then
    exec systemctl start --no-block xochitl.service
fi

# Belt-and-suspenders: ensure xochitl isn't holding the framebuffer while chooser runs.
systemctl stop xochitl.service 2>/dev/null || true

"$BIN" --rm1 --launcher
RC=$?

if [ "$RC" -eq 10 ]; then
    exec systemctl start --no-block inkloop.service
else
    exec systemctl start --no-block xochitl.service
fi
