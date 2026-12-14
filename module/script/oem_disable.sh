#!/system/bin/sh
# oem_disable.sh — switch off vendor ("官调") performance/boost agents that
# fight uperf, in a reversible and fail-safe way.
#
#   oem_disable.sh apply     disable what the current mode asks for (boot)
#   oem_disable.sh restore   undo everything this script ever disabled
#   oem_disable.sh scan      read-only report of what exists on THIS device
#
# What it does, and what it deliberately does not:
#   * Only two reversible mechanisms are used: `stop <init service>` (undone
#     by `start`) and `cmd package disable-user` (undone by `enable`). No
#     file is replaced, no mount is bound, no property is rewritten.
#   * Every target is checked for presence first; names that do not exist on
#     this device are silently skipped. Everything actually disabled is
#     recorded in $STATE/applied.list and is restored on `restore`, on
#     uninstall, when the mode is switched to `off`, and by the boot guard.
#   * Thermal protection is never touched (hard deny-list below).
#   * Runs from service.sh after boot_completed, so a mistake cannot
#     bootloop the device; the boot guard additionally undoes everything
#     when the system restarts shortly after an apply.
#
# The catalogue below comes from public community practice and has NOT been
# verified on every ROM; that is what `scan` and the `disable=` / `keep=`
# config lines are for.

MODDIR="$(dirname "$(readlink -f "$0")")/.."
USER_DIR="${UPERF_USER_DIR:-/sdcard/Android/yc/uperf}"
CONF="$USER_DIR/oem_disable.conf"
STATE="${UPERF_STATE_DIR:-/data/adb/uperf_state}"
APPLIED="$STATE/applied.list"
MARK="$STATE/applying"
TRIPS="$STATE/trips"
GUARD_SECS="${UPERF_GUARD_SECS:-60}"
TMP="${TMPDIR:-/dev}/uperf_oem.$$"

log() { echo "oem: $*"; }

# ── Catalogue ────────────────────────────────────────────────────────────────
# tier|kind|name|note        kind: svc = init service, app = package
# A name starting with ~ is a regex matched against running init services.
#   std   disabled in "standard" and "aggressive" mode
#   aggr  disabled only in "aggressive" mode (more likely to have side effects)
catalog() {
    cat <<'EOF'
std|svc|perfd|Qualcomm legacy perf daemon
std|svc|mpdecision|Qualcomm legacy hotplug daemon
std|svc|vendor.perfservice|Qualcomm perf service (older name)
std|app|com.xiaomi.joyose|Xiaomi cloud-controlled game/thermal tuning
std|app|com.samsung.android.game.gos|Samsung Game Optimizing Service
aggr|svc|~^vendor\.qti\.hardware\.perf@.*|Qualcomm perf HAL; BoostFramework clients fall back
aggr|app|com.miui.powerkeeper|Xiaomi power manager (battery page may misbehave)
aggr|app|com.miui.daemon|Xiaomi system daemon (usage/performance stats)
aggr|app|com.vivo.pem|vivo power/energy manager
aggr|app|com.vivo.abe|vivo background-execution engine
aggr|app|com.oplus.athena|ColorOS/OxygenOS background governance
EOF
}

# Never disable these, whatever the config says.
denied() {
    case "$1" in
        *thermal*|*Thermal*|*health*|*charger*|*servicemanager*|*zygote*|*surfaceflinger*|\
        *system_server*|*vold*|*installd*|*netd*|*keystore*|*gatekeeper*|\
        android|com.android.systemui|com.android.phone|com.android.settings|\
        com.android.providers.*|com.google.android.gms|com.google.android.gsf) return 0 ;;
    esac
    return 1
}

# ── Helpers ──────────────────────────────────────────────────────────────────
family() {
    if   [ -n "$(getprop ro.miui.ui.version.name)" ] || [ -n "$(getprop ro.mi.os.version.name)" ]; then echo xiaomi
    elif [ -n "$(getprop ro.build.version.oplusrom)" ]; then echo oplus
    elif [ -n "$(getprop ro.vivo.os.version)" ];        then echo vivo
    elif [ -n "$(getprop ro.build.version.oneui)" ];    then echo samsung
    elif [ -n "$(getprop ro.build.version.magic)" ];    then echo honor
    else echo aosp; fi
}

