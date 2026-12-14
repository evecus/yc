#!/system/bin/sh
# action.sh — "Action" button in Magisk / KernelSU / APatch managers.
# Read-only scan of the vendor performance agents present on this device.
MODDIR="$(dirname "$(readlink -f "$0")")"
OUT="/sdcard/Android/yc/uperf/oem_scan.txt"
mkdir -p "$(dirname "$OUT")" 2>/dev/null
sh "$MODDIR/script/oem_disable.sh" scan > "$OUT" 2>&1
cat "$OUT"
echo
echo "Saved to $OUT"
echo "Edit /sdcard/Android/yc/uperf/oem_disable.conf and reboot to change what is disabled."
