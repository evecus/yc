#!/system/bin/sh
# uninstall.sh — called by Magisk/KernelSU on module removal

MODDIR="$(dirname "$(readlink -f "$0")")"
STATE="${UPERF_STATE_DIR:-/data/adb/uperf_state}"

# Kill running daemon
PID_FILE="/dev/uperf.pid"
if [ -f "$PID_FILE" ]; then
    kill "$(cat $PID_FILE)" 2>/dev/null
    rm -f "$PID_FILE"
fi

# Undo what oem_disable.sh disabled. This script usually runs before the
# package manager is up and the module directory is deleted right after it
# returns, so the restore runs from a copy, once the system has booted.
if [ -s "$STATE/applied.list" ]; then
    cp -f "$MODDIR/script/oem_disable.sh" "$STATE/oem_restore.sh" 2>/dev/null
    (
        i=0
        while [ "$(getprop sys.boot_completed)" != "1" ] && [ "$i" -lt 90 ]; do
            sleep 2; i=$((i + 1))
        done
        sh "$STATE/oem_restore.sh" restore >> "$STATE/restore.log" 2>&1
        # keep the state (and the log) if anything could not be restored
        [ -s "$STATE/applied.list" ] || rm -rf "$STATE"
    ) >/dev/null 2>&1 &
fi

# Leave user config intact (/sdcard/Android/yc/uperf/) — don't delete user data
echo "uperf uninstalled. User config kept at /sdcard/Android/yc/uperf/"