# Config is DATA, never sourced: /sdcard is writable by apps, and this script
# runs as root. Only whole lines of the form key=value with a restricted
# alphabet are accepted.
conf_values() {   # conf_values <key>
    [ -f "$CONF" ] || return 0
    tr -d '\r' < "$CONF" | while IFS= read -r line; do
        case "$line" in
            "$1="*)
                v="${line#*=}"
                case "$v" in
                    ""|*[!A-Za-z0-9._@:\\^~\*+-]*) ;;   # reject anything else
                    *) echo "$v" ;;
                esac ;;
        esac
    done
}

write_default_conf() {
    [ -f "$CONF" ] && return 0
    [ -d "$USER_DIR" ] || return 0
    cat > "$CONF" <<'EOF'
# uperf: vendor performance agent ("官调") handling. Takes effect at next boot.
#
# mode=off          leave the vendor agents alone (and restore anything disabled)
# mode=standard     disable the well-known, low-risk ones (default)
# mode=aggressive   also disable power managers / perf HAL (may have side effects)
mode=standard
#
# keep=<package or service>      never disable this one, e.g. keep=com.xiaomi.joyose
# disable=<package or service>   also disable this one (prefix a service regex with ~)
#
# Run the module's Action button (or `sh script/oem_disable.sh scan`) to see
# what exists on this device; the report is written next to this file.
EOF
}

mode() {
    m="$(conf_values mode | tail -n 1)"
    case "$m" in off|standard|aggressive) echo "$m" ;; *) echo standard ;; esac
}

svc_names() {   # all init services known to this boot
    getprop | sed -n 's/^\[init\.svc\.\(.*\)\]: \[.*\]$/\1/p'
}

# Build the wanted target list: lines "kind|name"
build_targets() {
    m="$1"; : > "$TMP.targets"
    tiers="std"; [ "$m" = aggressive ] && tiers="std aggr"
    catalog | while IFS='|' read -r tier kind name note; do
        for t in $tiers; do
            [ "$t" = "$tier" ] || continue
            case "$name" in
                "~"*) svc_names | grep -E "${name#\~}" | while read -r s; do echo "svc|$s"; done ;;
                *)    echo "$kind|$name" ;;
            esac
        done
    done >> "$TMP.targets"

    # user additions
    conf_values disable | while read -r n; do
        case "$n" in
            "~"*) svc_names | grep -E "${n#\~}" | while read -r s; do echo "svc|$s"; done ;;
            *.*)  echo "app|$n" ;;      # looks like a package name
            *)    echo "svc|$n" ;;
        esac
    done >> "$TMP.targets"

    # drop denied and user-kept entries
    : > "$TMP.t2"
    conf_values keep > "$TMP.keep"
    while IFS='|' read -r kind name; do
        [ -n "$name" ] || continue
        denied "$name" && { log "refusing $name (deny-list)"; continue; }
        grep -qxF -- "$name" "$TMP.keep" 2>/dev/null && continue
        echo "$kind|$name"
    done < "$TMP.targets" | sort -u > "$TMP.t2"
    mv -f "$TMP.t2" "$TMP.targets"
}

forget() { grep -vxF -- "$1" "$APPLIED" > "$APPLIED.n" 2>/dev/null; mv -f "$APPLIED.n" "$APPLIED"; }

restore_entry() {   # restore_entry <kind|name>
    kind="${1%%|*}"; name="${1#*|}"
    case "$kind" in
        app) cmd package enable --user 0 "$name" >/dev/null 2>&1 \
                 && log "re-enabled $name" || log "could not re-enable $name" ;;
        svc) start "$name" >/dev/null 2>&1 && log "restarted $name" ;;
    esac
    forget "$1"
}

restore_all() {
    [ -s "$APPLIED" ] || { log "nothing to restore"; return 0; }
    while read -r e; do [ -n "$e" ] && restore_entry "$e"; done < "$APPLIED"
}

