#!/bin/sh
# Kainote launcher scriptlet for Kindle Paperwhite 3 (7th Gen / G090G1)
# Copy this file to /mnt/us/documents/Kainote.sh (for WinterBreak + sh_integration)
# and place the static ARMv7 musl binary + device.env under /mnt/us/kainote/.

set -eu

KAINOTE_HOME="/mnt/us/kainote"
SRC_BIN="${KAINOTE_HOME}/kainote-device"
RUN_BIN="/var/tmp/kainote-device"
ENV_FILE="${KAINOTE_HOME}/device.env"
LOG_FILE="${KAINOTE_HOME}/kainote.log"

mkdir -p "${KAINOTE_HOME}" "${KAINOTE_HOME}/cache" "${KAINOTE_HOME}/journal" "${KAINOTE_HOME}/fonts"

if [ ! -f "${SRC_BIN}" ]; then
    if command -v eips >/dev/null 2>&1; then
        eips 2 2 "Kainote error: missing ${SRC_BIN}" || true
    fi
    exit 1
fi

# /mnt/us is typically mounted noexec on newer Kindle firmware (5.16.x);
# stage the static binary into tmpfs (/var/tmp) so exec succeeds reliably.
cp "${SRC_BIN}" "${RUN_BIN}.tmp"
chmod 755 "${RUN_BIN}.tmp"
mv -f "${RUN_BIN}.tmp" "${RUN_BIN}"

if [ -f "${ENV_FILE}" ]; then
    set -a
    # shellcheck disable=SC1090
    . "${ENV_FILE}"
    set +a
fi

export HOME="${KAINOTE_HOME}"
export KAINOTE_CACHE_DIR="${KAINOTE_CACHE_DIR:-${KAINOTE_HOME}/cache}"
export KAINOTE_DEVICE="${KAINOTE_DEVICE:-pw3}"

signal_kindle_ui() {
    sig="$1"
    shift
    for proc in "$@"; do
        killall -"${sig}" "${proc}" 2>/dev/null || pkill -"${sig}" -x "${proc}" 2>/dev/null || true
    done
}

cleanup() {
    signal_kindle_ui CONT Xorg awesome pillowd mesquite cvm
    if command -v lipc-set-prop >/dev/null 2>&1; then
        lipc-set-prop com.lab126.powerd preventScreenSaver 0 >/dev/null 2>&1 || true
        lipc-set-prop com.lab126.winmgr RefreshScreen 1 >/dev/null 2>&1 || true
    fi
    if command -v xrefresh >/dev/null 2>&1; then
        DISPLAY=:0 xrefresh >/dev/null 2>&1 || true
    elif command -v eips >/dev/null 2>&1; then
        eips -f >/dev/null 2>&1 || true
    fi
}
trap cleanup EXIT INT TERM

if command -v lipc-set-prop >/dev/null 2>&1; then
    lipc-set-prop com.lab126.wifid cmState CONNECTED >/dev/null 2>&1 || true
    lipc-set-prop com.lab126.powerd preventScreenSaver 1 >/dev/null 2>&1 || true
fi

# Give sh_integration / Kindle Library a moment to settle its tap redraw,
# then pause Kindle UI processes so they cannot paint over /dev/fb0 or steal touch input
# (wifid and core system daemons remain active).
sleep 1
signal_kindle_ui STOP cvm mesquite pillowd awesome Xorg

echo "=== Kainote launch $(date) ===" >>"${LOG_FILE}"
"${RUN_BIN}" --device "${KAINOTE_DEVICE}" >>"${LOG_FILE}" 2>&1
