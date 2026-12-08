#!/bin/sh
# Name: Kainote Overlay
# Author: Kainote
# Kainote Overlay for Kindle Paperwhite 3: write over pages of books in the stock Kindle reader.
#
# Copy to /mnt/us/documents/KainoteOverlay.sh (WinterBreak + sh_integration) and tap it once
# in the Library. That:
#   - starts the overlay (tap a page with two fingers to write on it);
#   - sets it to start with the Kindle from now on (an upstart job, /etc/upstart/kainote-overlay.conf);
#   - takes this script and Kainote.sh out of the Library (they move to /mnt/us/kainote/; the
#     overlay's Kainote button opens the full app instead).
# To switch it off, create /mnt/us/kainote/overlay.off and restart the Kindle. To remove it,
# run kainote-overlay-remove.sh the same way.
# Needs /mnt/us/kainote/kainote-device (and device.env) as described in deploy/kindle/README.md.

KAINOTE_HOME="/mnt/us/kainote"
DOCS="/mnt/us/documents"
SRC_BIN="${KAINOTE_HOME}/kainote-device"
HOME_SCRIPT="${KAINOTE_HOME}/kainote-overlay.sh"
OFF_FILE="${KAINOTE_HOME}/overlay.off"
JOB="/etc/upstart/kainote-overlay.conf"
RUN_BIN="/var/tmp/kainote-overlay"
PID_FILE="/var/tmp/kainote-overlay.pid"
RUN_SCRIPT="/var/tmp/kainote-overlay-run.sh"
SUP_PID_FILE="/var/tmp/kainote-overlay-supervisor.pid"
OUT_FILE="/var/tmp/kainote-overlay.out"
ENV_FILE="${KAINOTE_HOME}/device.env"
LOG_FILE="${KAINOTE_HOME}/overlay.log"
PATH="/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:${PATH:-}"
export PATH
# The Library's script runner may not pass this file's path as $0; fall back to where it lives.
SELF="$0"
[ -f "${SELF}" ] || SELF="${DOCS}/KainoteOverlay.sh"

log() {
    echo "=== $* $(date) ===" >>"${LOG_FILE}" 2>/dev/null
}

say() {
    if command -v eips >/dev/null 2>&1; then
        eips 2 36 "$1                    " >/dev/null 2>&1 || true
    fi
}

resume_kindle_ui() {
    for proc in Xorg X awesome pillowd mesquite cvm; do
        killall -CONT "${proc}" 2>/dev/null || true
    done
}

# /mnt/us is mounted noexec on recent firmware; run from tmpfs.
stage_binary() {
    [ -f "${SRC_BIN}" ] || return 1
    cp "${SRC_BIN}" "${RUN_BIN}.tmp" && chmod 755 "${RUN_BIN}.tmp" && mv -f "${RUN_BIN}.tmp" "${RUN_BIN}"
}

# The supervisor was asked to stop (the system, or a new tap): stop the overlay with it.
child=""
on_stop() {
    if [ -n "${child}" ]; then
        kill -TERM "${child}" 2>/dev/null
        wait "${child}" 2>/dev/null
    fi
    resume_kindle_ui
    rm -f "${PID_FILE}" "${SUP_PID_FILE}"
    exit 0
}

# Runs the overlay, resumes the Kindle UI whatever happens, restarts it after a crash (at most
# 3 times in a row). It runs from a copy in /var/tmp and keeps no file on /mnt/us open, so the
# Kindle can still switch to USB Drive Mode. $1 tells the overlay how it was started.
supervise() {
    start="$1"
    cd / || exit 1
    echo $$ >"${SUP_PID_FILE}"
    if [ -f "${ENV_FILE}" ]; then
        set -a
        # shellcheck disable=SC1090
        . "${ENV_FILE}"
        set +a
    fi
    export HOME="${KAINOTE_HOME}"
    child=""
    trap on_stop TERM INT
    crashes=0
    while [ "${crashes}" -lt 3 ]; do
        log "Kainote overlay start (${start})"
        KAINOTE_OVERLAY_START="${start}" KAINOTE_OVERLAY_LOG="${LOG_FILE}" \
            "${RUN_BIN}" --overlay >"${OUT_FILE}" 2>&1 &
        child=$!
        echo "${child}" >"${PID_FILE}"
        wait "${child}"
        code=$?
        child=""
        # A Kainote app the overlay opened would be left running: stop it too.
        killall -TERM kainote-overlay 2>/dev/null || true
        resume_kindle_ui
        [ "${code}" -eq 0 ] && break
        {
            echo "=== overlay exited with ${code}; its last output: ==="
            tail -20 "${OUT_FILE}"
        } >>"${LOG_FILE}" 2>/dev/null
        crashes=$((crashes + 1))
        start="restart"
        sleep 2
    done
    rm -f "${PID_FILE}" "${SUP_PID_FILE}"
    exit 0
}

