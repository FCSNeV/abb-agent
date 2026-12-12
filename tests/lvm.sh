#!/bin/bash
# Test of lvm-meta against PVs written by the LVM tools: a fresh PV, and one whose metadata has
# been rewritten until it wraps around the end of the metadata area. What lvm-meta reads must be
# the volume group of `vgcfgbackup`, with the PV and LV identifiers of `pvs` and `lvs`.
# Then the metadata abb-restore writes to create a volume group again: the LVM tools must take it
# (`pvcreate --restorefile`, `vgcfgrestore`) and give the volume group its original identifiers.
# Nothing is activated: the device-mapper driver is not needed.
# Usage: sudo tests/lvm.sh <work dir>
set -euo pipefail
WORK=$(realpath -m "${1:?work dir}")
ROOT=$(dirname "$(realpath "$0")")/..
mkdir -p "$WORK"
C="--config=activation{udev_sync=0 udev_rules=0} devices{obtain_device_list_from_udev=0 use_devicesfile=0} global{activation=0}"
LOOP=""
cleanup() { [ -n "$LOOP" ] && losetup -d "$LOOP" 2>/dev/null || true; }
trap cleanup EXIT
lvm_() { "$@" -q "$C" >/dev/null 2>&1; }
lv_() { local c=$1; shift; "$c" -q "$C" --driverloaded n "$@" >/dev/null 2>&1; }
# The location of the committed metadata in the area at 4 KiB: "offset size".
rlocn() { od -An -tu8 -j $((4096 + 40)) -N 16 "$WORK/$1.img" | xargs; }
check() { # check <name>: lvm-meta reads what vgcfgbackup wrote
    vgcfgbackup -q "$C" -f "$WORK/$1.vg" "$1" >/dev/null 2>&1
    local out
    out=$(cd "$ROOT" && LVM_META_IMAGE="$WORK/$1.img" LVM_META_VGBACKUP="$WORK/$1.vg" \
        cargo test -q -p lvm-meta image_from_env -- --ignored --nocapture 2>&1)
    grep -q "same as the vgcfgbackup file" <<<"$out" || { echo "$out"; echo "FAIL $1"; exit 1; }
    local pv
    pv=$(pvs "$C" --noheadings -o pv_uuid "$LOOP" 2>/dev/null | xargs)
    grep -q "^pv $pv " <<<"$out" || { echo "$out"; echo "FAIL $1: PV $pv"; exit 1; }
    while read -r lv id; do
        grep -q "lv $lv $id " <<<"$out" || { echo "$out"; echo "FAIL $1: LV $lv $id"; exit 1; }
    done < <(lvs "$C" --noheadings -o lv_name,lv_uuid "$1" 2>/dev/null)
    echo "ok $1 (metadata at $(rlocn "$1"))"
}
new_vg() { # new_vg <name> <pe_start>
    rm -f "$WORK/$1.img"
    truncate -s 300M "$WORK/$1.img"
    LOOP=$(losetup -f --show "$WORK/$1.img")
    lvm_ pvcreate --dataalignment "$2" "$LOOP"
    lvm_ vgcreate -s 4m "$1" "$LOOP"
    lv_ lvcreate -an -Zn -n root -l 30 "$1"
    lv_ lvcreate -an -Zn -n data -l 5 "$1"
    # Second segments, after the other LV.
    lv_ lvextend -l +3 "$1/root"
    lv_ lvextend -l +2 "$1/data"
}

new_vg lvmtest1 1m
check lvmtest1
losetup -d "$LOOP"; LOOP=""

new_vg lvmtest2 1m
# Rewrite the metadata until it runs past the end of the area (1 MiB - 4 KiB).
for i in $(seq 1 3000); do
    lv_ lvcreate -an -Zn -n x$i -l 1 lvmtest2
    read -r o s <<<"$(rlocn lvmtest2)"; [ $((o + s)) -gt 1044480 ] && break
    lv_ lvremove -f lvmtest2/x$i
    read -r o s <<<"$(rlocn lvmtest2)"; [ $((o + s)) -gt 1044480 ] && break
done
[ $((o + s)) -gt 1044480 ] || { echo "FAIL: the metadata never wrapped"; exit 1; }
check lvmtest2
losetup -d "$LOOP"; LOOP=""

new_vg lvmtest3 2m
check lvmtest3
losetup -d "$LOOP"; LOOP=""

# abb-restore: the volume group of its test version, on a fresh partition.
rm -f "$WORK/restore.img"
truncate -s 300M "$WORK/restore.img"
LOOP=$(losetup -f --show "$WORK/restore.img")
(cd "$ROOT" && LVM_RESTORE_META="$WORK/restore.vg" LVM_RESTORE_PART_LEN=$((300 << 20)) LVM_RESTORE_PV="$LOOP" \
    cargo test -q -p abb-restore metadata_to_file -- --ignored >/dev/null 2>&1)
pvcreate -q -ff -y "$C" --uuid Pvpvpv-1111-2222-3333-4444-5555-pvpvpv --restorefile "$WORK/restore.vg" "$LOOP" >/dev/null 2>&1
vgcfgrestore -q "$C" -f "$WORK/restore.vg" ubuntu-vg >/dev/null 2>&1
got=$( { pvs "$C" --noheadings -o pv_uuid,pe_start --units b "$LOOP"; vgs "$C" --noheadings -o vg_uuid ubuntu-vg
    lvs "$C" --noheadings -o lv_name,lv_uuid,seg_pe_ranges ubuntu-vg; } 2>/dev/null | xargs)
want="Pvpvpv-1111-2222-3333-4444-5555-pvpvpv 1048576B Vgvgvg-1111-2222-3333-4444-5555-vgvgvg data Dddddd-1111-2222-3333-4444-5555-dddddd $LOOP:25-34 ubuntu-lv Lvlvlv-1111-2222-3333-4444-5555-lvlvlv $LOOP:0-24"
[ "$got" = "$want" ] || { echo "FAIL restore: $got"; exit 1; }
echo "ok abb-restore volume group"
echo "all ok"