# ── apply ────────────────────────────────────────────────────────────────────
do_apply() {
    mkdir -p "$STATE" 2>/dev/null; chmod 0700 "$STATE" 2>/dev/null
    touch "$APPLIED"
    write_default_conf
    m="$(mode)"
    log "family=$(family) mode=$m"

    if [ "$m" = off ]; then restore_all; return 0; fi

    # Boot guard: the marker is only removed GUARD_SECS after an apply. If it
    # is still here, the system restarted too soon after the last apply.
    trips="$(cat "$TRIPS" 2>/dev/null || echo 0)"
    if [ -f "$MARK" ]; then
        trips=$((trips + 1)); echo "$trips" > "$TRIPS"
        log "boot guard: previous apply did not survive ${GUARD_SECS}s (trip $trips) — restoring"
        rm -f "$MARK"; restore_all
        return 0
    fi
    if [ "$trips" -ge 2 ]; then
        log "boot guard: disabled after $trips trips; delete $TRIPS to re-arm"
        return 0
    fi

    touch "$MARK"
    ( sleep "$GUARD_SECS"; rm -f "$MARK" "$TRIPS" ) >/dev/null 2>&1 &

    build_targets "$m"
    cmd package list packages -e 2>/dev/null | sed 's/^package://' > "$TMP.apps"

    # Undo anything we disabled earlier that is no longer wanted.
    while read -r e; do
        [ -n "$e" ] || continue
        grep -qxF -- "$e" "$TMP.targets" || restore_entry "$e"
    done < "$APPLIED"

    while IFS='|' read -r kind name; do
        case "$kind" in
            app)
                grep -qxF -- "$name" "$TMP.apps" || continue   # absent or already disabled
                if cmd package disable-user --user 0 "$name" >/dev/null 2>&1; then
                    grep -qxF -- "app|$name" "$APPLIED" || echo "app|$name" >> "$APPLIED"
                    log "disabled app $name"
                else
                    log "could not disable app $name"
                fi ;;
            svc)
                [ "$(getprop "init.svc.$name")" = running ] || continue
                if stop "$name" >/dev/null 2>&1; then
                    grep -qxF -- "svc|$name" "$APPLIED" || echo "svc|$name" >> "$APPLIED"
                    log "stopped service $name"
                else
                    log "could not stop service $name"
                fi ;;
        esac
    done < "$TMP.targets"
    log "done ($(wc -l < "$APPLIED" | tr -d ' ') active)"
}

# ── scan (read-only) ─────────────────────────────────────────────────────────
do_scan() {
    echo "== device"
    echo "family:   $(family)"
    echo "platform: $(getprop ro.board.platform)   device: $(getprop ro.product.device)"
    echo "android:  $(getprop ro.build.version.release) (sdk $(getprop ro.build.version.sdk))"
    echo "mode:     $(mode)"
    echo
    echo "== catalogue on this device"
    cmd package list packages -e 2>/dev/null | sed 's/^package://' > "$TMP.apps"
    cmd package list packages -d 2>/dev/null | sed 's/^package://' > "$TMP.dis"
    catalog | while IFS='|' read -r tier kind name note; do
        case "$name" in
            "~"*) found="$(svc_names | grep -E "${name#\~}" | tr '\n' ' ')"
                  [ -n "$found" ] && echo "[$tier] svc  ${found}  # $note" ;;
            *) if [ "$kind" = app ]; then
                   if   grep -qxF -- "$name" "$TMP.apps"; then echo "[$tier] app  $name  ENABLED  # $note"
                   elif grep -qxF -- "$name" "$TMP.dis";  then echo "[$tier] app  $name  disabled  # $note"
                   fi
               else
                   st="$(getprop "init.svc.$name")"
                   [ -n "$st" ] && echo "[$tier] svc  $name  $st  # $note"
               fi ;;
        esac
    done
    echo
    echo "== disabled by this module"
    cat "$APPLIED" 2>/dev/null
    echo
    echo "== candidates NOT in the catalogue (information only; nothing is changed)"
    echo "-- init services"
    svc_names | grep -iE 'perf|boost|sched|game|power|thermal|oplus|miui|xiaomi|vivo|oppo|hans|athena' | sort | sed 's/^/   /'
    echo "-- packages"
    { cat "$TMP.apps"; } | grep -iE 'joyose|powerkeeper|athena|perf|boost|sched|game|gos|power|pem|abe|hans|daemon' | sort | sed 's/^/   /'
    echo "-- kernel nodes"
    for p in /proc/oplus_* /proc/sys/kernel/sched_assist* /sys/module/migt* /sys/module/metis* \
             /proc/game_opt /sys/module/*perfmgr* /proc/perfmgr /proc/ppm /proc/sys/walt \
             /sys/kernel/fpsgo /sys/module/*boost*; do
        [ -e "$p" ] && echo "   $p"
    done
}

cleanup() { rm -f "$TMP".*; }
trap cleanup EXIT

case "$1" in
    apply)   do_apply ;;
    restore) mkdir -p "$STATE" 2>/dev/null; touch "$APPLIED"; restore_all ;;
    scan)    do_scan ;;
    *)       echo "usage: $0 apply|restore|scan" >&2; exit 2 ;;
esac
