#!/bin/bash
# Lay out a blank spare disk as a recovery drive with one received root and one
# received state backup, for `recovery-os-vm.sh provision` to build a real
# recovery OS on (bd DAS-Backup-Manager-fgeq). Runs as root INSIDE a disposable
# test VM, never on a host: it formats the disk it is given.
# The whole procedure: .claude/docs/rules-reference/test-safety.md, "A stand-in
# recovery drive".
#
# Usage: make-recovery-standin.sh <disk serial> <config.toml> <backup-index.db> [target subdir]
#   disk serial    the serial the spare virtio disk was attached with; it must be blank
#   config.toml    the stand-in configuration, put into the root backup
#   target subdir  the source's target_subdirs entry (default: nvme)
set -euo pipefail

die() {
    echo "make-recovery-standin: $*" >&2
    exit 1
}

(($# == 3 || $# == 4)) || die "usage: <disk serial> <config.toml> <backup-index.db> [target subdir]"
serial=$1 config=$2 index=$3 subdir=${4:-nvme}
[[ $EUID -eq 0 ]] || die "must run as root"
systemd-detect-virt --quiet --vm || die "this is not a virtual machine: refusing to format anything"
[[ $subdir =~ ^[A-Za-z0-9_-]+$ ]] || die "not a plain directory name: $subdir"
[[ -s $config && -s $index ]] || die "the configuration or the index is missing or empty"

disk=$(readlink -e -- "/dev/disk/by-id/virtio-$serial") || die "no virtio disk with serial $serial"
found=$(lsblk -dnro SERIAL -- "$disk") || die "lsblk cannot read $disk"
[[ $found == "$serial" ]] || die "$disk has serial '$found', not $serial"
content=$(lsblk -nro FSTYPE,PARTTYPE -- "$disk") || die "lsblk cannot read $disk"
[[ -z ${content//[[:space:]]/} ]] || die "$disk is not blank"
[[ $(wipefs --noheadings -- "$disk") == "" ]] || die "$disk is not blank"

sfdisk --quiet "$disk" <<'PARTS'
label: gpt
size=1536MiB, type=uefi
type=linux
PARTS
udevadm settle
mkfs.vfat -F 32 -n RECOV-ESP-1 "${disk}1" >/dev/null
mkfs.btrfs --quiet --label das-standin "${disk}2"

stamp=$(date +%Y%m%dT%H%M)
work=$(mktemp -d /root/standin.XXXXXX) # a btrfs root: the subvolumes below are sent from here
mount "${disk}2" /mnt
btrfs -q subvolume create "$work/root"
btrfs -q subvolume create "$work/state"
mkdir -p "$work/root/etc/das-backup" "/mnt/$subdir"
cp -- "$config" "$work/root/etc/das-backup/config.toml"
cp -- "$index" "$work/state/backup-index.db"
btrfs -q subvolume snapshot -r "$work/root" "$work/root-.$stamp"
btrfs -q subvolume snapshot -r "$work/state" "$work/das-state.$stamp"
for snap in "root-.$stamp" "das-state.$stamp"; do
    btrfs send -q "$work/$snap" | btrfs receive -q "/mnt/$subdir"
done
btrfs -q subvolume create /mnt/@
btrfs -q subvolume create /mnt/@home
umount /mnt
sync
lsblk -o NAME,SIZE,FSTYPE,LABEL,UUID,PARTUUID "$disk"