# Stops the supervisor first (so it cannot restart the overlay), then the overlay.
stop_overlay() {
    if [ -f "${SUP_PID_FILE}" ]; then
        kill "$(cat "${SUP_PID_FILE}")" 2>/dev/null || true
    fi
    if [ -f "${PID_FILE}" ]; then
        kill -TERM "$(cat "${PID_FILE}")" 2>/dev/null || true
    fi
    sleep 1
    rm -f "${PID_FILE}" "${SUP_PID_FILE}"
}

rootfs() {
    if command -v mntroot >/dev/null 2>&1; then
        mntroot "$1" >/dev/null 2>&1
    else
        mount -o "remount,$1" / >/dev/null 2>&1
    fi
}

# Writes the upstart job that starts the overlay with the Kindle's UI.
install_boot_job() {
    event=""
    for e in lab126_gui framework; do
        if [ -f "/etc/upstart/${e}.conf" ]; then
            event="${e}"
            break
        fi
    done
    if [ -z "${event}" ]; then
        log "no lab126_gui or framework job in /etc/upstart ($(ls /etc/upstart 2>&1 | tr '\n' ' ')); not starting with the Kindle"
        return 1
    fi
    if ! rootfs rw; then
        log "could not make the system partition writable; not starting with the Kindle"
        return 1
    fi
    cat >"${JOB}.tmp" <<EOF && mv -f "${JOB}.tmp" "${JOB}"
# Kainote overlay: starts Kainote's writing overlay with the Kindle's UI.
# Installed by KainoteOverlay.sh. To switch it off, create ${OFF_FILE} and restart the
# Kindle; to remove it, run kainote-overlay-remove.sh from the Library.
start on started ${event}
stop on stopping ${event}

script
    i=0
    while [ ! -f ${HOME_SCRIPT} ] && [ \$i -lt 30 ]; do
        sleep 2
        i=\$((i + 1))
    done
    [ -f ${OFF_FILE} ] && exit 0
    [ -f ${HOME_SCRIPT} ] || exit 0
    cp ${HOME_SCRIPT} ${RUN_SCRIPT}
    exec /bin/sh ${RUN_SCRIPT} __boot
end script
EOF
    ok=$?
    sync
    rootfs ro
    if [ "${ok}" -ne 0 ] || [ ! -f "${JOB}" ]; then
        log "could not write ${JOB}; not starting with the Kindle"
        return 1
    fi
    log "installed ${JOB} (start on started ${event})"
}

# Takes the Kainote scripts out of the Library: the overlay starts by itself now, and its
# Kainote button opens the full app. Kainote.sh is kept in /mnt/us/kainote for the remover.
hide_scripts() {
    if [ -f "${DOCS}/Kainote.sh" ]; then
        mv -f "${DOCS}/Kainote.sh" "${KAINOTE_HOME}/Kainote.sh"
    fi
    rm -f "${DOCS}/KainoteOverlay.sh" "${DOCS}"/._Kainote*.sh
    case "${SELF}" in
    "${DOCS}"/*) rm -f "${SELF}" ;;
    esac
    log "took the Kainote scripts out of the Library"
}

case "${1:-}" in
__run)
    # Started from a Library tap (below), in the background.
    supervise "${2:-tap}"
    ;;
__boot)
    # Started by the upstart job when the Kindle starts.
    [ -f "${OFF_FILE}" ] && exit 0
    # Let the Kindle finish starting its UI first.
    sleep 15
    if ! stage_binary; then
        log "boot: missing ${SRC_BIN}"
        exit 0
    fi
    supervise boot
    ;;
esac

# Tapped in the Library: (re)install and start.
stop_overlay
mkdir -p "${KAINOTE_HOME}/overlay"
if ! stage_binary; then
    say "Kainote overlay: missing ${SRC_BIN}"
    exit 1
fi
log "tapped ${SELF}"
if [ "${SELF}" != "${HOME_SCRIPT}" ]; then
    cp "${SELF}" "${HOME_SCRIPT}.tmp" && mv -f "${HOME_SCRIPT}.tmp" "${HOME_SCRIPT}"
fi
rm -f "${OFF_FILE}"
start="tap"
if install_boot_job; then
    start="install"
    hide_scripts
fi
cp "${HOME_SCRIPT}" "${RUN_SCRIPT}"
cd / || exit 1
if command -v setsid >/dev/null 2>&1; then
    setsid sh "${RUN_SCRIPT}" __run "${start}" </dev/null >/dev/null 2>&1 &
else
    nohup sh "${RUN_SCRIPT}" __run "${start}" </dev/null >/dev/null 2>&1 &
fi
exit 0
