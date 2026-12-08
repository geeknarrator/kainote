#!/bin/sh
# Name: Remove Kainote Overlay
# Author: Kainote
# Undoes KainoteOverlay.sh: stops the overlay, stops it starting with the Kindle (removes
# /etc/upstart/kainote-overlay.conf) and puts Kainote.sh and KainoteOverlay.sh back in the
# Library. Your overlay ink stays in /mnt/us/kainote/overlay.
# Copy to /mnt/us/documents/RemoveKainoteOverlay.sh and tap it in the Library. It removes
# itself from the Library when done.

KAINOTE_HOME="/mnt/us/kainote"
DOCS="/mnt/us/documents"
JOB="/etc/upstart/kainote-overlay.conf"
PID_FILE="/var/tmp/kainote-overlay.pid"
SUP_PID_FILE="/var/tmp/kainote-overlay-supervisor.pid"
LOG_FILE="${KAINOTE_HOME}/overlay.log"
PATH="/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:${PATH:-}"
export PATH
SELF="$0"
[ -f "${SELF}" ] || SELF="${DOCS}/RemoveKainoteOverlay.sh"

say() {
    if command -v eips >/dev/null 2>&1; then
        eips 2 36 "$1                    " >/dev/null 2>&1 || true
    fi
}

rootfs() {
    if command -v mntroot >/dev/null 2>&1; then
        mntroot "$1" >/dev/null 2>&1
    else
        mount -o "remount,$1" / >/dev/null 2>&1
    fi
}

# Stop the supervisor first (so it cannot restart the overlay), then the overlay.
[ -f "${SUP_PID_FILE}" ] && kill "$(cat "${SUP_PID_FILE}")" 2>/dev/null
[ -f "${PID_FILE}" ] && kill -TERM "$(cat "${PID_FILE}")" 2>/dev/null
sleep 1
killall -TERM kainote-overlay 2>/dev/null
rm -f "${PID_FILE}" "${SUP_PID_FILE}"
for proc in Xorg X awesome pillowd mesquite cvm; do
    killall -CONT "${proc}" 2>/dev/null
done

removed="yes"
if [ -f "${JOB}" ]; then
    rootfs rw
    rm -f "${JOB}"
    sync
    rootfs ro
    [ -f "${JOB}" ] && removed="no"
fi

if [ -f "${KAINOTE_HOME}/Kainote.sh" ] && [ ! -f "${DOCS}/Kainote.sh" ]; then
    mv -f "${KAINOTE_HOME}/Kainote.sh" "${DOCS}/Kainote.sh"
fi
if [ -f "${KAINOTE_HOME}/kainote-overlay.sh" ] && [ ! -f "${DOCS}/KainoteOverlay.sh" ]; then
    cp "${KAINOTE_HOME}/kainote-overlay.sh" "${DOCS}/KainoteOverlay.sh"
fi

if [ "${removed}" = "yes" ]; then
    echo "=== removed the Kainote overlay $(date) ===" >>"${LOG_FILE}" 2>/dev/null
    say "Kainote overlay removed"
    case "${SELF}" in
    "${DOCS}"/*) rm -f "${SELF}" ;;
    esac
else
    echo "=== could not remove ${JOB} $(date) ===" >>"${LOG_FILE}" 2>/dev/null
    say "Kainote overlay stopped, but it still starts with the Kindle: see overlay.log"
fi
exit 0
