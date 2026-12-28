#!/bin/bash
# tests/test_recovery_os_vm.sh -- scripts/recovery-os-vm.sh against stubs
# (bd DAS-Backup-Manager-7wb).
#
# The driver runs unmodified, as installed (a copy beside a copy of
# packaging/libvirt/recovery-os-updater.xml), with every host path under a
# mktemp root (DAS_RECOVERY_VM_TEST_ROOT) and these commands stubbed on PATH:
# virsh, lsblk, systemctl, btrfs, btrdasd, logger, stat, id, magick, and
# flock -- which only logs and then runs the real flock, so the maintenance
# lock is a real lock: "held" and "released" below are observed with
# flock -n, never assumed. setsid is the real one, and the stub holder is a
# real process, so "the claim outlives the driver" is observed too.
#
# Every refusal is tested in its failing direction, beside the positive
# controls (a dry run and a full session) that prove the same checks pass a
# good drive. No root, no devices, no libvirt.
set -euo pipefail
# The task cap (tests/lib/bound.sh): a runaway PATH stub stops here, not at oomd
# shellcheck source=/dev/null
source "$(dirname "${BASH_SOURCE[0]}")/lib/bound.sh"

# The interrupt tests need SIGINT deliverable. A shell started with it ignored
# -- an asynchronous command of a shell without job control, say, as a
# harness started with `(cmd &)` is -- can neither trap nor reset it, and
# neither can the drivers it starts: every interrupt test would fail for a
# reason that is not the driver's. Start again with the default dispositions.
if (((0x$(awk '/^SigIgn:/ {print $2}' /proc/$$/status) & 0x2) != 0)); then
    if [[ -n "${RECOVERY_OS_VM_SIGINT_RESET:-}" ]]; then
        echo "SIGINT is still ignored after resetting it: the interrupt tests cannot run here" >&2
        exit 1
    fi
    RECOVERY_OS_VM_SIGINT_RESET=1 exec env --default-signal=INT bash "$0" "$@"
fi

# The driver reads the boot record with jq and refuses every session without
# it; the one test about that ("no jq") takes jq off the driver's PATH on
# purpose. Without jq here, every other test would pass, or fail, through that
# refusal instead of the check it is about: stop instead of pretending.
if ! command -v jq >/dev/null; then
    echo "jq is not installed: the driver refuses every session without it, so this suite cannot test anything else -- install jq" >&2
    exit 1
fi

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REAL_FLOCK="$(command -v flock)"
export REAL_FLOCK
REAL_STAT="$(command -v stat)"
export REAL_STAT

ROOTS=()
cleanup() {
    local root pid
    for root in "${ROOTS[@]}"; do
        # Every stub holder records its pid: kill by provenance, not by name.
        if [[ -f "$root/stub/holder.pids" ]]; then
            while read -r pid; do
                if [[ "$(tr '\0' ' ' 2>/dev/null <"/proc/$pid/cmdline")" == *"hold-disk"* ]]; then
                    kill -KILL "$pid" 2>/dev/null || :
                fi
            done <"$root/stub/holder.pids"
        fi
        # The reset watch's virsh, if a driver left it.
        if [[ -f "$root/stub/event.pids" ]]; then
            while read -r pid; do
                if [[ "$(tr '\0' ' ' 2>/dev/null <"/proc/$pid/cmdline")" == *" event "* ]]; then
                    kill -KILL "$pid" 2>/dev/null || :
                fi
            done <"$root/stub/event.pids"
        fi
        if [[ -f "$root/stub/orphan.pid" ]]; then
            pid=$(<"$root/stub/orphan.pid")
            if [[ "$(tr '\0' ' ' 2>/dev/null <"/proc/$pid/cmdline")" == *"orphan-runner"* ]]; then
                kill -KILL "$pid" 2>/dev/null || :
            fi
        fi
        rm -rf -- "${root:?}"
    done
}
trap cleanup EXIT

# Every `virsh destroy` a driver runs, in any test of this suite: one line
# each, "after a resume" or "never resumed". The suite ends by asserting the
# first kind never happened -- a domain that was resumed may have run, and
# only ACPI may stop it (I-1) -- across every scenario, not only the tests
# that look for it.
DESTROY_LOG="$(mktemp)"
ROOTS+=("$DESTROY_LOG")
export DESTROY_LOG

fails=0
passes=0
pass() {
    printf 'ok   %s\n' "$1"
    passes=$((passes + 1))
}
fail() {
    printf 'FAIL %s\n' "$1"
    fails=$((fails + 1))
}
check() {
    if [[ "$2" == "$3" ]]; then pass "$1"; else fail "$1: got '$2', want '$3'"; fi
}
has() {
    if [[ "$2" == *"$3"* ]]; then pass "$1"; else fail "$1: '$3' not found in:"$'\n'"$2"; fi
}
lacks() {
    if [[ "$2" != *"$3"* ]]; then pass "$1"; else fail "$1: '$3' found in:"$'\n'"$2"; fi
}
matches() {
    if [[ "$2" =~ $3 ]]; then pass "$1"; else fail "$1: '$2' does not match /$3/"; fi
}
RECORD_A='^recovery-os VM session system-recovery-A-2tb pid [0-9]+$'

DISK_A_NAME="ata-ST2000DM008-2FR102_SERIAL04"
DISK_B_NAME="ata-ST2000DM008-2FR102_SERIAL02"
# The filesystems on the two drives' partitions 2 -- their mount_uuid, as on
# this host.
UUID_A="5eed0008-0000-4000-8000-000000000008"
UUID_B="5eed0010-0000-4000-8000-000000000010"

# A fresh root: the installed layout, two recovery drives and one leg of the
# primary pair, the domain defined and shut off, nothing running.
fixture() {
    T="$(mktemp -d)"
    ROOTS+=("$T")
    S="$T/stub"
    DRIVER="$T/usr/lib/das-backup/recovery-os-vm.sh"
    LOCK="$T/run/das-maintenance.lock"
    STATE="$T/run/das-recovery-os-vm"
    BYID="$T/dev/disk/by-id"
    DISK_A="$BYID/$DISK_A_NAME"
    DISK_B="$BYID/$DISK_B_NAME"
    LOOP=""
    OS_STATE=""
    STATE_FILE="$T/var/lib/das-backup/recovery-os.json"
    SESSIONS="$T/var/lib/das-backup/recovery-os-vm-sessions"
    H="$T/var/lib/das-backup/recovery-os-vm-history.jsonl"
    mkdir -p "$S" "$T/bin" "$T/run" "$BYID" "$T/usr/lib/das-backup/libvirt" "$T/usr/share/edk2/x64"
    cp "$REPO/scripts/recovery-os-vm.sh" "$DRIVER"
    cp "$REPO/scripts/recovery-os-install.sh" "$T/usr/lib/das-backup/"
    cp "$REPO/packaging/libvirt/recovery-os-updater.xml" "$T/usr/lib/das-backup/libvirt/"
    printf 'CODE' >"$T/usr/share/edk2/x64/OVMF_CODE.4m.fd"
    printf 'VARS-TEMPLATE' >"$T/usr/share/edk2/x64/OVMF_VARS.4m.fd"
    local d
    for d in sdj sdj1 sdj2 sdk sdk1 sdk2 sdm sdm1; do : >"$T/dev/$d"; done
    ln -s ../../sdj "$DISK_A"
    ln -s ../../sdj1 "$DISK_A-part1"
    ln -s ../../sdj2 "$DISK_A-part2"
    ln -s ../../sdk "$DISK_B"
    ln -s ../../sdk1 "$DISK_B-part1"
    ln -s ../../sdk2 "$DISK_B-part2"
    ln -s ../../sdm "$BYID/ata-ST22000NM000C-3WC103_SERIAL12"
    ln -s ../../sdm1 "$BYID/ata-ST22000NM000C-3WC103_SERIAL12-part1"
    printf 'disk SERIAL04\n' >"$S/lsblk.typeserial.sdj"
    printf 'disk SERIAL02\n' >"$S/lsblk.typeserial.sdk"
    printf 'disk SERIAL12\n' >"$S/lsblk.typeserial.sdm"
    printf 'part \n' >"$S/lsblk.typeserial.sdj1"
    printf '5eed0025-0000-4000-8000-000000000025\n' >"$S/lsblk.partuuid.sdj1"
    printf '5eed0023-0000-4000-8000-000000000023\n' >"$S/lsblk.partuuid.sdk1"
    printf '%s\n' "$UUID_A" >"$S/lsblk.uuid.sdj2"
    printf '%s\n' "$UUID_B" >"$S/lsblk.uuid.sdk2"
    touch "$S/defined"
    printf 'shut off\n' >"$S/states"
    printf 'running\nrunning\nrunning\nshut off\n' >"$S/states.running"
    # Drive B's domain, defined and shut off, with a state of its own.
    mkdir -p "$S/domB"
    touch "$S/domB/defined"
    printf 'shut off\n' >"$S/domB/states"
    printf 'running\nrunning\nrunning\nshut off\n' >"$S/domB/states.running"
    : >"$S/domB/events"
    : >"$S/events"
    dump_env SERIAL04 SERIAL02
    write_state 3 "$(record_json system-recovery-A-2tb no)" "$(record_json system-recovery-B-2tb no)"
    # The driver's own cgroup: a login session's scope unless a test says.
    mkdir -p "$T/proc/self"
    cgroup /user.slice/user-1000.slice/session-2.scope
    write_stubs
}
cgroup() { printf '0::%s\n' "$1" >"$T/proc/self/cgroup"; }

# The mount_uuid config gives a label now (the dump-env file): the filesystem
# a record made of that drive names. Empty for a label config does not have.
label_uuid() {
    local i
    for ((i = 0; i < 3; i++)); do
        if grep -qxF "DAS_TARGET_${i}_LABEL='$1'" "$S/dump-env"; then
            sed -n "s/^DAS_TARGET_${i}_MOUNT_UUID='\(.*\)'\$/\1/p" "$S/dump-env"
            return
        fi
    done
}

# The "mount_uuid": field of a record (bd DAS-Backup-Manager-df0): $1 the
# label, $2 empty for the filesystem config names for it, ABSENT for no field
# at all (a record from before btrdasd kept one), else the raw JSON value.
uuid_field() {
    case "$2" in
        "") printf '"mount_uuid":"%s",' "$(label_uuid "$1")" ;;
        ABSENT) ;;
        *) printf '"mount_uuid":%s,' "$2" ;;
    esac
}

# One drive's entry in the boot record btrdasd keeps (`recovery-os status
# --state-file`, schema 3), in the shape bd DAS-Backup-Manager-1yg defines,
# with the filesystem it was read from (df0): $1 label, $2 verdict (no, will,
# may -- or anything, to test), $3 seconds since it was checked (an hour if
# not given), $4 its mount_uuid as uuid_field takes it.
record_json() {
    local reasons='[]'
    case "$2" in
        will) reasons='["btrbk.timer starts btrbk.service, which runs btrbk at its next scheduled time after boot, with /etc/btrbk/btrbk.conf present"]' ;;
        may) reasons='["not read"]' ;;
    esac
    printf '"%s":{"checked_epoch":%s,%s"os":{"btrbk_at_boot":{"verdict":"%s","reasons":%s,"runners":[]},"enabled_units":{"state":"listed","units":[{"name":"fstrim.timer","dirs":["etc/systemd/system/timers.target.wants"]},{"name":"sshd.service","dirs":["etc/systemd/system/multi-user.target.wants"]}]},"btrbk_config":{"state":"absent"}},"error":null}' \
        "$1" "$(($(date +%s) - ${3:-3600}))" "$(uuid_field "$1" "${4:-}")" "$2" "$reasons"
}

# The test hatch reads its own boot record (DAS_RECOVERY_OS_STATE) and keeps
# its session times beside it, never the usual ones: $1 the verdict for
# system-recovery-A-2tb, then more labels to give a "no" record.
hatch_state() {
    local entries label
    entries="$(record_json system-recovery-A-2tb "$1")"
    shift
    for label in "$@"; do entries+=",$(record_json "$label" no)"; done
    mkdir -p "$T/hatch"
    printf '{"schema_version":3,"drives":{%s}}\n' "$entries" >"$T/hatch/recovery-os.json"
    OS_STATE="$T/hatch/recovery-os.json"
}

# A drive's entry with reasons, runners and more enabled units: $1 label,
# $2 verdict, $3 the reasons and $4 the runners (JSON arrays), then the names
# of more enabled units.
record_with_runners() {
    local label=$1 verdict=$2 reasons=$3 runners=$4 units='{"name":"fstrim.timer","dirs":["etc/systemd/system/timers.target.wants"]}' u
    shift 4
    for u in "$@"; do units+=",{\"name\":\"$u\",\"dirs\":[\"etc/systemd/system/multi-user.target.wants\"]}"; done
    printf '"%s":{"checked_epoch":%s,%s"os":{"btrbk_at_boot":{"verdict":"%s","reasons":%s,"runners":%s},"enabled_units":{"state":"listed","units":[%s]},"btrbk_config":{"state":"absent"}},"error":null}' \
        "$label" "$(($(date +%s) - 3600))" "$(uuid_field "$label" "")" "$verdict" "$reasons" "$runners" "$units"
}

# One credential of a domain definition, decoded: $1 the file, $2 its name
# (a binary credential, base64 in the definition). Empty when there is none:
# the checks on it then fail one by one, and the suite goes on.
credential() {
    local v
    v=$(sed -n "s|.*<entry>io\.systemd\.credential\.binary:$2=\([^<]*\)</entry>.*|\1|p" "$1" 2>/dev/null | head -n 1) || v=""
    printf '%s' "$v" | base64 -d 2>/dev/null || :
}

# Drive $1's (A or B) domain definition as the driver must render it from the
# template: its own name, title, NVRAM file and the identity derived from its
# label -- pinned here, so a change to the derivation (a new UUID or MAC, a new
# network card to that recovery OS) cannot pass unnoticed.
rendered() {
    local uuid mac
    case "$1" in
        A) uuid=902e4129-0bcb-84a9-a10b-36aa12a6f88d mac=52:54:00:fa:7e:aa ;;
        B) uuid=d92ed93a-82ba-824a-a786-a30dc1fe4cf3 mac=52:54:00:26:e4:6a ;;
    esac
    sed -e "s|^  <name>recovery-os-updater</name>$|  <name>recovery-os-updater-system-recovery-$1-2tb</name>|" \
        -e "s|^  <uuid>.*</uuid>$|  <uuid>$uuid</uuid>|" \
        -e "s|^  <title>DAS recovery OS updater</title>$|  <title>DAS recovery OS updater: system-recovery-$1-2tb</title>|" \
        -e "s|>/var/lib/libvirt/qemu/nvram/recovery-os-updater_VARS.fd</nvram>|>/var/lib/libvirt/qemu/nvram/recovery-os-updater-system-recovery-$1-2tb_VARS.fd</nvram>|" \
        -e "s|<mac address='52:54:00:8a:60:e1'/>|<mac address='$mac'/>|" \
        "$T/usr/lib/das-backup/libvirt/recovery-os-updater.xml"
}

# yes when the virsh calls matching each fixed string came in this order.
calls_in_order() {
    local p n prev=0
    for p in "$@"; do
        n=$(grep -n -m1 -F -- "$p" "$S/virsh.calls" | cut -d: -f1)
        if [[ -z "$n" ]] || ((n <= prev)); then echo no; return; fi
        prev=$n
    done
    echo yes
}

# The boot record file: $1 its schema_version, then the drives' entries.
write_state() {
    local schema=$1 IFS=,
    shift
    mkdir -p "$(dirname "$STATE_FILE")"
    printf '{"schema_version":%s,"drives":{%s}}\n' "$schema" "$*" >"$STATE_FILE"
}

# What `btrdasd config dump-env` prints for this host's three targets, in the
# KEY='VALUE' form of indexer/src/setup/env_export.rs. $1 and $2 are the
# serials of the two mirror targets, $3 the second one's label if not B's, $4
# the first one's mount_uuid if not its real one ('' for none).
dump_env() {
    # The quotes are output: in this unquoted heredoc they are literal and $T expands.
    # shellcheck disable=SC2016
    cat >"$S/dump-env" <<EOF
DAS_VERSION='0.7.22.3'
DAS_TARGET_COUNT=3
DAS_TARGET_0_LABEL='primary-22tb'
DAS_TARGET_0_SERIAL='SERIAL12'
DAS_TARGET_0_SERIALS='SERIAL12 SERIAL11'
DAS_TARGET_0_MOUNT_UUID='5eed0016-0000-4000-8000-000000000016'
DAS_TARGET_0_MOUNT='/mnt/backup-22tb'
DAS_TARGET_0_ROLE='primary'
DAS_TARGET_1_LABEL='system-recovery-A-2tb'
DAS_TARGET_1_SERIAL='${1%% *}'
DAS_TARGET_1_SERIALS='$1'
DAS_TARGET_1_MOUNT_UUID='${4-$UUID_A}'
DAS_TARGET_1_MOUNT='/mnt/backup-system-recovery-A'
DAS_TARGET_1_ROLE='mirror'
DAS_TARGET_1_DISPLAY_NAME='2TB Recovery A (Bay 1, SERIAL04)'
DAS_TARGET_2_LABEL='${3:-system-recovery-B-2tb}'
DAS_TARGET_2_SERIAL='$2'
DAS_TARGET_2_SERIALS='$2'
DAS_TARGET_2_MOUNT_UUID='$UUID_B'
DAS_TARGET_2_MOUNT='/mnt/backup-system-recovery-B'
DAS_TARGET_2_ROLE='mirror'
DAS_TARGET_2_DISPLAY_NAME='2TB Recovery B (Bay 4, SERIAL02)'
DAS_RECOVERY_OS_EGRESS_ORG='${EGRESS_CFG-AS64500}'
DAS_RECOVERY_OS_INSTALL_USER='${INSTALL_USER_CFG-recovery}'
${REPO_LEVEL_CFG+DAS_RECOVERY_OS_REPO_LEVEL='$REPO_LEVEL_CFG'}
${LOCAL_DOCS_ENV-DAS_RECOVERY_OS_LOCAL_DOCS_DIR='$T/local-docs'}
EOF
}

write_stubs() {
    cat >"$T/bin/virsh" <<'STUB'
#!/bin/bash
S="$STUB"
BOOT_A=aaaaaaaa-1111-4222-8333-444444444444
if [[ "${1:-}" == --connect ]]; then shift 2; fi
printf '%s\n' "$*" >>"$S/virsh.calls"
printf '%s\n' "${LC_ALL-unset}" >>"$S/virsh.lc_all"
cmd=${1:-}
shift || :
# Which domain: one domain per recovery drive. Drive B's has a state of its
# own when the test gives it one (stub/domB); the shared domain of before
# (recovery-os-updater) when a test defines it (stub/legacy).
DOMNAME=""
for a in "$@"; do
    case "$a" in recovery-os-updater*) DOMNAME=$a; break ;; esac
done
if [[ "$cmd" == define ]]; then DOMNAME=$(sed -n 's|^ *<name>\(.*\)</name>$|\1|p' "${!#}" | head -n 1); fi
case "$DOMNAME" in
    recovery-os-updater-system-recovery-B-2tb) [[ ! -d "$S/domB" ]] || S="$S/domB" ;;
    recovery-os-updater) S="$S/legacy"; mkdir -p "$S"; [[ -f "$S/states" ]] || printf 'shut off\n' >"$S/states" ;;
    recovery-os-updater-*) ;;
    "") ;;
    *) echo "UNEXPECTED domain $DOMNAME" >>"$STUB/forbidden"; exit 99 ;;
esac
nodomain() { echo "error: failed to get domain '$DOMNAME'" >&2; exit 1; }
# The guest's reporter, modelled: one line as das-vm-guard-report writes it --
# in full when its state changed (or it started), else the masks' digest.
guest_line() {
    local boot seq mode last body
    boot=$(cat "$S/guest.boot") seq=$(cat "$S/guest.seq") mode=$(cat "$S/guest.mode")
    last=$(cat "$S/guest.last" 2>/dev/null || :)
    if [[ "$mode" == "$last" ]]; then body=$(cat "$S/guest.short_$mode"); else body=$(cat "$S/guest.full_$mode"); fi
    printf '%s seq %s boot %s\n' "$body" "$((seq + 1))" "$boot"
}
guest_sent() { # the line guest_line made was written
    echo "$(($(cat "$S/guest.seq") + 1))" >"$S/guest.seq"
    cat "$S/guest.mode" >"$S/guest.last"
}
# virtlogd's rotation: the file to .0, .0 to .1, ..., a new empty file.
guest_rotate() {
    local port k
    port=$(cat "$S/guard_port")
    for ((k = 8; k >= 0; k--)); do [[ ! -e "$port.$k" ]] || mv "$port.$k" "$port.$((k + 1))"; done
    mv "$port" "$port.0"
    : >"$port"
}
# The resets this domain's watch recorded (every drive's, for no domain).
resets_seen() {
    if [[ -n "$DOMNAME" ]]; then
        grep -c '^reset ' "$DAS_RECOVERY_VM_TEST_ROOT/run/das-recovery-os-vm/${DOMNAME#recovery-os-updater-}.resets" 2>/dev/null || :
    else
        cat "$DAS_RECOVERY_VM_TEST_ROOT"/run/das-recovery-os-vm/*.resets 2>/dev/null | grep -c '^reset ' || :
    fi
}
# One look at the running guest (poll $1): what guest.script says happens at
# this poll, then the reporter's line -- unless silent.
guest_step() {
    local p act arg port skip=false n i line
    port=$(cat "$S/guard_port")
    if [[ -f "$S/guest.script" ]]; then
        while read -r p act arg; do
            [[ "$p" == "$1" ]] || continue
            case "$act" in
                silence) touch "$S/guest.silent" ;;
                talk) rm -f "$S/guest.silent" ;;
                lift) echo lifted >"$S/guest.mode" ;;
                engage) echo engaged >"$S/guest.mode" ;;
                reset)
                    # A reset: libvirt's event first, seen by the driver's watch
                    # before the new boot says anything (it never could sooner).
                    n=$(resets_seen)
                    echo reset >>"$S/reboots.pending"
                    if [[ ! -f "$S/event_dies" ]]; then
                        for ((i = 0; i < 300; i++)); do (($(resets_seen) > n)) && break; sleep 0.01; done
                    fi
                    echo "$arg" >"$S/guest.boot"
                    echo 0 >"$S/guest.seq"
                    echo engaged >"$S/guest.mode"
                    : >"$S/guest.last"
                    skip=true
                    ;;
                boot)
                    # A new boot with no reset (kexec): its first line is $arg's.
                    echo "${arg%% *}" >"$S/guest.boot"
                    i=${arg#* }
                    [[ "$i" != "$arg" ]] || i=1
                    echo "$((i - 1))" >"$S/guest.seq"
                    : >"$S/guest.last"
                    ;;
                notengaged)
                    printf 'das-vm-guard NOT engaged: btrbk.timer is not masked (loaded); seq %s boot %s\n' \
                        "$(($(cat "$S/guest.seq") + 1))" "$(cat "$S/guest.boot")" >>"$port"
                    echo "$(($(cat "$S/guest.seq") + 1))" >"$S/guest.seq"
                    : >"$S/guest.last"
                    skip=true
                    ;;
                rotate) guest_rotate ;;
                say)
                    # One line now, before what follows in this same look.
                    guest_line >>"$port"
                    guest_sent
                    ;;
                drop)
                    # virtlogd past max_backups: the oldest rotated file deleted.
                    for ((i = 9; i >= 0; i--)); do
                        if [[ -e "$port.$i" ]]; then rm -f "$port.$i"; break; fi
                    done
                    ;;
                rotate-split)
                    # A line cut in two by the rotation.
                    line=$(guest_line)
                    printf '%s' "${line:0:20}" >>"$port"
                    guest_rotate
                    printf '%s\n' "${line:20}" >>"$port"
                    guest_sent
                    skip=true
                    ;;
                truncate) : >"$port" ;;
                # A line of the reset watch's record that cannot be parsed.
                badreset) echo "reset ?" >>"$(echo "$DAS_RECOVERY_VM_TEST_ROOT"/run/das-recovery-os-vm/*.resets)" ;;
            esac
        done <"$S/guest.script"
    fi
    if [[ "$skip" != true && ! -f "$S/guest.silent" ]]; then
        guest_line >>"$port"
        guest_sent
    fi
}
case "$cmd" in
    dominfo)
        [[ -f "$S/defined" ]] || nodomain
        echo "Name:           $DOMNAME"
        # Whether a managed-save image is there: told, or one appearing once
        # the disk is attached (between the preflight and the start).
        ms=no
        if [[ -f "$S/managed_save" ]]; then ms=$(cat "$S/managed_save"); fi
        if [[ -f "$S/managed_save_at_attach" && -f "$S/attached.xml" ]]; then ms=yes; fi
        [[ "$ms" == none ]] || echo "Managed save:   $ms"
        ;;
    list)
        [[ "$*" == "--all --name" ]] || { echo "UNEXPECTED list $*" >>"$STUB/forbidden"; exit 99; }
        if [[ -f "$S/list_fail" ]]; then echo "error: failed to connect to the hypervisor" >&2; exit 1; fi
        [[ ! -f "$S/defined" ]] || echo recovery-os-updater-system-recovery-A-2tb
        if [[ -d "$S/domB" ]]; then
            [[ ! -f "$S/domB/defined" ]] || echo recovery-os-updater-system-recovery-B-2tb
        else
            [[ ! -f "$S/defined" ]] || echo recovery-os-updater-system-recovery-B-2tb
        fi
        [[ ! -f "$S/legacy/defined" ]] || echo recovery-os-updater
        echo
        ;;
    event)
        # libvirt's event stream, as the reset watch reads it: one line per
        # reset (a line in reboots.pending), until it is ended -- or dies.
        [[ "$*" == "--domain $DOMNAME --event reboot --loop" && "$DOMNAME" == recovery-os-updater-* ]] || { echo "UNEXPECTED event $*" >>"$STUB/forbidden"; exit 99; }
        echo $$ >>"$STUB/event.pids"
        # The driver starts this itself, beside the reset watch that reads it:
        # whether the driver still runs when this ends says whether the
        # driver ended it on its way out.
        driver=$PPID
        echo "started" >>"$S/event.log"
        # Slow to end on a signal (event_slow_end), as on a loaded host: the
        # driver must wait for it, not kill it -- killed, it can say nothing.
        # Or deaf to SIGTERM (event_ignores_term): only a SIGKILL ends it.
        # It ends once: a second signal while it ends (a Ctrl-C reaches it
        # beside the watch's SIGTERM) is not a second end.
        slow=0
        [[ ! -f "$S/event_slow_end" ]] || slow=1
        trap 'trap "" TERM INT HUP; ((slow == 0)) || sleep 1; if [[ -d /proc/$driver ]] && ! grep -q "^State:[[:space:]]*Z" "/proc/$driver/status" 2>/dev/null; then echo "ended while the driver ran" >>"$S/event.log"; else echo "ended after the driver" >>"$S/event.log"; fi; exit 0' TERM INT HUP
        [[ ! -f "$S/event_ignores_term" ]] || trap '' TERM
        # A SIGTERM to the driver the moment this exists (event_terms_driver):
        # as close to this virsh's start as an interrupt can come from here.
        [[ ! -f "$S/event_terms_driver" ]] || kill -TERM "$driver"
        if [[ -f "$S/event_dies" ]]; then echo "error: internal error: client socket is closed" >&2; exit 1; fi
        n=0
        while :; do
            m=$(cat "$S/reboots.pending" 2>/dev/null | wc -l)
            while ((n < m)); do
                if [[ -f "$S/event_garbled" ]]; then
                    # Output the watch does not recognise, that names a reboot.
                    echo "event 'reboot' for domain: '$DOMNAME'"
                else
                    echo "event 'reboot' for domain '$DOMNAME'"
                fi
                n=$((n + 1))
            done
            sleep 0.02 &
            wait $!
        done
        ;;
    domstats)
        # One read of the state and the vCPUs' time (libvirt: utime + stime of
        # each vCPU thread): 0 until the guest has run.
        [[ "$*" == "--state --vcpu $DOMNAME" && "$DOMNAME" == recovery-os-updater-* ]] || { echo "UNEXPECTED domstats $*" >>"$STUB/forbidden"; exit 99; }
        [[ -f "$S/defined" ]] || nodomain
        if [[ -f "$S/domstats_fail" ]]; then echo "error: failed to connect to the hypervisor" >&2; exit 1; fi
        state=$(head -n 1 "$S/states")
        case "$state" in
            running) n=1 ;;
            paused) n=3 ;;
            "in shutdown") n=4 ;;
            "shut off") n=5 ;;
            *) n=0 ;;
        esac
        printf "Domain: '%s'\n  state.state=%s\n  state.reason=1\n" "$DOMNAME" "$n"
        if [[ "$state" != "shut off" ]]; then
            printf '  vcpu.current=4\n  vcpu.maximum=4\n'
            # libvirt leaves the per-vCPU fields out when it cannot read them.
            if [[ ! -f "$S/domstats_no_vcpu" ]]; then
                ids="0 1 2 3"
                # Four time lines from three vCPUs: one id twice, or a key
                # under an id that is no vCPU's time (bd cc8h). libvirt emits
                # neither; a count of lines would take them for four.
                if [[ -f "$S/domstats_dup_vcpu" ]]; then ids="0 1 2 0"; fi
                if [[ -f "$S/domstats_sub_vcpu" ]]; then ids="0 1 2"; fi
                for i in $ids; do
                    t=0
                    if [[ -f "$S/resumed" ]] || [[ -f "$S/vcpu_ran" && "$i" == 2 ]]; then t=1530000000; fi
                    printf '  vcpu.%s.state=1\n  vcpu.%s.time=%s\n  vcpu.%s.wait=0\n' "$i" "$i" "$t" "$i"
                done
                if [[ -f "$S/domstats_sub_vcpu" ]]; then printf '  vcpu.0.x.time=0\n'; fi
            fi
        fi
        echo
        ;;
    domstate)
        [[ -f "$S/defined" ]] || nodomain
        if [[ -f "$S/domstate_fail" ]]; then echo "error: failed to connect to the hypervisor" >&2; exit 1; fi
        # A loaded host: each look at the running guest takes that many seconds.
        if [[ -f "$S/domstate_takes" && -f "$S/resumed" ]]; then sleep "$(cat "$S/domstate_takes")"; fi
        if [[ -f "$S/started" ]]; then
            # What the lock's record says while the session runs.
            line=$(head -n 1 "$DAS_RECOVERY_VM_TEST_ROOT/run/das-maintenance.lock")
            printf '%s\n' "$line" >>"$S/lock.records"
            pid=${line##* pid }
            if [[ "$line" == *" pid "* && -d "/proc/$pid" ]]; then echo alive; else echo dead; fi >>"$S/lock.records.alive"
            polls=$(($(cat "$S/polls" 2>/dev/null || echo 0) + 1))
            echo "$polls" >"$S/polls"
            if [[ -f "$S/guest.boot" && "$(head -n 1 "$S/states")" == running ]]; then
                guest_step "$polls"
            fi
            # The drive re-enumerates at the second poll: its by-id link moves.
            if [[ -f "$S/reenumerate" && "$polls" == 2 ]]; then
                read -r link target <"$S/reenumerate"
                ln -sfn "$target" "$link"
            fi
        fi
        state=$(head -n 1 "$S/states")
        if (($(wc -l <"$S/states") > 1)); then
            tail -n +2 "$S/states" >"$S/states.next" && mv "$S/states.next" "$S/states"
        fi
        printf '%s\n\n' "$state"
        ;;
    dumpxml)
        [[ -f "$S/defined" ]] || nodomain
        if [[ "${1:-}" != --inactive && -f "$S/dumpxml_live_fail" && -f "$S/started" ]]; then
            echo "error: internal error: client socket is closed" >&2
            exit 1
        fi
        # Something other than the driver resumes the domain right here.
        if [[ "${1:-}" != --inactive && -f "$S/resume_at_live_dumpxml" && -f "$S/started" ]]; then
            cp "$S/states.running" "$S/states"
            touch "$S/resumed_by_other"
        fi
        # The read takes long enough for an interrupt to land while paused.
        if [[ "${1:-}" != --inactive && -f "$S/dumpxml_live_sleep" && -f "$S/started" ]]; then
            touch "$S/in_live_dumpxml"
            sleep 10
        fi
        if [[ -f "$S/defined.xml" ]]; then
            # What was defined last, with the disk attached since in it. A
            # running domain that booted without the guard, when told so.
            while IFS= read -r line || [[ -n "$line" ]]; do
                if [[ "$line" == "  </devices>" && -f "$S/attached.xml" ]]; then sed 's/^/    /' "$S/attached.xml"; fi
                if [[ "$line" == "  </devices>" && -f "$S/cdroms.xml" ]]; then sed 's/^/    /' "$S/cdroms.xml"; fi
                if [[ "${1:-}" != --inactive && -f "$S/live_drops_guard" && -f "$S/started" && "$line" == *"<entry>"* ]]; then continue; fi
                printf '%s\n' "$line"
            done <"$S/defined.xml"
        else
            printf "<domain type='kvm' id='1'>\n  <name>%s</name>\n" "$DOMNAME"
            if [[ -f "$S/stored-os.xml" ]]; then cat "$S/stored-os.xml"; fi
            printf "  <devices>\n"
            if [[ -f "$S/attached.xml" ]]; then sed 's/^/    /' "$S/attached.xml"; fi
            if [[ -f "$S/cdroms.xml" ]]; then sed 's/^/    /' "$S/cdroms.xml"; fi
            printf "  </devices>\n</domain>\n"
        fi
        ;;
    attach-device)
        [[ "${3:-}" == --config ]] || { echo "stub: attach-device without --config" >&2; exit 98; }
        if [[ -f "$S/attach_fail" ]]; then echo "error: Failed to attach device" >&2; exit 1; fi
        cat "$2" >>"$S/attach.log"
        if grep -q "device='cdrom'" "$2"; then
            # A cdrom (provision): kept beside the disk, one block each.
            cat "$2" >>"$S/cdroms.xml"
            echo "virsh attach cdrom $(sed -n "s|.*<source file='\([^']*\)'/>.*|\1|p" "$2")" >>"$S/events"
        else
            cp "$2" "$S/attached.xml"
            echo "virsh attach" >>"$S/events"
        fi
        ;;
    detach-device)
        [[ "${3:-}" == --config ]] || { echo "stub: detach-device without --config" >&2; exit 98; }
        src=$(sed -n "s|.*<source file='\([^']*\)'/>.*|\1|p" "$2")
        grep -qF "<source file='$src'/>" "$S/cdroms.xml" 2>/dev/null || { echo "error: device not found: no cdrom $src" >&2; exit 1; }
        if [[ -f "$S/detach_cdrom_fail" ]]; then echo "error: Failed to detach device" >&2; exit 1; fi
        awk -v src="<source file='$src'/>" 'BEGIN { RS = "</disk>\n"; ORS = "" } index($0, src) == 0 && NF { print $0 "</disk>\n" }' "$S/cdroms.xml" >"$S/cdroms.next"
        mv "$S/cdroms.next" "$S/cdroms.xml"
        echo "virsh detach cdrom $src" >>"$S/events"
        ;;
    detach-disk)
        [[ "${3:-}" == --config ]] || { echo "stub: detach-disk without --config" >&2; exit 98; }
        if [[ -f "$S/detach_fail" ]]; then echo "error: Failed to detach disk" >&2; exit 1; fi
        if ! grep -qF "<source dev='$2'/>" "$S/attached.xml" 2>/dev/null; then
            echo "error: No disk found whose source path or target is $2" >&2
            exit 1
        fi
        rm -f "$S/attached.xml"
        echo "virsh detach" >>"$S/events"
        # What the reset watch recorded, before giving the disk back takes it away.
        cat "$DAS_RECOVERY_VM_TEST_ROOT"/run/das-recovery-os-vm/*.resets >"$S/resets.at_detach" 2>/dev/null || :
        echo "Disk detached successfully"
        ;;
    start)
        echo "virsh start" >>"$S/events"
        head -n 1 "$DAS_RECOVERY_VM_TEST_ROOT/run/das-maintenance.lock" >"$S/lock.record.at_start"
        cat "$DAS_RECOVERY_VM_TEST_ROOT/var/lib/das-backup/recovery-os-vm-sessions" >"$S/sessions.at_start" 2>/dev/null || :
        if [[ -f "$S/start_fail" ]]; then echo "error: Failed to start domain 'recovery-os-updater'" >&2; exit 1; fi
        [[ " $* " == *" --paused "* ]] || { echo "stub: start without --paused" >&2; echo "UNPAUSED START" >>"$STUB/forbidden"; exit 98; }
        # Started paused: the guest has executed nothing yet.
        printf 'paused\n' >"$S/states"
        if [[ -f "$S/states.after_start" ]]; then cp "$S/states.after_start" "$S/states"; fi
        touch "$S/started"
        cp "$S/defined.xml" "$S/defined.at_start.xml" 2>/dev/null || :
        # A start that says it failed although the domain did start.
        if [[ -f "$S/start_error_but_started" ]]; then echo "error: Timed out during operation: cannot acquire state change lock" >&2; exit 1; fi
        echo "Domain 'recovery-os-updater' started"
        ;;
    resume)
        echo "virsh resume" >>"$S/events"
        starts=$(($(cat "$S/resumes" 2>/dev/null || echo 0) + 1))
        echo "$starts" >"$S/resumes"
        # provision: the live system is start 1 (phase 2), the new OS start 2
        # (phase 3); guard-silent-phase<N> and agent-down-phase<N> act on one.
        cat "$DAS_RECOVERY_VM_TEST_ROOT/var/lib/das-backup/recovery-os-vm-sessions" >"$S/sessions.at_resume" 2>/dev/null || :
        cat "${DAS_RECOVERY_OS_STATE:-/nonexistent}" >/dev/null 2>&1 || :
        touch "$S/resumed"
        # From here on the domain's state cannot be read.
        if [[ -f "$S/domstate_fail_after_resume" ]]; then touch "$S/domstate_fail"; fi
        if [[ -f "$S/resume_fail" ]]; then echo "error: Failed to resume domain 'recovery-os-updater'" >&2; exit 1; fi
        cp "$S/states.running" "$S/states"
        # The guest runs: a healthy one's guard reports every mask it was given,
        # then a heartbeat at every look -- unless told otherwise.
        if grep -q "name='org.dasbackup.guard'" "$S/defined.xml" 2>/dev/null && [[ ! -f "$S/guard_silent" ]]; then
            port=$(sed -n "s|.*<source path='\([^']*\)'/>.*|\1|p" "$S/defined.xml" | head -n 1)
            printf '%s\n' "$port" >"$S/guard_port"
            if [[ -f "$S/guard_reply" ]]; then
                cp "$S/guard_reply" "$port"
            else
                masks=$(grep -o 'io\.systemd\.credential:systemd\.extra-unit\.[^=<]*=' "$S/defined.xml" | sed 's/^io\.systemd\.credential:systemd\.extra-unit\.//; s/=$//')
                n=$(grep -c . <<<"$masks")
                list=$(paste -sd, - <<<"$masks")
                digest=$(printf '%s' "$list" | sha256sum | cut -c1-16)
                for mode in engaged lifted; do
                    printf 'das-vm-guard %s %s masks %s\n' "$mode" "$n" "$list" >"$S/guest.full_$mode"
                    printf 'das-vm-guard %s %s masks sha256:%s\n' "$mode" "$n" "$digest" >"$S/guest.short_$mode"
                done
                echo "$BOOT_A" >"$S/guest.boot"
                echo 0 >"$S/guest.seq"
                echo engaged >"$S/guest.mode"
                : >"$S/guest.last"
                : >"$port"
                # Poll 0 is the resume: a guest silent from its start says so there.
                rm -f "$S/guest.silent"
                if grep -qx '0 silence' "$S/guest.script" 2>/dev/null; then touch "$S/guest.silent"; fi
                [[ ! -f "$S/guard-silent-phase$((starts + 1))" ]] || touch "$S/guest.silent"
                if [[ ! -f "$S/guest.silent" ]]; then guest_line >>"$port"; guest_sent; fi
            fi
        fi
        # The holder dies (killed, out of memory) once the VM runs.
        if [[ -f "$S/kill_holder_at_start" ]]; then kill -KILL "$(head -n 1 "$S/holder.pids")"; fi
        # ...and from now on something keeps the drive busy.
        if [[ -f "$S/busy_after_start" ]]; then touch "$S/hold_busy"; fi
        # Something on the host mounts a partition while the session runs.
        if [[ -f "$S/lsblk.mounts.sdj.after_start" ]]; then cp "$S/lsblk.mounts.sdj.after_start" "$S/lsblk.mounts.sdj"; fi
        echo "Domain 'recovery-os-updater' resumed"
        ;;
    destroy)
        # Only a domain started paused and never resumed may be destroyed:
        # it has run nothing. Anything else is a running recovery OS.
        if [[ -f "$S/resumed" || -f "$S/vcpu_ran" || ! -f "$S/started" || "$(head -n 1 "$S/states")" != paused ]]; then
            echo "destroy of a domain that was resumed, is not paused, or never started ($(head -n 1 "$S/states")): $*" >>"$STUB/forbidden"
            echo "destroy after a resume (or of one not paused, or never started): $S" >>"${DESTROY_LOG:-/dev/null}"
            exit 1
        fi
        echo "destroy, never resumed: $S" >>"${DESTROY_LOG:-/dev/null}"
        echo "virsh destroy" >>"$S/events"
        if [[ -f "$S/destroy_fail" ]]; then echo "error: Failed to destroy domain" >&2; exit 1; fi
        printf 'shut off\n' >"$S/states"
        echo "Domain 'recovery-os-updater' destroyed"
        ;;
    shutdown)
        echo "virsh shutdown" >>"$S/events"
        # A guest that drops the first N requests (firmware, boot menu, initrd).
        if [[ -f "$S/shutdown_ignore" ]] && (($(cat "$S/shutdown_ignore") > 0)); then
            echo $(($(cat "$S/shutdown_ignore") - 1)) >"$S/shutdown_ignore"
        elif [[ -f "$S/states.after_shutdown" ]]; then
            cp "$S/states.after_shutdown" "$S/states"
        elif [[ -f "$S/shutdown_takes" ]]; then
            # A slow power-off: the domain reads off that many seconds later.
            (sleep "$(cat "$S/shutdown_takes")" && printf 'shut off\n' >"$S/states") >/dev/null 2>&1 &
        elif [[ "$(tail -n 1 "$S/states")" == "shut off" ]]; then
            # A guest that ends by itself goes at once when asked: not some
            # looks later, which on a loaded host is past the driver's grace,
            # a kept session (exit 3) for the end the test expects (bd 4haj).
            # One whose states never end ignores the request.
            printf 'shut off\n' >"$S/states"
        fi
        echo "Domain 'recovery-os-updater' is being shutdown"
        ;;
    define)
        if [[ -f "$S/define_fail_guarded" ]] && grep -q 'org.dasbackup.guard' "${!#}"; then
            echo "error: Failed to define domain from ${!#}" >&2
            exit 1
        fi
        if [[ -f "$S/define_fail_plain" ]] && ! grep -q 'org.dasbackup.guard' "${!#}"; then
            echo "error: Failed to define domain from ${!#}" >&2
            exit 1
        fi
        echo "virsh define" >>"$S/events"
        # Who holds the maintenance lock while the definition changes.
        { head -n 1 "$DAS_RECOVERY_VM_TEST_ROOT/run/das-maintenance.lock" 2>/dev/null || echo "(no lock file)"; } >>"$S/lock.at_define"
        { head -n 1 "$DAS_RECOVERY_VM_TEST_ROOT/run/das-backup.lock" 2>/dev/null || echo "(no lock file)"; } >>"$S/singleton.at_define"
        touch "$S/defined"
        if [[ -f "$S/define_keeps_guard" ]] && ! grep -q 'org.dasbackup.guard' "${!#}"; then
            echo "Domain 'recovery-os-updater' defined from ${!#}"
            exit 0
        fi
        cp "${!#}" "$S/defined.xml"
        # A libvirt that keeps no SMBIOS strings.
        if [[ -f "$S/define_drops_guard" ]]; then sed -i '/<entry>/d' "$S/defined.xml"; fi
        rm -f "$S/stored-os.xml"
        echo "Domain 'recovery-os-updater' defined from ${!#}"
        ;;
    net-dumpxml)
        [[ "$*" == default ]] || { echo "UNEXPECTED net-dumpxml $*" >>"$STUB/forbidden"; exit 99; }
        if [[ -f "$STUB/net_fail" ]]; then echo "error: failed to get network 'default'" >&2; exit 1; fi
        if [[ -f "$STUB/net.xml" ]]; then cat "$STUB/net.xml"; exit 0; fi
        printf "<network>\n  <name>default</name>\n  <forward mode='nat'/>\n  <ip address='192.168.122.1' netmask='255.255.255.0'>\n    <dhcp>\n      <range start='192.168.122.2' end='192.168.122.254'/>\n    </dhcp>\n  </ip>\n</network>\n"
        ;;
    undefine)
        [[ "$*" == "--nvram recovery-os-updater" ]] || { echo "UNEXPECTED undefine $*" >>"$STUB/forbidden"; exit 99; }
        [[ -f "$S/defined" ]] || nodomain
        echo "virsh undefine $DOMNAME" >>"$STUB/events"
        if [[ -f "$S/undefine_fail" ]]; then echo "error: Failed to undefine domain" >&2; exit 1; fi
        rm -f "$S/defined"
        echo "Domain '$DOMNAME' has been undefined"
        ;;
    snapshot-list)
        [[ "${1:-}" == --name ]] || { echo "UNEXPECTED snapshot-list $*" >>"$STUB/forbidden"; exit 99; }
        [[ -f "$S/defined" ]] || nodomain
        cat "$S/snapshots" 2>/dev/null || :
        echo
        ;;
    qemu-agent-command)
        # The recovery OS's guest agent, modelled: guest-ping, guest-shutdown,
        # guest-exec (the driver's own scripts recognised by their shape, never
        # run here) and guest-exec-status. agent_down: it never answers.
        [[ "${2:-}" == --timeout ]] || { echo "UNEXPECTED qemu-agent-command $*" >>"$STUB/forbidden"; exit 99; }
        json=${!#}
        printf '%s\n' "$json" >>"$S/agent.calls"
        if [[ -f "$S/agent_down" || -f "$S/agent-down-phase$(($(cat "$S/resumes" 2>/dev/null || echo 0) + 1))" || "$(head -n 1 "$S/states")" != running ]]; then
            echo "error: Guest agent is not responding: QEMU guest agent is not connected" >&2
            exit 1
        fi
        what=$(jq -r '.execute' <<<"$json")
        mkdir -p "$S/ge"
        case "$what" in
            guest-ping) echo '{"return":{}}' ;;
            guest-shutdown)
                echo "guest shutdown" >>"$STUB/events"
                if [[ ! -f "$S/guest_ignores_shutdown" ]]; then printf 'shut off\n' >"$S/states"; fi
                echo '{"return":{}}'
                ;;
            guest-exec)
                path=$(jq -r '.arguments.path' <<<"$json")
                script=$(jq -r '.arguments.arg[1] // .arguments.arg[0] // empty' <<<"$json")
                n=$(($(cat "$S/ge/next" 2>/dev/null || echo 1000)))
                echo $((n + 1)) >"$S/ge/next"
                rc=0 out="" err=""
                if [[ "$path" == /usr/bin/systemctl && "$script" == reboot ]]; then
                    # A reboot: libvirt's reset event first, then the new boot.
                    echo "guest reboot" >>"$STUB/events"
                    before=$(resets_seen)
                    echo reset >>"$S/reboots.pending"
                    for ((i = 0; i < 300; i++)); do (($(resets_seen) > before)) && break; sleep 0.01; done
                    if [[ ! -f "$S/reboot_unguarded" ]]; then
                        echo "${REBOOT_BOOT:-bbbbbbbb-1111-4222-8333-444444444444}" >"$S/guest.boot"
                        echo 0 >"$S/guest.seq"
                        echo engaged >"$S/guest.mode"
                        : >"$S/guest.last"
                    else
                        touch "$S/guest.silent"
                    fi
                elif [[ "$script" == *"systemd-run --quiet --collect --no-block --unit=das-vm-update-"* ]]; then
                    unit=${script##*--unit=das-vm-update-}
                    unit=${unit%% *}
                    k=${unit%%-*}
                    stage=${unit#*-}
                    echo "$stage" >>"$STUB/stages.log"
                    echo "$stage" >"$S/ge/stage.$k"
                    b64=$(sed -n "s#.*printf '%s' '\([^']*\)' | base64 -d >/run/das-vm-update/$k\.sh.*#\1#p" <<<"$script")
                    printf '%s' "$b64" | base64 -d >"$STUB/stage.$stage.sh" 2>/dev/null || :
                    echo 0 >"$S/ge/probes.$k"
                    if [[ -f "$STUB/stage.$stage.launch_fails" ]]; then rc=1 out="Failed to start transient service unit"; fi
                    # What goes wrong as the step starts: found at the next look.
                    [[ ! -f "$STUB/stage.$stage.powers_off" ]] || touch "$S/ge/then_off"
                    [[ ! -f "$STUB/stage.$stage.breaks_guard" ]] || echo "no report line" >>"$(cat "$S/guard_port")"
                    [[ ! -f "$STUB/stage.$stage.kills_holder" ]] || kill -KILL "$(tail -n 1 "$STUB/holder.pids")"
                    case "$stage" in
                        guard-lift) echo lifted >"$S/guest.mode" ;;
                        guard-engage) echo engaged >"$S/guest.mode" ;;
                    esac
                elif [[ "$script" == *"/run/das-vm-update/"*".rc ]; then r=\$(cat"* ]]; then
                    k=${script#*/run/das-vm-update/}
                    k=${k%%.rc*}
                    stage=$(cat "$S/ge/stage.$k")
                    off=${script#*tail -c +}
                    off=${off%% *}
                    p=$(($(cat "$S/ge/probes.$k") + 1))
                    echo "$p" >"$S/ge/probes.$k"
                    # Each step ends at its second look, or when told.
                    want=$(cat "$STUB/stage.$stage.polls" 2>/dev/null || echo 2)
                    full=$(cat "$STUB/stage.$stage.out" 2>/dev/null || printf 'did %s\n' "$stage")
                    r=""
                    if ((p >= want)); then r=$(cat "$STUB/stage.$stage.rc" 2>/dev/null || echo 0); fi
                    if [[ -f "$STUB/stage.$stage.hangs" ]]; then r=""; fi
                    chunk=$(printf '%s' "$full" | tail -c +"$off" | head -c 65536 | base64 -w0)
                    out=$(printf 'rc=%s\n%s\n' "$r" "$chunk")
                    # The probe's own head missing for an instant (coreutils
                    # being replaced): its shell's complaint on stderr, no
                    # chunk -- for the first N looks (stage.<step>.probe_garbage),
                    # or, as a variant, the complaint where the status goes.
                    garbage=$(cat "$STUB/stage.$stage.probe_garbage" 2>/dev/null || echo 0)
                    if ((p <= garbage)); then
                        if [[ -f "$STUB/stage.$stage.probe_garbage_rc" ]]; then
                            out=$'rc=/bin/sh: line 1: head: command not found\n'
                        else
                            out=$'rc=\n\n' err=$'/bin/sh: line 1: head: command not found\n'
                        fi
                    fi
                elif [[ "$script" == *'/sys/class/net/'*'/carrier'* ]]; then
                    # The NICs and their carriers (bd z9zf): guest.carrier
                    # when a test sets one, else one NIC with a carrier.
                    echo carrier >>"$S/carrier.probes"
                    out=$(cat "$S/guest.carrier" 2>/dev/null || echo "enp1s0 1")
                elif [[ "$script" == "cat /proc/sys/kernel/random/boot_id" ]]; then
                    out=$(cat "$S/guest.boot")
                elif [[ "$script" == "uname -r" ]]; then
                    out=$(cat "$STUB/guest.kernel" 2>/dev/null || echo 7.2.9-1-cachyos)
                elif [[ "$script" == "cat /run/das-recovery-state/status" ]]; then
                    out=$(cat "$STUB/guest.sync-status" 2>/dev/null || echo "no state snapshot")
                elif [[ "$script" == "test ! -e /var/lib/das-backup/backup-index.db" ]]; then
                    [[ ! -f "$STUB/guest.db" ]] || rc=1
                elif [[ "$script" == "test -e /var/lib/das-backup/backup-index.db" ]]; then
                    [[ -f "$STUB/guest.db" ]] || rc=1
                elif [[ "$script" == *"/run/das-provision/proof"* ]]; then
                    # the newest COMPLETE das-state snapshot on the drive's p2
                    out="newest=$(cat "$STUB/guest.das-state" 2>/dev/null || echo none)"
                elif [[ "$script" == "pgrep -x kwin_wayland" || "$script" == "pgrep -x plasmashell" ]]; then
                    running=$(cat "$STUB/guest.pgrep" 2>/dev/null || echo "kwin_wayland plasmashell")
                    [[ " $running " == *" ${script#pgrep -x } "* ]] && out=4242 || rc=1
                else
                    echo "UNEXPECTED guest-exec $path $script" >>"$STUB/forbidden"
                    rc=127
                fi
                jq -cn --argjson rc "$rc" --arg out "$(printf '%s' "$out" | base64 -w0)" --arg err "$(printf '%s' "${err:-}" | base64 -w0)" \
                    '{return: {exited: true, exitcode: $rc, "out-data": $out, "err-data": $err}}' >"$S/ge/$n.json"
                echo "{\"return\":{\"pid\":$n}}"
                ;;
            guest-exec-status)
                pid=$(jq -r '.arguments.pid' <<<"$json")
                cat "$S/ge/$pid.json" 2>/dev/null || { echo "error: internal error: Invalid parameter 'pid'" >&2; exit 1; }
                if [[ -f "$S/ge/then_off" ]]; then rm -f "$S/ge/then_off"; printf 'shut off\n' >"$S/states"; fi
                ;;
            *) echo "UNEXPECTED agent $what" >>"$STUB/forbidden"; exit 99 ;;
        esac
        ;;
    domif-setlink)
        # The host's link toggle (bd z9zf): <domain> <mac> up|down.
        # setlink.fails: libvirt refuses; setlink.fixes: the NIC has a
        # carrier once the link comes up again.
        echo "virsh domif-setlink $3" >>"$STUB/events"
        printf '%s\n' "$*" >>"$S/setlink.calls"
        if [[ -f "$S/setlink.fails" ]]; then echo "error: Requested operation is not valid" >&2; exit 1; fi
        if [[ "$3" == up && -f "$S/setlink.fixes" ]]; then echo "enp1s0 1" >"$S/guest.carrier"; fi
        echo "Device updated successfully"
        ;;
    screenshot)
        printf 'P6\n1 1\n255\n...' >"$2"
        echo "Screenshot saved to $2, with type of image/x-portable-pixmap"
        ;;
    *)
        echo "stub virsh: unexpected '$cmd $*'" >&2
        echo "UNEXPECTED $cmd $*" >>"$STUB/forbidden"
        exit 99
        ;;
esac
STUB

    cat >"$T/bin/lsblk" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$STUB/lsblk.calls"
dev=${!#}
name=$(basename "$dev")
case "$*" in
    *"-o TYPE,SERIAL"*)
        cat "$STUB/lsblk.typeserial.$name" 2>/dev/null || { echo "lsblk: $dev: not a block device" >&2; exit 32; }
        ;;
    *"-o TYPE "*)
        cat "$STUB/lsblk.type.$name" 2>/dev/null || { echo "lsblk: $dev: not a block device" >&2; exit 32; }
        ;;
    *"-o PARTUUID "*)
        cat "$STUB/lsblk.partuuid.$name" 2>/dev/null || { echo "lsblk: $dev: not a block device" >&2; exit 32; }
        ;;
    *"-o UUID "*)
        cat "$STUB/lsblk.uuid.$name" 2>/dev/null || { echo "lsblk: $dev: not a block device" >&2; exit 32; }
        ;;
    *"-o NAME,MOUNTPOINTS"*)
        if [[ -f "$STUB/lsblk_mounts_fail" ]]; then echo "lsblk: $dev: failed to read" >&2; exit 1; fi
        if [[ -f "$STUB/lsblk.mounts.$name" ]]; then
            cat "$STUB/lsblk.mounts.$name"
        else
            printf '%s \n%s1 \n%s2 \n' "$name" "$name" "$name"
        fi
        ;;
    *) echo "stub lsblk: unexpected $*" >&2; exit 99 ;;
esac
STUB

    cat >"$T/bin/systemctl" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$STUB/systemctl.calls"
if [[ "$1" == show ]]; then
    # show -p MainPID -p SuccessExitStatus -p Restart -- <unit>: the lines in
    # stub/unit.show.<unit>, @DRIVER@ standing for the driver's pid (the
    # topmost bash ancestor running recovery-os-vm.sh: a subshell of it has
    # the same command line, timeout above it another comm).
    [[ -f "$STUB/systemctl_show_fail" ]] && { echo "Failed to get properties: Connection timed out" >&2; exit 1; }
    unit=${!#}
    [[ -f "$STUB/unit.show.$unit" ]] || { echo "stub systemctl: no show answer for $unit" >&2; exit 99; }
    pid=$PPID drv=""
    while ((pid > 1)); do
        # The driver's own bash: its script argument (argv[1]) IS the driver.
        # Not any shell whose command line merely names it (bash -c '... shellcheck
        # scripts/recovery-os-vm.sh ...' above the suite was taken for it).
        if [[ "$(cat /proc/$pid/comm 2>/dev/null)" == bash ]] && [[ "$(tr '\0' '\n' </proc/$pid/cmdline 2>/dev/null | sed -n 2p)" == */recovery-os-vm.sh ]]; then drv=$pid; fi
        pid=$(ps -o ppid= -p "$pid" 2>/dev/null | tr -d ' ') || break
        [[ -n "$pid" ]] || break
    done
    sed "s/@DRIVER@/$drv/" "$STUB/unit.show.$unit"
    exit 0
fi
if [[ "$1" != is-active ]]; then echo "stub systemctl: unexpected $*" >&2; exit 99; fi
if [[ -f "$STUB/systemctl_fail" ]]; then echo "Failed to connect to bus" >&2; exit 1; fi
shift
rc=0
for unit in "$@"; do
    state=$(cat "$STUB/unit.$unit" 2>/dev/null || echo inactive)
    echo "$state"
    [[ "$state" == active ]] || rc=3
done
exit "$rc"
STUB

    cat >"$T/bin/btrfs" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$STUB/btrfs.calls"
# Whether the driver still holds the maintenance lock while it rescans.
if "$REAL_FLOCK" -n "$DAS_RECOVERY_VM_TEST_ROOT/run/das-maintenance.lock" true; then
    echo "btrfs scan (lock free)" >>"$STUB/events"
else
    echo "btrfs scan (lock held)" >>"$STUB/events"
fi
if [[ -f "$STUB/scan_fail" ]]; then echo "ERROR: device scan failed" >&2; exit 1; fi
exit 0
STUB

    # The stub holder: what `btrdasd recovery-os hold-disk` does, minus the
    # disk. It waits on a FIFO of its own instead of a child `sleep`, so no
    # child of it can keep the inherited lock open after it exits.
    cat >"$T/bin/btrdasd" <<'STUB'
#!/bin/bash
case "${1:-} ${2:-}" in
    "config dump-env")
        if [[ -f "$STUB/dumpenv_fail" ]]; then echo "Error: cannot read config" >&2; exit 1; fi
        cat "$STUB/dump-env"
        ;;
    "recovery-os hold-disk")
        # The real holder blocks SIGINT, SIGTERM and SIGHUP and waits for
        # them, so a SIGINT reaches it whatever disposition it inherited --
        # and bash starts asynchronous commands with SIGINT ignored, which a
        # shell cannot trap. Start from default dispositions, like the real
        # one, or a Ctrl-C that would end the real hold would miss this one.
        if [[ -z "${STUB_DEFAULT_SIGNALS:-}" ]]; then
            STUB_DEFAULT_SIGNALS=1 exec env --default-signal "$0" "$@"
        fi
        dev=$4
        echo "$$" >>"$STUB/holder.pids"
        echo "hold-disk $dev" >>"$STUB/holder.calls"
        if [[ -f "$STUB/hold_busy" ]]; then
            # Busy for one claim only.
            if [[ -f "$STUB/busy_once" ]]; then rm -f "$STUB/hold_busy"; fi
            echo "Error: cannot hold $dev: $dev is in use — mounted or held by another program" >&2
            exit 2
        fi
        stat=$(</proc/$$/stat)
        read -r _ _ _ sid _ <<<"${stat##*) }"
        if [[ "$sid" == "$$" ]]; then echo "holder in its own session" >>"$STUB/events"; fi
        pwd >"$STUB/holder.cwd"
        # (no lock file at all when a test starts a holder by hand)
        head -n 1 "$DAS_RECOVERY_VM_TEST_ROOT/run/das-maintenance.lock" 2>/dev/null >"$STUB/lock.record.at_hold" || :
        if "$REAL_FLOCK" -n "$DAS_RECOVERY_VM_TEST_ROOT/run/das-maintenance.lock" true; then
            echo "holder started (lock free)" >>"$STUB/events"
        else
            echo "holder started (lock held)" >>"$STUB/events"
        fi
        fifo="$STUB/holder.$$.fifo"
        mkfifo "$fifo"
        exec 7<>"$fifo"
        rm -f "$fifo"
        if [[ -f "$STUB/holder_ignores_term" ]]; then
            trap '' TERM INT HUP
        else
            trap 'echo "holder released" >>"$STUB/events"; echo "released $dev on SIGTERM" >&2; exit 0' TERM INT HUP
        fi
        echo "held $dev pid $$"
        while :; do read -r -t 1 -u 7 _ || :; done
        ;;
    "recovery-os clear-drive")
        # What `btrdasd recovery-os clear-drive` is asked, under what lock,
        # and whether the disk holder already claimed the drive; its answer
        # is the test's: cleardrive.out printed, cleardrive.rc the status
        # (default 2, CANNOT-RUN), cleardrive.unmount takes the disk's
        # mounts away (lsblk.mounts.<name>) as an unmount would.
        printf '%s fd=%s\n' "$*" "${DAS_MAINTENANCE_LOCK_FD:-}" >>"$STUB/cleardrive.calls"
        if "$REAL_FLOCK" -n "$DAS_RECOVERY_VM_TEST_ROOT/run/das-maintenance.lock" true; then
            echo free >>"$STUB/cleardrive.lock"
        else
            echo held >>"$STUB/cleardrive.lock"
        fi
        if [[ -e "$STUB/holder.calls" ]]; then echo after-holder >>"$STUB/cleardrive.holder"; else echo before-holder >>"$STUB/cleardrive.holder"; fi
        if [[ -f "$STUB/cleardrive.rc" ]]; then
            cat "$STUB/cleardrive.out"
            if [[ -f "$STUB/cleardrive.unmount" && "$*" != *--report-only* ]]; then rm -f "$STUB"/lsblk.mounts.sdj "$STUB"/lsblk.mounts.sdk; fi
            exit "$(<"$STUB/cleardrive.rc")"
        fi
        echo "CLEAR DRIVE: CANNOT-RUN  (stub: no answer scripted)"
        exit 2
        ;;
    *) echo "stub btrdasd: unexpected $*" >&2; exit 99 ;;
esac
STUB

    cat >"$T/bin/logger" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$STUB/logger.calls"
# The instant the driver says it let the lock go: is it free? (Nothing it
# started -- the reset watch included -- may still hold its descriptor.)
if [[ "$*" == *"released the DAS maintenance lock"* ]]; then
    if "$REAL_FLOCK" -n "$DAS_RECOVERY_VM_TEST_ROOT/run/das-maintenance.lock" true; then echo free; else echo held; fi >>"$STUB/lock.at_release"
fi
STUB

    cat >"$T/bin/sync" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$STUB/sync.calls"
STUB

    cat >"$T/bin/stat" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$STUB/stat.calls"
# A device the test describes; anything else is the real stat (the report).
if [[ -f "$STUB/stat.$(basename "${!#}")" ]]; then cat "$STUB/stat.$(basename "${!#}")"; exit 0; fi
exec "$REAL_STAT" "$@"
STUB

    cat >"$T/bin/id" <<'STUB'
#!/bin/bash
if [[ -f "$STUB/not_root" ]]; then echo 1000; else echo 0; fi
STUB

    cat >"$T/bin/magick" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$STUB/magick.calls"
out=${!#}
printf 'PNG' >"${out#png:}"
STUB

    cat >"$T/bin/flock" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$STUB/flock.calls"
exec "$REAL_FLOCK" "$@"
STUB

    # systemd-run --scope registers a transient scope holding its own pid and
    # then execs the command in place: the same pid, every open descriptor
    # kept (measured with a --user scope; see the 7wb report). The stub does
    # the second half. Variants: it fails, or it forks (so the pid it leaves
    # in $! is not the holder's).
    cat >"$T/bin/systemd-run" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$STUB/systemd-run.calls"
if [[ -f "$STUB/systemd_run_orphan" ]]; then
    (exec -a "orphan-runner $STUB" sleep 30) &
    echo $! >"$STUB/orphan.pid"
    echo "Failed to start transient scope unit: Connection timed out" >&2
    exit 1
fi
if [[ -f "$STUB/systemd_run_fail" ]]; then
    echo "Failed to start transient scope unit: Unit das-recovery-os-holder.scope already exists." >&2
    exit 1
fi
scope=false unit=""
while (($#)); do
    case "$1" in
        --scope) scope=true ;;
        --unit=*) unit=${1#--unit=} ;;
        --quiet | --expand-environment=no | --collect | --description=* | --property=* | --setenv=*) ;;
        --) shift; break ;;
        *) echo "stub systemd-run: unexpected option $1" >&2; exit 98 ;;
    esac
    shift
done
if [[ "$scope" != true ]]; then
    # session --detach: a transient service unit. Recorded, never run here.
    [[ -n "$unit" ]] || { echo "stub systemd-run: needs --unit" >&2; exit 98; }
    if [[ -f "$STUB/systemd_run_detach_fail" ]]; then echo "Failed to start transient service unit: Unit $unit.service already exists." >&2; exit 1; fi
    exit 0
fi
if [[ -z "$unit" ]]; then echo "stub systemd-run: needs --scope and --unit" >&2; exit 98; fi
echo active >"$STUB/unit.$unit.scope"
if [[ -f "$STUB/systemd_run_forks" ]]; then
    "$@" &
    wait $!
    exit $?
fi
exec "$@"
STUB

    # ip: the egress rule (rules at priority 5100 kept one "subnet/len" a
    # line in stub/ip.rules). Variants: show, add or del fails; an add that
    # says it worked and put nothing in place.
    cat >"$T/bin/ip" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$STUB/ip.calls"
rules="$STUB/ip.rules"
case "$*" in
    "-j rule show priority 5100")
        if [[ -f "$STUB/ip_show_fail_next" ]]; then rm -f "$STUB/ip_show_fail_next"; echo "RTNETLINK answers: Operation not permitted" >&2; exit 2; fi
        if [[ -f "$STUB/ip_show_fail" ]]; then echo "RTNETLINK answers: Operation not permitted" >&2; exit 2; fi
        printf '['
        sep=""
        while read -r r; do
            [[ -n "$r" ]] || continue
            printf '%s{"priority":5100,"src":"%s","srclen":%s,"table":"main"}' "$sep" "${r%/*}" "${r#*/}"
            sep=,
        done < <(cat "$rules" 2>/dev/null)
        printf ']\n'
        ;;
    "rule show priority 5100")
        if [[ -f "$STUB/ip_show_fail" ]]; then echo "RTNETLINK answers: Operation not permitted" >&2; exit 2; fi
        while read -r r; do [[ -z "$r" ]] || printf '5100:\tfrom %s lookup main\n' "$r"; done < <(cat "$rules" 2>/dev/null)
        ;;
    "rule add from "*" lookup main priority 5100")
        if [[ -f "$STUB/ip_add_fail" ]]; then echo "RTNETLINK answers: Operation not permitted" >&2; exit 2; fi
        read -r _ _ _ subnet _ <<<"$*"
        [[ -f "$STUB/ip_add_noop" ]] || echo "$subnet" >>"$rules"
        if [[ -f "$STUB/ip_show_fail_after_add" ]]; then touch "$STUB/ip_show_fail_next"; fi
        ;;
    "rule del from "*" lookup main priority 5100")
        if [[ -f "$STUB/ip_del_fail" ]]; then echo "RTNETLINK answers: Operation not permitted" >&2; exit 2; fi
        read -r _ _ _ subnet _ <<<"$*"
        if ! grep -qxF -- "$subnet" "$rules" 2>/dev/null; then echo "RTNETLINK answers: No such file or directory" >&2; exit 2; fi
        awk -v s="$subnet" '$0 == s && !done { done = 1; next } { print }' "$rules" >"$rules.new" && mv "$rules.new" "$rules"
        ;;
    *) echo "stub ip: unexpected $*" >&2; echo "UNEXPECTED ip $*" >>"$STUB/forbidden"; exit 99 ;;
esac
STUB

    # socat for the console bridge: a real listening socket at the path its
    # UNIX-LISTEN names, accepting once; "socat" in its command line, as the
    # real one's. Only the options it is given shape the socket, as socat's
    # do: mode= is applied, else the umask decides; user= is applied (this
    # suite runs unprivileged, so only to the runner itself), else the socket
    # would be root's -- which an unprivileged stub cannot make, so it says so
    # and makes none. unlink-early removes what is at the path first; an
    # option it does not know is refused, as socat refuses one.
    cat >"$T/bin/socat" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$STUB/socat.calls"
if [[ -f "$STUB/socat_fail" ]]; then echo "socat: E bind: Permission denied" >&2; exit 1; fi
exec -a socat python3 -c '
import os, pwd, socket, sys
addr = sys.argv[1]
if not addr.startswith("UNIX-LISTEN:"):
    sys.exit("socat stub: E first address is not UNIX-LISTEN")
path, *opts = addr[len("UNIX-LISTEN:"):].split(",")
o = {}
for opt in opts:
    k, _, v = opt.partition("=")
    if k not in ("mode", "user", "group", "unlink-early"):
        sys.exit("socat stub: E unknown option " + k)
    o[k] = v
if "user" not in o:
    sys.exit("socat stub: E no user= -- the socket would be root\x27s")
uid = int(o["user"]) if o["user"].isdigit() else pwd.getpwnam(o["user"]).pw_uid
gid = int(o["group"]) if o.get("group", "").isdigit() else -1
if "unlink-early" in o:
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
s = socket.socket(socket.AF_UNIX)
s.bind(path)
if "mode" in o:
    os.chmod(path, int(o["mode"], 8))
os.chown(path, uid, gid)
s.listen(1)
c, _ = s.accept()
c.close()
' "$@"
STUB

    chmod +x "$T/bin/"*
}

driver_env() {
    # GUARD_SECS=default: the knob left unset, so the driver's own default runs.
    # GRACE: how long a guest that ignores the shutdown request is waited for.
    # No other test depends on it: a stub guest that obeys is off at the first
    # look after the request, however long that look takes (bd 4haj).
    local guard=(DAS_RECOVERY_VM_GUARD_SECS="${GUARD_SECS:-2}")
    if [[ "${GUARD_SECS:-}" == default ]]; then guard=(); fi
    env -u DAS_RECOVERY_OS_STATE -u DAS_RECOVERY_VM_GUARD_SECS ${OS_STATE:+DAS_RECOVERY_OS_STATE="$OS_STATE"} \
        PATH="${DRIVER_PATH:-$T/bin:$PATH}" STUB="$S" REAL_FLOCK="$REAL_FLOCK" REAL_STAT="$REAL_STAT" \
        DAS_RECOVERY_VM_TEST_ROOT="$T" BTRDASD_BIN="$T/bin/btrdasd" \
        DAS_RECOVERY_VM_POLL_SECS="${POLL:-0.05}" DAS_RECOVERY_VM_MINUTE_SECS=1 DAS_RECOVERY_VM_GRACE_SECS="${GRACE:-3}" \
        DAS_RECOVERY_VM_RESEND_SECS="${RESEND:-30}" DAS_RECOVERY_VM_CLOCK_GAP_SECS="${CLOCK_GAP:-30}" "${guard[@]}" \
        ${LOOP:+DAS_RECOVERY_VM_TEST_LOOP="$LOOP"} ${DRIVER_EXTRA_ENV[@]+"${DRIVER_EXTRA_ENV[@]}"} "$@"
}

# Run the driver to completion: OUT is stdout and stderr together, RC its
# status. Bounded, so a driver that hangs fails its test instead of the suite
# never ending (124 or 137 then, never an expected status).
run_driver() {
    RC=0
    OUT="$(driver_env timeout -k 5 "${DRIVER_TIMEOUT:-60}" bash "$DRIVER" "$@" 2>&1)" || RC=$?
}

# A PATH with the stubs and only the real tools the driver needs up to its
# check for systemd-run -- none of which is systemd-run.
minimal_path() {
    local t
    mkdir -p "$T/sysbin"
    for t in bash env timeout readlink dirname basename cat head tr; do
        ln -sf "$(command -v "$t")" "$T/sysbin/$t"
    done
    printf '%s' "$T/bin:$T/sysbin"
}

# How frb's readers name the lock's holder -- maintenance_holder() in its
# backup-run.sh, holder_from_note() in its maintenance.rs: the record's first
# line, and whether the pid it ends with still runs.
frb_reader() {
    local line="" pid
    IFS= read -r line <"$LOCK" || :
    if [[ -z "$line" ]]; then
        echo "an unknown holder"
        return
    fi
    pid="${line##* pid }"
    if [[ "$line" != *" pid "* || ! "$pid" =~ ^[[:digit:]]+$ ]]; then
        echo "an unknown holder (last recorded: $line)"
    elif [[ -d "/proc/$pid" ]]; then
        echo "$line"
    else
        echo "an unknown holder (the last recorded holder, $line, is no longer running)"
    fi
}

lock_state() {
    if "$REAL_FLOCK" -n "$LOCK" true; then echo free; else echo held; fi
}

file() { cat "$1" 2>/dev/null || :; }

# Another job holding the maintenance lock. The marker is written only once
# its flock has succeeded -- inside an `if`, so set -e cannot end the
# subshell before it sleeps -- and the tests wait for that marker, never for
# a lock state that something else could produce.
start_blocker() {
    (
        exec 9<>"$LOCK"
        if "$REAL_FLOCK" -n 9; then : >"$S/blocker.locked"; fi
        exec sleep 30
    ) &
    blocker=$!
    for ((i = 0; i < 200; i++)); do [[ -e "$S/blocker.locked" ]] && break; sleep 0.05; done
}
blocker_holds() {
    if [[ -e "$S/blocker.locked" ]]; then lock_state; else echo "the blocker never took the lock"; fi
}
stop_blocker() {
    kill "$blocker" 2>/dev/null || :
    wait "$blocker" 2>/dev/null || :
}
# The same blocker on another lock file ($1), for the singleton.
start_blocker_at() {
    (
        exec 9<>"$1"
        if "$REAL_FLOCK" -n 9; then : >"$S/blocker.locked"; fi
        exec sleep 30
    ) &
    blocker=$!
    for ((i = 0; i < 200; i++)); do [[ -e "$S/blocker.locked" ]] && break; sleep 0.05; done
}
# free or held, as a fresh process sees the lock file $1 (a missing file: free).
lock_at() {
    if [[ ! -e "$1" ]] || "$REAL_FLOCK" -n "$1" true; then echo free; else echo held; fi
}
events() { tr '\n' '|' <"$S/events"; }
holder_pid() { head -n 1 "$STATE/system-recovery-$1-2tb.holder" 2>/dev/null || :; }
alive() {
    if [[ -n "$1" && "$(tr '\0' ' ' 2>/dev/null <"/proc/$1/cmdline")" == *hold-disk* ]]; then echo alive; else echo gone; fi
}

# Signal $1 to every process in process group $2 but pid $3, found by
# provenance (/proc/<pid>/stat's pgrp), never by name.
signal_group_but() {
    local f st p g
    for f in /proc/[0-9]*/stat; do
        { read -r st <"$f"; } 2>/dev/null || continue
        p=${f#/proc/}
        p=${p%/stat}
        st=${st##*) }
        read -r _ _ g _ <<<"$st"
        [[ "$g" == "$2" && "$p" != "$3" ]] || continue
        kill -"$1" "$p" 2>/dev/null || :
    done
}

# The driver in the background, then Ctrl-C as a terminal sends it: SIGINT to
# its whole process group, once it is waiting for the guest. `set -m` gives
# the job a process group of its own (and keeps SIGINT deliverable to an
# asynchronous command at all). The holder, in its own session, is not in
# that group -- which is the point.
run_interrupted() {
    local i dpid
    RC=0
    set -m
    env -u DAS_RECOVERY_OS_STATE PATH="$T/bin:$PATH" STUB="$S" REAL_FLOCK="$REAL_FLOCK" REAL_STAT="$REAL_STAT" \
        DAS_RECOVERY_VM_TEST_ROOT="$T" BTRDASD_BIN="$T/bin/btrdasd" \
        DAS_RECOVERY_VM_POLL_SECS="${POLL:-0.05}" DAS_RECOVERY_VM_MINUTE_SECS=1 DAS_RECOVERY_VM_GRACE_SECS="${GRACE:-3}" \
        DAS_RECOVERY_VM_RESEND_SECS="${RESEND:-30}" DAS_RECOVERY_VM_GUARD_SECS="${GUARD_SECS:-2}" \
        DAS_RECOVERY_VM_CLOCK_GAP_SECS="${CLOCK_GAP:-30}" \
        bash "$DRIVER" "$@" >"$T/driver.out" 2>&1 &
    dpid=$!
    set +m
    for ((i = 0; i < 200; i++)); do
        if [[ -n "${WAIT_FILE:-}" ]]; then
            [[ ! -e "$WAIT_FILE" ]] || break
        elif grep -q 'waiting for the recovery OS to be shut down in its VM' "$T/driver.out"; then
            break
        fi
        sleep 0.05
    done
    sleep 0.2
    # What happens in the guest in the instant before the signal.
    if [[ -n "${BEFORE_SIG:-}" ]]; then eval "$BEFORE_SIG"; fi
    if [[ -n "${SIG_SPARE_DRIVER:-}" ]]; then
        # The group's signal as bash loses it (bd gbgj): every process in
        # the group gets it but the driver's own shell, whose copy bash
        # drops when it lands while the shell waits for a command
        # substitution's child that then ends normally.
        signal_group_but "${SIG:-INT}" "$dpid" "$dpid"
    else
        kill -"${SIG:-INT}" -- "-$dpid" 2>/dev/null || echo "(the driver had exited before SIG${SIG:-INT})" >>"$T/driver.out"
    fi
    # A second signal at once, to the driver's shell alone: as the copy it
    # lost, sent again.
    if [[ -n "${SIG_AGAIN:-}" ]]; then kill -"${SIG:-INT}" "$dpid" 2>/dev/null || :; fi
    # A backstop against a driver that never ends, not a measure of how fast
    # it winds down: 30 s was too short on a loaded host (CI on 63ab2a3b ran
    # beside a backup, the whole suite three times slower, and the two-drive
    # case was killed here at exit 137; bd DAS-Backup-Manager-uk3v.1).
    for ((i = 0; i < 3600; i++)); do
        kill -0 "$dpid" 2>/dev/null || break
        sleep 0.05
    done
    if kill -0 "$dpid" 2>/dev/null; then
        kill -KILL -- "-$dpid" 2>/dev/null || :
        echo "(the driver did not exit within 180s of SIGINT)" >>"$T/driver.out"
    fi
    wait "$dpid" || RC=$?
    OUT="$(cat "$T/driver.out")"
}

# The driver in the background, stopped -- SIGSTOP to its whole process
# group, the guest's stand-ins with it, as a host suspend stops everything --
# for STOP_SECS once it waits for the guest, then let go on to its end.
run_stopped() {
    local i dpid
    RC=0
    set -m
    env -u DAS_RECOVERY_OS_STATE PATH="$T/bin:$PATH" STUB="$S" REAL_FLOCK="$REAL_FLOCK" REAL_STAT="$REAL_STAT" \
        DAS_RECOVERY_VM_TEST_ROOT="$T" BTRDASD_BIN="$T/bin/btrdasd" \
        DAS_RECOVERY_VM_POLL_SECS="${POLL:-0.05}" DAS_RECOVERY_VM_MINUTE_SECS=1 DAS_RECOVERY_VM_GRACE_SECS="${GRACE:-3}" \
        DAS_RECOVERY_VM_RESEND_SECS="${RESEND:-30}" DAS_RECOVERY_VM_GUARD_SECS="${GUARD_SECS:-2}" \
        DAS_RECOVERY_VM_CLOCK_GAP_SECS="${CLOCK_GAP:-30}" \
        bash "$DRIVER" "$@" >"$T/driver.out" 2>&1 &
    dpid=$!
    set +m
    for ((i = 0; i < 200; i++)); do
        if grep -q "${WAIT_TEXT:-waiting for the recovery OS to be shut down in its VM}" "$T/driver.out"; then break; fi
        sleep 0.05
    done
    sleep 0.2
    kill -STOP -- "-$dpid" 2>/dev/null || echo "(the driver had exited before SIGSTOP)" >>"$T/driver.out"
    sleep "${STOP_SECS:-3}"
    kill -CONT -- "-$dpid" 2>/dev/null || :
    for ((i = 0; i < 1200; i++)); do
        kill -0 "$dpid" 2>/dev/null || break
        sleep 0.05
    done
    if kill -0 "$dpid" 2>/dev/null; then
        kill -KILL -- "-$dpid" 2>/dev/null || :
        echo "(the driver did not end within 60s of SIGCONT)" >>"$T/driver.out"
    fi
    wait "$dpid" || RC=$?
    OUT="$(cat "$T/driver.out")"
}

# Whether every reset watch a driver started was ended by that driver on its
# way out (the stub's virsh event says whether the driver still ran then).
# Not after a Ctrl-C: that reaches the stub's virsh event itself, as it would
# reach the real one, so the answer says nothing about the driver.
watch_ended() {
    local started ended
    started=$(grep -c '^started$' "$S/event.log" 2>/dev/null) || started=0
    ended=$(grep -c '^ended while the driver ran$' "$S/event.log" 2>/dev/null) || ended=0
    echo "$started started, $ended ended by the driver"
}

# The reset watch of driver $2: the child of it that reads the output of
# virsh event $1 -- holds the read end of that virsh's stdout -- found by
# provenance, never by name. Fails when there is none.
reset_watch_of() {
    local epid=$1 dpid=$2 pipe p st ppid f
    pipe=$(readlink "/proc/$epid/fd/1") || return 1
    [[ "$pipe" == pipe:* ]] || return 1
    for p in /proc/[0-9]*; do
        p=${p#/proc/}
        [[ "$p" != "$epid" ]] || continue
        { read -r st <"/proc/$p/stat"; } 2>/dev/null || continue
        read -r _ ppid _ <<<"${st##*) }"
        [[ "$ppid" == "$dpid" ]] || continue
        for f in "/proc/$p/fd/"*; do
            if [[ "$(readlink "$f" 2>/dev/null)" == "$pipe" ]]; then
                echo "$p"
                return 0
            fi
        done
    done
    return 1
}

# The driver in the background; once it waits for the guest, its reset watch
# is stopped (SIGSTOP) and never let go -- a watch that cannot end on the
# SIGTERM it is sent -- and the driver runs on to its end, 60 s at most.
# WATCH_PID is the watch it stopped ("" when none was found).
run_watch_hung() {
    local i dpid epid
    RC=0 WATCH_PID=""
    set -m
    driver_env bash "$DRIVER" "$@" >"$T/driver.out" 2>&1 &
    dpid=$!
    set +m
    for ((i = 0; i < 200; i++)); do
        grep -q 'waiting for the recovery OS to be shut down in its VM' "$T/driver.out" && break
        sleep 0.05
    done
    epid=$(head -n 1 "$S/event.pids") || epid=""
    if [[ -n "$epid" ]] && WATCH_PID=$(reset_watch_of "$epid" "$dpid"); then
        kill -STOP "$WATCH_PID"
    else
        WATCH_PID=""
        echo "(the reset watch was not found: no child of the driver $dpid reads virsh event $epid)" >>"$T/driver.out"
    fi
    for ((i = 0; i < 1200; i++)); do
        kill -0 "$dpid" 2>/dev/null || break
        sleep 0.05
    done
    if kill -0 "$dpid" 2>/dev/null; then
        kill -KILL -- "-$dpid" 2>/dev/null || :
        echo "(the driver did not end within 60s)" >>"$T/driver.out"
    fi
    wait "$dpid" || RC=$?
    OUT="$(cat "$T/driver.out")"
}

# ============================================================================
echo "--- usage"
fixture
run_driver
check "no command: usage, exit 2" "$RC" "2"
run_driver frobnicate
check "unknown command: exit 2" "$RC" "2"
run_driver session
check "session without a target: exit 2" "$RC" "2"
run_driver session A --timeout 0
check "--timeout 0: exit 2" "$RC" "2"
run_driver session A --timeout soon
check "--timeout soon: exit 2" "$RC" "2"
run_driver session A --dry-run --timeout 5
check "--timeout with --dry-run: exit 2" "$RC" "2"
has "--timeout with --dry-run: said why" "$OUT" "no meaning with --dry-run"
run_driver session A B C
check "three targets: exit 2" "$RC" "2"
run_driver session A --mode parallel
check "--mode with one drive: exit 2" "$RC" "2"
run_driver session A B --mode sideways
check "--mode sideways: exit 2" "$RC" "2"
run_driver screenshot A
check "screenshot without a path: exit 2" "$RC" "2"
run_driver console-socket A
check "console-socket without a user: exit 2" "$RC" "2"
run_driver clean-runs
check "clean-runs without a drive: exit 2" "$RC" "2"
run_driver session-end ''
check "session-end with an empty label: exit 2" "$RC" "2"
run_driver screenshot A ''
check "screenshot with an empty path: exit 2" "$RC" "2"
POLL=0 run_driver session A --dry-run
check "a poll interval of 0: exit 2" "$RC" "2"
POLL=0.0 run_driver session A --dry-run
check "a poll interval of 0.0: exit 2" "$RC" "2"
run_driver --help
check "--help: exit 0" "$RC" "0"
has "--help: the commands" "$OUT" "session-end <A|B|label>"
check "usage errors touched nothing" "$(file "$S/virsh.calls")$(file "$S/holder.calls")" ""

echo "--- the definition and the script agree"
xml="$REPO/packaging/libvirt/recovery-os-updater.xml"
check "domain name: the template's, every drive's domain named after it" "$(sed -n 's|.*<name>\(.*\)</name>.*|\1|p' "$xml")" \
    "$(sed -n 's/^readonly DOMAIN_BASE="\(.*\)"$/\1/p' "$REPO/scripts/recovery-os-vm.sh")"
has "host CPU passed through" "$(cat "$xml")" "<cpu mode='host-passthrough'>"
has "no Secure Boot" "$(cat "$xml")" "secure='no'"
has "VNC only on a libvirt-private socket" "$(cat "$xml")" "<listen type='socket'/>"
lacks "no VNC on a network address" "$(cat "$xml")" "<listen type='address'"
has "the NVRAM comes from libvirt's template" "$(cat "$xml")" "<nvram template='"
has "guest agent channel" "$(cat "$xml")" "name='org.qemu.guest_agent.0'"
lacks "no disk of its own" "$(cat "$xml")" "<disk"
# libvirt gives a domain defined with no boot element at all an os-level
# <boot dev='hd'/>, which then refuses the disk's per-device <boot order='1'/>
# when a session attaches it ("per-device boot elements cannot be used
# together with os/boot elements") -- found on the real host.
lacks "no boot device under <os>" "$(sed -n '/<os>/,/<\/os>/p' "$xml")" "<boot dev="
matches "the NIC carries a per-device boot order" \
    "$(sed -n '/<interface /,/<\/interface>/p' "$xml")" "<boot order='[0-9][0-9]*'/>"
lacks "boot order 1 is left for the disk" "$(cat "$xml")" "<boot order='1'/>"
# Every session defines the domain anew (with the guard, then without): the
# guest's network card must keep one address.
has "the NIC keeps one MAC address across sessions" "$(sed -n '/<interface /,/<\/interface>/p' "$xml")" "<mac address='52:54:00:"
lacks "the template carries no credentials" "$(cat "$xml")" "credential"
if command -v virt-xml-validate >/dev/null; then
    if virt-xml-validate "$xml" domain >/dev/null 2>&1; then pass "virt-xml-validate"; else fail "virt-xml-validate"; fi
fi

echo "--- not root"
fixture
touch "$S/not_root"
run_driver session A --dry-run
check "not root: refused" "$RC" "1"
has "not root: says so" "$OUT" "must run as root"
check "not root: nothing held" "$(file "$S/holder.calls")" ""

echo "--- which drive"
fixture
run_driver session nope --dry-run
check "unknown label: refused" "$RC" "1"
has "unknown label: names the mirrors" "$OUT" "no target labelled 'nope'"
has "unknown label: lists the mirror targets" "$OUT" "system-recovery-A-2tb, system-recovery-B-2tb"

fixture
# A record that would let it through: the role alone must refuse it.
write_state 3 "$(record_json system-recovery-A-2tb no)" "$(record_json primary-22tb no)"
run_driver session primary-22tb --dry-run
check "primary label: refused" "$RC" "1"
has "primary label: says why" "$OUT" "'primary-22tb' is a role = \"primary\" target"
check "primary label: no holder, no lock" "$(file "$S/holder.calls")$(file "$S/flock.calls")" ""

fixture
run_driver session C --dry-run
check "shorthand naming no mirror: refused" "$RC" "1"
has "shorthand naming no mirror: says so" "$OUT" "'C' matches 0"

# A capital A inside a word is not the shorthand A: only a dash-separated one.
fixture
dump_env SERIAL04 SERIAL02 Archive-B-2tb
run_driver session A --dry-run
check "shorthand: a dash-separated word, not any capital" "$RC" "0"
has "shorthand: A is still drive A" "$OUT" "<source dev='$DISK_A'/>"

fixture
dump_env SERIAL12 SERIAL02 # a mirror entry carrying a serial of the primary pair
run_driver session A --dry-run
check "primary serial on a mirror entry: refused" "$RC" "1"
has "primary serial: names its real owner" "$OUT" "serial SERIAL12 belongs to 'primary-22tb'"
check "primary serial: never held" "$(file "$S/holder.calls")" ""

fixture
dump_env "SERIAL04 ZZZ00000" SERIAL02
run_driver session A --dry-run
check "two serials on a mirror: refused" "$RC" "1"
has "two serials: says so" "$OUT" "lists 2 drive serials"

fixture
dump_env 'ZK2*' SERIAL02
run_driver session A --dry-run
check "a serial with a glob character: refused" "$RC" "1"
has "glob serial: says so" "$OUT" "has characters a drive serial does not"

fixture
ln -s ../../sdj "$BYID/ata-OTHER-MODEL_SERIAL04"
run_driver session A --dry-run
check "two by-id matches: refused" "$RC" "1"
has "two by-id matches: says so" "$OUT" "2 disks match"

fixture
rm "${DISK_A:?}"
run_driver session A --dry-run
check "drive not attached: refused" "$RC" "1"
has "drive not attached: says so" "$OUT" "matches nothing"

fixture
ln -sfn ../../sdj1 "$DISK_A"
run_driver session A --dry-run
check "by-id leading to a partition: refused" "$RC" "1"
has "partition: says so" "$OUT" "a 'part', not a whole disk"

fixture
printf 'disk SERIAL02\n' >"$S/lsblk.typeserial.sdj"
run_driver session A --dry-run
check "disk reporting another serial: refused" "$RC" "1"
has "serial mismatch: says so" "$OUT" "reports serial 'SERIAL02', not SERIAL04"

# The drive's filesystem must be the one config mounts that target by.
fixture
printf '%s\n' "ffffffff-0000-4000-8000-000000000000" >"$S/lsblk.uuid.sdj2"
run_driver session A --dry-run
check "partition 2 carrying another filesystem: refused" "$RC" "1"
has "another filesystem: says which" "$OUT" "carries filesystem ffffffff-0000-4000-8000-000000000000, not $UUID_A"
check "another filesystem: never held" "$(file "$S/holder.calls")" ""

fixture
dump_env SERIAL04 SERIAL02 system-recovery-B-2tb ""
run_driver session A --dry-run
check "a mirror without mount_uuid: refused" "$RC" "1"
has "no mount_uuid: says how to get one" "$OUT" "has no mount_uuid"
check "no mount_uuid: never held" "$(file "$S/holder.calls")" ""

fixture
touch "$S/dumpenv_fail"
run_driver session A --dry-run
check "config unreadable: refused" "$RC" "1"

echo "--- preflight"
for unit in das-backup.service das-backup-full.service das-scrub.service das-backup-doctor.service; do
    fixture
    echo activating >"$S/unit.$unit"
    run_driver session A --dry-run
    check "$unit activating: refused" "$RC" "1"
    has "$unit activating: named" "$OUT" "$unit (activating)"
    check "$unit activating: no lock taken" "$(file "$S/flock.calls")" ""
done
fixture
echo active >"$S/unit.das-scrub.service"
echo failed >"$S/unit.das-backup.service"
run_driver session A --dry-run
check "active scrub: refused" "$RC" "1"
lacks "a failed unit is not running: not listed" "$OUT" "das-backup.service (failed)"

fixture
touch "$S/systemctl_fail"
run_driver session A --dry-run
check "unit states unreadable: refused" "$RC" "1"
has "unit states unreadable: says so" "$OUT" "cannot tell whether"

fixture
printf 'sdj \nsdj1 \nsdj2 /mnt/backup-system-recovery-A\n' >"$S/lsblk.mounts.sdj"
run_driver session A --dry-run
check "a partition mounted, clear-drive cannot run: refused" "$RC" "1"
has "a partition mounted: names it" "$OUT" "sdj2 on /mnt/backup-system-recovery-A"
has "a partition mounted: says clearing failed, not 'unmount it first'" "$OUT" "cannot clear the drive's host mounts: stub: no answer scripted"
lacks "a partition mounted: no old advice" "$OUT" "unmount it first"
check "a partition mounted: the lock was taken and is released" "$(lock_state)" "free"
check "a partition mounted: clear-drive ran under the held lock" "$(file "$S/cleardrive.lock")" "held"

fixture
touch "$S/lsblk_mounts_fail"
run_driver session A --dry-run
check "mounts unreadable: refused (not read as unmounted)" "$RC" "1"

echo "--- another program's mount of the drive is cleared by the stop policy (bd eg4j.19)"
# <rc> <clear-drive's output> [unmount]: the drive's ESP mounted by udisks,
# and what `btrdasd recovery-os clear-drive` will answer.
host_mount() {
    printf 'sdj \nsdj1 /run/media/root/RECOV-ESP-1\nsdj2 \n' >"$S/lsblk.mounts.sdj"
    printf '%s' "$2" >"$S/cleardrive.out"
    echo "$1" >"$S/cleardrive.rc"
    if [[ "${3:-}" == unmount ]]; then : >"$S/cleardrive.unmount"; fi
}
CLEARED_OUT=$'  [WARN]  Target \'system-recovery-A-2tb\': mount    /dev/sdj1  vfat rw  /run/media/root/RECOV-ESP-1  by udisks (a desktop session\'s automount)  -> another program\'s mount, not this job\'s\n  [WARN]  Target \'system-recovery-A-2tb\': options  mount rw,nosuid  filesystem rw  root /\nCLEAR DRIVE: OK  (another program\'s mount of /dev/sdj, held by nothing, was unmounted)\n'
WRITER_OUT=$'  [WARN]  Target \'system-recovery-A-2tb\': holder   pid 4121  kate  writer (EFI/loader/loader.conf)  user u (uid 1000), unit none  -> not signalled\nCLEAR DRIVE: REFUSED  (pid 4121 kate (writing EFI/loader/loader.conf) -- writer, not signalled)\n'

fixture
host_mount 0 "$CLEARED_OUT" unmount
run_driver session A
check "idle host mount: the session goes on to the end" "$RC" "0"
has "idle host mount: the block is headed" "$OUT" "DRIVE MOUNTED ON HOST"
has "idle host mount: the mount is shown" "$OUT" "sdj1 on /run/media/root/RECOV-ESP-1"
has "idle host mount: clear-drive's own lines are shown" "$OUT" "mount    /dev/sdj1  vfat rw  /run/media/root/RECOV-ESP-1  by udisks"
has "idle host mount: continues" "$OUT" "drive clear -- continuing"
has "idle host mount: asked by label" "$(file "$S/cleardrive.calls")" "recovery-os clear-drive --label system-recovery-A-2tb fd="
lacks "idle host mount: a real run is not report-only" "$(file "$S/cleardrive.calls")" "--report-only"
check "idle host mount: asked once, under the held lock" "$(file "$S/cleardrive.lock")" "held"
check "idle host mount: before the disk is claimed" "$(file "$S/cleardrive.holder")" "before-holder"
check "idle host mount: history carries the lines" "$(jq -r '.host_mounts | length' "$H")" "3"
has "idle host mount: history keeps a row's aligned columns" "$(jq -r '.host_mounts[0]' "$H")" "mount    /dev/sdj1  vfat rw  /run/media/root/RECOV-ESP-1"
has "idle host mount: history carries the result line" "$(jq -r '.host_mounts[-1]' "$H")" "CLEAR DRIVE: OK"
check "idle host mount: lock free at the end" "$(lock_state)" "free"

fixture
run_driver session A
check "no host mount: no clear-drive call" "$(file "$S/cleardrive.calls")" ""
check "no host mount: history host_mounts empty" "$(jq -c '.host_mounts' "$H")" "[]"

fixture
host_mount 3 "$WRITER_OUT"
run_driver session A
check "host mount with a writer: refused" "$RC" "1"
has "host mount with a writer: the holder is named" "$OUT" "holder   pid 4121  kate  writer (EFI/loader/loader.conf)"
has "host mount with a writer: refusal says the drive is in use" "$OUT" "REFUSED: drive in use on this host -- pid 4121 kate"
check "host mount with a writer: the drive was never claimed" "$(file "$S/holder.calls")" ""
check "host mount with a writer: lock free" "$(lock_state)" "free"
check "host mount with a writer: failed in the history" "$(jq -r '.outcome' "$H")" "failed"
has "host mount with a writer: history says why" "$(jq -r '.host_mounts | join(" ")' "$H")" "CLEAR DRIVE: REFUSED"

# The answer is the LAST line (bd 3gzs.14, security): a file name holding a
# newline and `CLEAR DRIVE: OK` prints a status line of its own above it.
fixture
host_mount 3 $'CLEAR DRIVE: OK  (forged by a file name)\nCLEAR DRIVE: REFUSED  (pid 4121 kate (writer))\n'
run_driver session A
check "a forged OK above the real REFUSED: refused" "$RC" "1"
has "a forged OK above the real REFUSED: the real detail" "$OUT" "REFUSED: drive in use on this host -- pid 4121 kate (writer)"
lacks "a forged OK above the real REFUSED: not the forged one" "$OUT" "drive clear -- continuing"

fixture
host_mount 0 $'CLEAR DRIVE: OK  (not a thing mounted)\ntext after the status\n' unmount
run_driver session A
check "a status line that is not the last: refused" "$RC" "1"
has "a status line that is not the last: says so" "$OUT" "is not a CLEAR DRIVE: status"
lacks "a status line that is not the last: never continues" "$OUT" "drive clear -- continuing"

fixture
host_mount 2 $'CLEAR DRIVE: CANNOT-RUN  (no attached drive has serial SERIAL04)\n'
run_driver session A
check "clear-drive cannot run: refused" "$RC" "1"
has "clear-drive cannot run: says so" "$OUT" "REFUSED: cannot clear the drive's host mounts: no attached drive has serial SERIAL04"

fixture
host_mount 0 $'CLEAR DRIVE: OK  (nothing of /dev/sdj is mounted on this host)\n' unmount
run_driver session A
check "a mount gone before clear-drive looked: continues" "$RC" "0"
has "a mount gone before clear-drive looked: continues, said so" "$OUT" "drive clear -- continuing"

fixture
host_mount 0 "$CLEARED_OUT"
run_driver session A
check "clear-drive says OK but the mount is still there: refused" "$RC" "1"
has "clear-drive says OK but the mount is still there: says so" "$OUT" "is still mounted after clearing"

fixture
host_mount 0 $'CLEAR DRIVE: OK  (dry run: would unmount /run/media/root/RECOV-ESP-1)\n' unmount
run_driver session A --dry-run
check "dry run with a host mount: refused, never continues beside it" "$RC" "1"
has "dry run with a host mount: asked report-only" "$(file "$S/cleardrive.calls")" "--report-only"
has "dry run with a host mount: says nothing was changed" "$OUT" "nothing was stopped or unmounted"
has "dry run with a host mount: still mounted" "$(file "$S/lsblk.mounts.sdj")" "RECOV-ESP-1"
check "dry run with a host mount: nothing written to the history" "$(file "$H")" ""
check "dry run with a host mount: lock released" "$(lock_state)" "free"
# bd 3gzs.14 review N3: refused under the lock with no history armed, the run
# still ends in its RESULT block, once, the row saying why.
check "dry run with a host mount: one RESULT block" "$(grep -c '━━ RESULT ━━' <<<"$OUT")" "1"
matches "dry run with a host mount: its RESULT row is the refusal" "$OUT" "
  system-recovery-A-2tb +REFUSED +\\(dry run: the drive is mounted on this host"

fixture
rm "${S:?}/defined"
run_driver session A --dry-run
check "domain not defined: refused" "$RC" "1"
has "domain not defined: points at define" "$OUT" "is it defined?"

fixture
printf 'running\n' >"$S/states"
run_driver session A --dry-run
check "domain running: refused" "$RC" "1"
has "domain running: says so" "$OUT" "recovery-os-updater-system-recovery-A-2tb is running -- it must be shut off"

fixture
printf "<disk type='block' device='disk'>\n  <source dev='/dev/sdx'/>\n</disk>\n" >"$S/attached.xml"
run_driver session A --dry-run
check "a disk already attached: refused" "$RC" "1"
has "a disk already attached: names it" "$OUT" "already has a disk attached (/dev/sdx)"

echo "--- a previous session's holder"
fixture
mkdir -p "$STATE"
setsid env STUB="$S" REAL_FLOCK="$REAL_FLOCK" DAS_RECOVERY_VM_TEST_ROOT="$T" \
    "$T/bin/btrdasd" recovery-os hold-disk --device "$DISK_B" </dev/null >"$S/old.out" 2>&1 &
old=$!
for ((i = 0; i < 200; i++)); do grep -q '^held ' "$S/old.out" 2>/dev/null && break; sleep 0.05; done
check "live holder: precondition, the old holder announced its hold" "$(grep -c '^held ' "$S/old.out" || :)" "1"
printf '%s\n%s\n' "$old" "$DISK_B" >"$STATE/system-recovery-B-2tb.holder"
run_driver session A --dry-run
check "live holder: refused" "$RC" "1"
has "live holder: says how to finish" "$OUT" "session-end system-recovery-B-2tb"
kill -TERM "$old" 2>/dev/null || :
wait "$old" 2>/dev/null || :
run_driver session A --dry-run
check "stale record (holder gone): removed, session goes on" "$RC" "0"
has "stale record: said so" "$OUT" "removing the stale record"

echo "--- the maintenance lock is held"
fixture
printf 'backup-run.sh pid 4242\n' >"$LOCK"
start_blocker
check "lock held: precondition, another process holds the lock" "$(blocker_holds)" "held"
run_driver session A --dry-run
check "lock held: refused" "$RC" "1"
has "lock held: prints the holder line" "$OUT" "held by: backup-run.sh pid 4242"
has "lock held: tried without waiting" "$(file "$S/flock.calls")" "-n"
check "lock held: no holder started" "$(file "$S/holder.calls")" ""
check "lock held: nothing attached" "$(file "$S/attach.log")" ""
check "lock held: the holder's record left alone" "$(head -n 1 "$LOCK")" "backup-run.sh pid 4242"
stop_blocker

echo "--- --wait-lock: a scheduled session waits for backups (bd 8249 stage 2)"
fixture
run_driver session A --dry-run --wait-lock 5
check "wait-lock with dry-run: usage" "$RC" "2"
has "wait-lock with dry-run: says why" "$OUT" "--wait-lock has no meaning with --dry-run"
run_driver session A --wait-lock 0
check "wait-lock 0: usage" "$RC" "2"
run_driver session A --wait-lock x
check "wait-lock x: usage" "$RC" "2"
run_driver session A --wait-lock=0
check "wait-lock=0: usage" "$RC" "2"

fixture
(
    exec 9<>"$LOCK"
    if "$REAL_FLOCK" -n 9; then
        printf 'stub holder pid 77\n' >&9
        : >"$S/blocker.locked"
    fi
    exec sleep 2
) &
blocker=$!
for ((i = 0; i < 200; i++)); do [[ -e "$S/blocker.locked" ]] && break; sleep 0.05; done
check "wait-lock: precondition, the stub holds the lock" "$(blocker_holds)" "held"
run_driver session A --wait-lock 20
stop_blocker
check "wait-lock waits, then the session goes through: exit 0" "$RC" "0"
has "wait-lock: says it is waiting, naming the holder" "$OUT" "waiting for the DAS maintenance lock (held by: stub holder pid 77)"
has "wait-lock: then takes the lock" "$OUT" "lock           held: "
check "wait-lock: lock free at the end" "$(lock_state)" "free"

# The --wait-lock=N form waits the same way.
fixture
start_blocker
(
    sleep 1
    kill "$blocker" 2>/dev/null || :
) &
unblocker=$!
run_driver session A --wait-lock=20
wait "$unblocker"
stop_blocker
check "wait-lock=N: waits, then the session goes through: exit 0" "$RC" "0"
has "wait-lock=N: says it is waiting" "$OUT" "waiting for the DAS maintenance lock"

# The boot record is read AFTER the wait: the run a scheduled session waits
# for is the backup, and that run rewrites the record (final review I2).
fixture
write_state 3 "$(record_json system-recovery-A-2tb no)" "$(record_json system-recovery-B-2tb no)"
(
    exec 9<>"$LOCK"
    if "$REAL_FLOCK" -n 9; then
        printf 'stub backup pid 78\n' >&9
        : >"$S/blocker.locked"
    fi
    # Rewrite the record only once the driver has probed the lock (the stub
    # flock logs the probe): the probe is wait_for_lock's, so a driver that
    # read the record BEFORE it reads the stale one -- ordered by the
    # driver's own steps, not by a sleep.
    for ((j = 0; j < 400; j++)); do
        [[ -s "$S/flock.calls" ]] && break
        sleep 0.05
    done
    write_state 3 "\"system-recovery-A-2tb\":{\"checked_epoch\":$(($(date +%s) - 60)),\"os\":{\"btrbk_at_boot\":{\"verdict\":\"sometimes\",\"reasons\":[]}},\"error\":null}"
    exec sleep 1
) &
blocker=$!
for ((i = 0; i < 200; i++)); do
    [[ -e "$S/blocker.locked" ]] && break
    sleep 0.05
done
check "wait-lock, record rewritten while waiting: precondition, the stub holds the lock" "$(blocker_holds)" "held"
run_driver session A --wait-lock 20
stop_blocker
has "wait-lock, record rewritten while waiting: it waited" "$OUT" "waiting for the DAS maintenance lock (held by: stub backup pid 78)"
check "wait-lock, record rewritten while waiting: the new record refuses" "$RC" "1"
has "wait-lock, record rewritten while waiting: names the new reading" "$OUT" "has no btrbk-at-boot verdict ('sometimes')"
check "wait-lock, record rewritten while waiting: nothing booted" "$(file "$S/virsh.calls" | grep -c 'start --paused' || :)" "0"

fixture
printf 'backup-run.sh pid 4242\n' >"$LOCK"
start_blocker
check "wait-lock bound: precondition, the lock is held" "$(blocker_holds)" "held"
run_driver session A --wait-lock 2
stop_blocker
check "wait-lock past the bound: refused" "$RC" "1"
has "wait-lock past the bound: says how long and for what" "$OUT" "waited 2 min for the DAS maintenance lock"
check "wait-lock past the bound: nothing booted" "$(file "$S/virsh.calls" | grep -c 'start --paused' || :)" "0"
check "wait-lock past the bound: nothing held" "$(lock_state)" "free"
check "wait-lock past the bound: the holder's record left alone" "$(head -n 1 "$LOCK")" "backup-run.sh pid 4242"

fixture
echo active >"$S/unit.das-backup.service"
(
    sleep 1
    rm -f "${S:?}/unit.das-backup.service"
) &
unitwaiter=$!
run_driver session A --wait-lock 20
wait "$unitwaiter"
has "wait-lock for a unit: waits for it" "$OUT" "waiting for das-backup.service (active)"
check "wait-lock for a unit: goes on once it is inactive" "$RC" "0"

fixture
echo active >"$S/unit.das-scrub.service"
run_driver session A --wait-lock 2
check "wait-lock for a unit that never ends: refused at the bound" "$RC" "1"
has "wait-lock for a unit that never ends: names it" "$OUT" "waited 2 min for das-scrub.service (active)"

fixture
touch "$S/systemctl_fail"
run_driver session A --wait-lock 2
check "wait-lock, unit states unreadable: refused at once" "$RC" "1"
has "wait-lock, unit states unreadable: says so" "$OUT" "cannot tell whether"

fixture
start_blocker
run_driver session A B --wait-lock 2
stop_blocker
check "wait-lock, both drives, lock held: refused at the bound" "$RC" "1"
has "wait-lock, both drives: the run itself waited" "$OUT" "waited 2 min for the DAS maintenance lock"

echo "--- the holder cannot claim the disk"
fixture
touch "$S/hold_busy"
run_driver session A
check "EBUSY: refused" "$RC" "1"
has "EBUSY: says why" "$OUT" "is in use"
has "EBUSY: the holder was asked" "$(file "$S/holder.calls")" "hold-disk $DISK_A"
check "EBUSY: nothing attached" "$(file "$S/attach.log")" ""
check "EBUSY: never started" "$(grep -c '^start' "$S/virsh.calls" || :)" "0"
check "EBUSY: lock released" "$(lock_state)" "free"
check "EBUSY: no record left" "$(ls -A "$STATE")" ""

echo "--- dry run"
fixture
run_driver session A --dry-run
check "dry run: exit 0" "$RC" "0"
has "dry run: prints the disk" "$OUT" "<source dev='$DISK_A'/>"
has "dry run: SATA" "$OUT" "<target dev='sda' bus='sata'/>"
has "dry run: lock taken while holding" "$(events)" "holder started (lock held)"
has "dry run: holder released" "$(events)" "holder released"
check "dry run: nothing attached" "$(file "$S/attach.log")" ""
check "dry run: never started" "$(grep -c '^start' "$S/virsh.calls" || :)" "0"
check "dry run: lock released" "$(lock_state)" "free"
check "dry run: no record left" "$(ls -A "$STATE")" ""
check "dry run: no rescan (nothing booted)" "$(file "$S/btrfs.calls")" ""

echo "--- a full session"
fixture
run_driver session A
check "session: exit 0" "$RC" "0"
attached="$(file "$S/attach.log")"
has "session: whole disk by id" "$attached" "<source dev='$DISK_A'/>"
has "session: block device, raw, no host cache, native AIO" "$attached" "<driver name='qemu' type='raw' cache='none' io='native'/>"
has "session: SATA" "$attached" "<target dev='sda' bus='sata'/>"
has "session: first in the boot order" "$attached" "<boot order='1'/>"
lacks "session: the disk's boot order is not the NIC's" "$attached" \
    "<boot order='$(sed -n "/<interface /,/<\/interface>/s/.*<boot order='\([0-9]*\)'\/>.*/\1/p" "$REPO/packaging/libvirt/recovery-os-updater.xml")'/>"
has "session: attached to the persistent definition" "$(file "$S/virsh.calls")" "attach-device recovery-os-updater-system-recovery-A-2tb"
check "session: events in order" "$(events)" \
    "holder in its own session|holder started (lock held)|virsh define|virsh attach|virsh start|virsh resume|virsh detach|virsh define|holder released|btrfs scan (lock held)|"
matches "session: the lock's record names the session while it holds" "$(file "$S/lock.record.at_hold")" "$RECORD_A"
check "session: the record emptied before the lock was let go" "$(file "$LOCK")" ""
check "session: the holder runs in /" "$(file "$S/holder.cwd")" "/"
check "session: the holder runs in a scope of its own" "$(head -n 1 "$S/systemd-run.calls")" \
    "--scope --unit=das-recovery-os-holder-system-recovery-A-2tb --quiet --expand-environment=no -- $T/bin/btrdasd recovery-os hold-disk --device $DISK_A"
check "session: once it holds, the lock's record names the holder" "$(file "$S/lock.record.at_start")" \
    "recovery-os VM session system-recovery-A-2tb pid $(head -n 1 "$S/holder.pids")"
has "session: the claim held throughout" "$OUT" "Claim         held throughout"
# One preflight read, then running x3 and shut off: polling stops at shut off.
check "session: domstate polled until shut off" "$(grep -c '^domstate' "$S/virsh.calls")" "5"
has "session: state change logged" "$OUT" "domain state: running -> shut off"
check "session: partition 2 rescanned" "$(file "$S/btrfs.calls")" "device scan $DISK_A-part2"
check "session: lock released" "$(lock_state)" "free"
check "session: free the instant the driver let it go (nothing it started holds it)" "$(file "$S/lock.at_release")" "free"
check "session: no record left" "$(ls -A "$STATE")" ""
has "session: console shown, through libvirt" "$OUT" "virt-viewer --connect qemu:///system --attach recovery-os-updater-system-recovery-A-2tb"
has "session: summary" "$OUT" "Session done -- system-recovery-A-2tb"
has "session: summary says no partition mounted" "$OUT" "no partition mounted"
has "session: summary says the holder was stopped" "$OUT" "detached; holder stopped;"
has "session: logged to the journal" "$(file "$S/logger.calls")" "-t das-recovery-os-vm -- attached $DISK_A"
check "session: never destroyed" "$(file "$S/forbidden")" ""

echo "--- shorthand B"
fixture
run_driver session b --dry-run
check "b: exit 0" "$RC" "0"
has "b: drive B" "$OUT" "<source dev='$DISK_B'/>"

echo "--- start fails"
fixture
touch "$S/start_fail"
run_driver session A
check "start failure: exit 1" "$RC" "1"
has "start failure: says why" "$OUT" "virsh start failed"
has "start failure: detached and released" "$(events)" "virsh start|virsh detach|virsh define|holder released|"
check "start failure: lock released" "$(lock_state)" "free"
check "start failure: not in the definition" "$(file "$S/attached.xml")" ""

echo "--- interrupted while the recovery OS runs"
fixture
printf 'running\n' >"$S/states.running"
run_interrupted session A
check "SIGINT: exit 3" "$RC" "3"
lacks "SIGINT: nothing detached" "$(file "$S/virsh.calls")" "detach"
check "SIGINT: never destroyed" "$(file "$S/forbidden")" ""
pid="$(holder_pid A)"
check "SIGINT: the holder outlives the driver" "$(alive "$pid")" "alive"
# ...and it is the holder the session started: Ctrl-C did not reach it, so
# nothing had to be claimed again (it would, without a session of its own).
check "SIGINT: the original holder survived (no claim taken again)" "$(grep -c '^hold-disk' "$S/holder.calls")" "1"
check "SIGINT: the lock outlives the driver (inherited)" "$(lock_state)" "held"
has "SIGINT: the disk is still the VM's" "$(file "$S/attached.xml")" "$DISK_A"
has "SIGINT: says how to finish" "$OUT" "session-end system-recovery-A-2tb"
has "SIGINT: the guard engaged, and when it last reported" "$OUT" "the session guard is engaged (das-vm-guard engaged 4 masks btrbk.service,btrbk.timer,cronie.service,crond.service; its last report 0h 00m 0"
has "SIGINT: ...and that status judges it from here" "$OUT" "From here nothing watches it but $T/usr/lib/das-backup/recovery-os-vm.sh status, which judges its report again"
has "SIGINT: ...and that status counts silence, blind to resets after this script" "$OUT" "also counts 0h 00m 02s of silence as NOT confirmed, since it cannot see a reset made after this script ended"
matches "SIGINT: the record stays while the session holds the lock" "$(head -n 1 "$LOCK")" "$RECORD_A"
has "SIGINT: never stop the holder's scope" "$OUT" "Never 'systemctl stop' das-recovery-os-holder-system-recovery-A-2tb.scope"
check "SIGINT: the record names the holder, which outlives the driver" "$(head -n 1 "$LOCK")" \
    "recovery-os VM session system-recovery-A-2tb pid $pid"
check "SIGINT: a reader sees the holder alive, not a finished session" "$(frb_reader)" \
    "recovery-os VM session system-recovery-A-2tb pid $pid"

run_driver status
check "status: exit 0" "$RC" "0"
has "status: domain state" "$OUT" "recovery-os-updater-system-recovery-A-2tb (system-recovery-A-2tb): running"
has "status: attached disk" "$OUT" "  Attached disk   $DISK_A"
has "status: holder alive" "$OUT" "system-recovery-A-2tb: pid $pid, alive"
has "status: lock holder" "$OUT" "held by: recovery-os VM session system-recovery-A-2tb"
has "status: the holder's scope" "$OUT" "scope das-recovery-os-holder-system-recovery-A-2tb.scope: active"
has "status: the session's guard in the definition" "$OUT" "  Session guard   in the definition"

run_driver session-end A
check "session-end while running: refused" "$RC" "1"
has "session-end while running: says why" "$OUT" "never stops a running recovery OS"
check "session-end while running: holder kept" "$(alive "$pid")" "alive"
check "session-end while running: lock kept" "$(lock_state)" "held"

printf 'shut off\n' >"$S/states"
run_driver session-end system-recovery-A-2tb
check "session-end once shut off: exit 0" "$RC" "0"
has "session-end: detached, holder stopped, rescanned" "$(events)" "virsh detach|virsh define|holder released|btrfs scan"
lacks "session-end: the guard out of the definition" "$(file "$S/defined.xml")" "io.systemd.credential"
check "session-end: holder gone" "$(alive "$pid")" "gone"
check "session-end: lock released with the holder" "$(lock_state)" "free"
check "session-end: no record left" "$(ls -A "$STATE")" ""
check "session-end: the lock's record emptied while the holder still held it" "$(file "$LOCK")" ""
has "session-end: reports the lock" "$OUT" "DAS maintenance lock: free"

run_driver session-end A
check "session-end with nothing to end: exit 0" "$RC" "0"
has "session-end with nothing to end: says so" "$OUT" "nothing to end"

run_driver status
has "status when idle: no holder" "$OUT" "Holder            none"
has "status when idle: no guard" "$OUT" "  Session guard   none"
has "status when idle: lock free" "$OUT" "Maintenance lock  free"

# bd gbgj: bash drops a SIGINT that reaches the shell while it waits for a
# command substitution's child that then ends normally (the child not being
# a job, nothing runs the trap). Seen three times in CI as a two-drive run
# that went on after Ctrl-C. Here the driver's shell never gets the group's
# signal: the session must still end, kept, as at an interrupt it took.
for how in lost lost-then-again; do
    echo "--- interrupted, the session's own copy of SIGINT $how (bd gbgj)"
    fixture
    printf 'running\n' >"$S/states.running"
    if [[ "$how" == lost ]]; then
        SIG_SPARE_DRIVER=1 run_interrupted session A
    else
        SIG_SPARE_DRIVER=1 SIG_AGAIN=1 run_interrupted session A
    fi
    check "SIGINT $how: exit 3" "$RC" "3"
    lacks "SIGINT $how: ended by the signal, not the backstop" "$OUT" "did not exit within"
    lacks "SIGINT $how: no shell complaint" "$OUT" "trap:"
    check "SIGINT $how: never destroyed" "$(file "$S/forbidden")" ""
    lacks "SIGINT $how: nothing detached" "$(file "$S/virsh.calls")" "detach"
    pid="$(holder_pid A)"
    check "SIGINT $how: the holder outlives the driver" "$(alive "$pid")" "alive"
    check "SIGINT $how: the record names the holder" "$(head -n 1 "$LOCK")" \
        "recovery-os VM session system-recovery-A-2tb pid $pid"
    printf 'shut off\n' >"$S/states"
    run_driver session-end A
    check "SIGINT $how: session-end finishes it" "$RC" "0"
    check "SIGINT $how: then the lock is free" "$(lock_state)" "free"
done

echo "--- --timeout, and a guest that will not shut down"
fixture
printf 'running\n' >"$S/states.running"
run_driver session A --timeout 1
check "timeout: exit 3" "$RC" "3"
check "timeout: asked once" "$(grep -c '^shutdown' "$S/virsh.calls")" "1"
check "timeout: never destroyed" "$(file "$S/forbidden")" ""
lacks "timeout: nothing detached" "$(file "$S/virsh.calls")" "detach"
pid="$(holder_pid A)"
check "timeout: claim kept" "$(alive "$pid")" "alive"
check "timeout: lock kept" "$(lock_state)" "held"
has "timeout: says why" "$OUT" "did not power off within"
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "timeout: session-end finishes it" "$RC" "0"
check "timeout: then the lock is free" "$(lock_state)" "free"

fixture
printf 'running\n' >"$S/states.running"
printf 'shut off\n' >"$S/states.after_shutdown"
run_driver session A --timeout 1
check "timeout, guest shuts down: exit 0" "$RC" "0"
has "timeout, guest shuts down: given back" "$(events)" "virsh shutdown|virsh detach|virsh define|holder released|btrfs scan (lock held)|"
check "timeout, guest shuts down: lock free" "$(lock_state)" "free"

echo "--- the disk cannot be given back"
fixture
touch "$S/detach_fail"
run_driver session A
check "detach fails: exit 4" "$RC" "4"
pid="$(holder_pid A)"
check "detach fails: claim kept" "$(alive "$pid")" "alive"
check "detach fails: lock kept" "$(lock_state)" "held"
has "detach fails: says so" "$OUT" "still in recovery-os-updater-system-recovery-A-2tb's definition"
rm "${S:?}/detach_fail"
rm -f "${SESSIONS:?}"
run_driver session-end A
check "detach fails: session-end finishes it" "$RC" "0"
matches "detach fails: session-end records the session's end" "$(file "$SESSIONS")" "^system-recovery-A-2tb [0-9]+$"
check "detach fails: lock free after" "$(lock_state)" "free"

fixture
touch "$S/holder_ignores_term"
run_driver session A
check "holder will not stop: exit 4" "$RC" "4"
pid="$(holder_pid A)"
check "holder will not stop: lock kept" "$(lock_state)" "held"
has "holder will not stop: says so" "$OUT" "did not exit within"
check "holder will not stop: the record names it" "$(head -n 1 "$LOCK")" \
    "recovery-os VM session system-recovery-A-2tb pid $pid"
# session-end empties the record before it stops the holder (once the holder
# is gone the lock may be someone else's); a holder that stays keeps the lock,
# so the record must name it again.
run_driver session-end A
check "session-end, holder will not stop: exit 4" "$RC" "4"
check "session-end, holder will not stop: lock kept" "$(lock_state)" "held"
check "session-end, holder will not stop: the record names it again" "$(head -n 1 "$LOCK")" \
    "recovery-os VM session system-recovery-A-2tb pid $pid"
kill -KILL "$pid" 2>/dev/null || :
for ((i = 0; i < 100; i++)); do [[ "$(lock_state)" == free ]] && break; sleep 0.05; done
check "holder killed: the kernel drops the lock with it" "$(lock_state)" "free"

echo "--- the holder dies while the recovery OS runs"
fixture
touch "$S/kill_holder_at_start"
{
    for ((i = 0; i < 60; i++)); do echo running; done
    echo "shut off"
} >"$S/states.running"
run_driver session A
check "holder lost: the session ends, flagged" "$RC" "5"
has "holder lost: said so" "$OUT" "is gone while the recovery OS may use"
check "holder lost: claimed again" "$(grep -c '^hold-disk' "$S/holder.calls")" "2"
has "holder lost: the new holder holds the lock too" "$(events)" \
    "virsh start|virsh resume|holder in its own session|holder started (lock held)|"
has "holder lost: then given back as usual" "$(events)" "virsh detach|virsh define|holder released|btrfs scan (lock held)|"
has "holder lost: the summary says so" "$OUT" "LOST 1 time(s) and claimed again"
check "holder lost: the record names the new holder" "$(tail -n 1 "$S/lock.records")" \
    "recovery-os VM session system-recovery-A-2tb pid $(sed -n 2p "$S/holder.pids")"
has "holder lost: the new holder has a scope of its own" "$(sed -n 2p "$S/systemd-run.calls")" \
    "--unit=das-recovery-os-holder-system-recovery-A-2tb-2 "
check "holder lost: lock free at the end" "$(lock_state)" "free"

# The holder dies, then the driver is interrupted before its next check: the
# claim and the lock it leaves behind must be a live holder's, not nothing.
fixture
touch "$S/kill_holder_at_start"
printf 'running\n' >"$S/states.running"
POLL=2 run_interrupted session A
check "holder lost, then SIGINT: exit 3" "$RC" "3"
check "holder lost, then SIGINT: claimed again before leaving" "$(grep -c '^hold-disk' "$S/holder.calls")" "2"
pid="$(holder_pid A)"
check "holder lost, then SIGINT: the new holder outlives the driver" "$(alive "$pid")" "alive"
check "holder lost, then SIGINT: and keeps the lock" "$(lock_state)" "held"
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "holder lost, then SIGINT: session-end finishes it" "$RC" "0"
check "holder lost, then SIGINT: lock free after" "$(lock_state)" "free"

# session-end for a session whose holder is long gone: the lock may belong to
# another job by now, so its record is not this session's to empty.
fixture
mkdir -p "$STATE"
printf '%s\n%s\n' 999999999 "$DISK_A" >"$STATE/system-recovery-A-2tb.holder"
printf 'btrdasd walk pid 777\n' >"$LOCK"
start_blocker
check "session-end, holder gone: precondition, another process holds the lock" "$(blocker_holds)" "held"
run_driver session-end A
check "session-end, holder gone: exit 0" "$RC" "0"
has "session-end, holder gone: said so" "$OUT" "had already exited"
check "session-end, holder gone: another job's record left alone" "$(head -n 1 "$LOCK")" "btrdasd walk pid 777"
check "session-end, holder gone: its record removed" "$(ls -A "$STATE")" ""
stop_blocker

echo "--- the holder's scope (systemd-run)"
fixture
touch "$S/systemd_run_fail"
run_driver session A --dry-run
check "systemd-run fails: refused" "$RC" "1"
has "systemd-run fails: says why" "$OUT" "already exists"
check "systemd-run fails: lock released" "$(lock_state)" "free"
check "systemd-run fails: no record left" "$(ls -A "$STATE")" ""
lacks "systemd-run fails: no alarm about the lock" "$OUT" "STILL HELD"

fixture
touch "$S/systemd_run_orphan"
run_driver session A --dry-run
check "an orphan keeps the lock: refused" "$RC" "1"
has "an orphan keeps the lock: said loudly" "$OUT" "THE MAINTENANCE LOCK IS STILL HELD"
check "an orphan keeps the lock: it does" "$(lock_state)" "held"
kill -KILL "$(cat "$S/orphan.pid")" 2>/dev/null || :
for ((i = 0; i < 100; i++)); do [[ "$(lock_state)" == free ]] && break; sleep 0.05; done
check "an orphan keeps the lock: free once it is gone" "$(lock_state)" "free"

fixture
rm "${T:?}/bin/systemd-run"
DRIVER_PATH="$(minimal_path)" run_driver session A --dry-run
check "no systemd-run: refused, no fallback" "$RC" "1"
has "no systemd-run: says so" "$OUT" "systemd-run is not available"
check "no systemd-run: no lock taken" "$(file "$S/flock.calls")" ""

# A runner that forks leaves its own pid in $!: the holder is the pid the
# held line names, and that is the process stopped.
fixture
touch "$S/systemd_run_forks"
run_driver session A --dry-run
check "a runner that forks: exit 0" "$RC" "0"
has "a runner that forks: the holder named by its line stopped" "$(events)" "holder released"
check "a runner that forks: lock released" "$(lock_state)" "free"
check "a runner that forks: no holder left running" "$(alive "$(head -n 1 "$S/holder.pids")")" "gone"

# The holder's scope is named after the label.
fixture
dump_env SERIAL04 SERIAL02 "recovery B 2tb"
write_state 3 "$(record_json system-recovery-A-2tb no)" "$(record_json "recovery B 2tb" no)"
run_driver session "recovery B 2tb" --dry-run
check "a label a unit name cannot carry: refused" "$RC" "1"
has "a label a domain name cannot carry: says so" "$OUT" "characters this script will not put in a libvirt domain's name"
check "a label a unit name cannot carry: no lock taken" "$(file "$S/flock.calls")" ""

echo "--- the claim is lost, and cannot be taken again"
fixture
touch "$S/kill_holder_at_start" "$S/busy_after_start"
{
    for ((i = 0; i < 6; i++)); do echo running; done
    echo "shut off"
} >"$S/states.running"
run_driver session A
check "claim gap: exit 5" "$RC" "5"
has "claim gap: the summary says it was not taken again" "$OUT" "LOST 1 time(s); NOT claimed again"
has "claim gap: a warning line says what that means" "$OUT" "the claim was lost and not taken again"
lacks "claim gap: never said to be claimed again" "$OUT" "and claimed again"
check "claim gap: one loss, however many tries" "$(grep -c 'is gone while the recovery OS may use' <<<"$OUT")" "1"
check "claim gap: tried again at each check" "$(($(grep -c '^hold-disk' "$S/holder.calls") > 3))" "1"
check "claim gap: the lock's record names a running process at the last check" "$(tail -n 1 "$S/lock.records.alive")" "alive"
check "claim gap: lock free at the end" "$(lock_state)" "free"
has "claim gap: no holder said to be stopped" "$OUT" "detached; no holder left to stop;"

fixture
touch "$S/kill_holder_at_start" "$S/busy_after_start" "$S/busy_once"
{
    for ((i = 0; i < 6; i++)); do echo running; done
    echo "shut off"
} >"$S/states.running"
run_driver session A
check "claim gap closed: exit 5" "$RC" "5"
has "claim gap closed: claimed again" "$OUT" "LOST 1 time(s) and claimed again"
lacks "claim gap closed: no gap in the summary" "$OUT" "NOT claimed again"
check "claim gap closed: the record names the holder that closed it" "$(tail -n 1 "$S/lock.records")" \
    "recovery-os VM session system-recovery-A-2tb pid $(tail -n 1 "$S/holder.pids")"

echo "--- the drive re-enumerates during a session"
fixture
echo "$DISK_A ../../sdk" >"$S/reenumerate"
{
    for ((i = 0; i < 6; i++)); do echo running; done
    echo "shut off"
} >"$S/states.running"
run_driver session A
check "re-enumerated: exit 5" "$RC" "5"
has "re-enumerated: said so at once" "$OUT" "re-enumerated during the session"
has "re-enumerated: in the summary" "$OUT" "the claim was on the old device"
has "re-enumerated: the old node's mounts, labelled as such" "$OUT" "(old device $T/dev/sdj)"
has "re-enumerated: the current node checked too" "$OUT" "(current device $T/dev/sdk)"
check "re-enumerated: everything given back" "$(lock_state)" "free"

fixture
echo "$DISK_A ../../sdk" >"$S/reenumerate"
printf 'sdk \nsdk1 \nsdk2 /mnt/y\n' >"$S/lsblk.mounts.sdk"
{
    for ((i = 0; i < 6; i++)); do echo running; done
    echo "shut off"
} >"$S/states.running"
run_driver session A
check "re-enumerated, current node mounted: exit 5" "$RC" "5"
has "re-enumerated, current node mounted: said" "$OUT" "MOUNTED: sdk2 on /mnt/y (current device $T/dev/sdk)"

echo "--- a partition mounted when the session ends"
fixture
printf 'sdj \nsdj1 \nsdj2 /mnt/x\n' >"$S/lsblk.mounts.sdj.after_start"
run_driver session A
check "mounted after: exit 5" "$RC" "5"
has "mounted after: in the summary" "$OUT" "MOUNTED: sdj2 on /mnt/x"

echo "--- the disk cannot be given back, and the holder is gone"
fixture
mkdir -p "$STATE"
printf '%s\n%s\n' 999999999 "$DISK_A" >"$STATE/system-recovery-A-2tb.holder"
printf "<disk type='block' device='disk'>\n  <source dev='%s'/>\n</disk>\n" "$DISK_A" >"$S/attached.xml"
touch "$S/detach_fail"
run_driver session-end A
check "detach fails, holder gone: exit 4" "$RC" "4"
has "detach fails, holder gone: the claim is gone" "$OUT" "the claim is gone"
lacks "detach fails, holder gone: no dead holder named as claiming" "$OUT" "still claims"

echo "--- the reader's layout (bd eg4j.19): facts in rows, the deciding line apart, a RESULT block"
fixture
run_driver session A
check "layout: a real session ends 0" "$RC" "0"
has "layout: the section header" "$OUT" "━━ recovery-OS session: system-recovery-A-2tb"
matches "layout: the header carries the local time and its zone" "$OUT" "━━ recovery-OS session: system-recovery-A-2tb -- [0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2} [A-Za-z0-9+-]+ ━━"
has "layout: the lock row" "$OUT" "lock           held: $LOCK -- backups and scrubs wait for this session"
has "layout: the egress row" "$OUT" "egress         192.168.122.0/24 direct (ip rule priority"
has "layout: the drive row" "$OUT" "drive          $DISK_A ($T/dev/sdj), matched by serial"
matches "layout: the guard row counts the paths" "$OUT" "session guard +a refusing btrbk bound over 6 paths"
has "layout: the RESULT block" "$OUT" "━━ RESULT ━━"
matches "layout: its row for the drive" "$OUT" "
  system-recovery-A-2tb +OK +"
matches "layout: the machine line the helper parses is unchanged" "$OUT" "(^|
)RESULT system-recovery-A-2tb 0 clean(
|$)"

fixture
units=()
for n in 1 2 3 4 5 6 7 8 9 10 11 12; do units+=("unit$n.service"); done
write_state 3 "$(record_with_runners system-recovery-A-2tb no '[]' '[]' "${units[@]}")"
run_driver session A --dry-run
check "layout: a long unit list: the session goes on" "$RC" "0"
has "layout: the units are counted, with where the list is" "$OUT" "13 enabled (full list: $STATE_FILE)"
lacks "layout: and not listed inline" "$OUT" "unit7.service"

fixture
write_state 3 "$(record_with_runners system-recovery-A-2tb may '["x.service runs btrbk via /a/b, /c/d","x.service runs btrbk via /c/d, /e/f","a plain reason","a plain reason"]' '[]')"
run_driver session A --dry-run
check "layout: reasons: the session goes on" "$RC" "0"
has "layout: reasons that differ by their paths are one line, each path once" "$OUT" "x.service runs btrbk via /a/b, /c/d, /e/f"
check "layout: a repeated reason is said once" "$(grep -c 'a plain reason' <<<"$OUT")" "1"

fixture
host_mount 3 "$WRITER_OUT"
run_driver session A
matches "layout: a refusal ends in a RESULT row that says why" "$OUT" "
  system-recovery-A-2tb +REFUSED +\\(drive in use on this host -- pid 4121 kate"
matches "layout: the refusal stands apart (a blank line before it)" "$OUT" "
REFUSED: drive in use on this host"

fixture
run_driver session A --dry-run --accept-boot-record-risk
matches "layout: a dry run has its RESULT too" "$OUT" "
  system-recovery-A-2tb +OK +"

echo "--- the boot record: would btrbk run when this OS boots (bd 1yg)"
fixture
run_driver session A --dry-run
check "record no: the session goes on" "$RC" "0"
matches "record no: the verdict shown" "$OUT" "btrbk +will not run at boot"
matches "record no: the enabled units shown" "$OUT" "units +fstrim.timer, sshd.service \\(2\\)"
matches "record no: when it was checked (local time, its zone), and how long ago" "$OUT" "checked [0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2} [A-Za-z0-9+-]+ \\(1h 00m ago\\)"
has "record no: which record" "$OUT" "schema 3, from $STATE_FILE"

# Attended, "will" goes on with a banner (decision 3 of bd 8249): the guard
# stops btrbk, the operator disables it in the session.
fixture
write_state 3 "$(record_json system-recovery-A-2tb will)" "$(record_json system-recovery-B-2tb no)"
run_driver session A --dry-run
check "record will, attended: the session goes on (decision 3)" "$RC" "0"
has "record will, attended: the banner" "$OUT" "WARNING: this OS runs btrbk at boot; the guard is stopping it now; disable it in this session"
has "record will: the reason shown" "$OUT" "              btrbk.timer starts btrbk.service, which runs btrbk at its next scheduled time after boot"
matches "record will: the verdict shown" "$OUT" "btrbk +will run at boot"
lacks "record will, attended: not refused" "$OUT" "REFUSED"
lacks "record will, attended: nothing overridden" "$OUT" "OVERRIDDEN"
fixture
write_state 3 "$(record_json system-recovery-A-2tb will)"
run_driver session A
check "record will, attended, a real session: ends clean" "$RC" "0"
check "record will, attended, a real session: the banner before the boot and again once the guard confirms" "$(grep -c 'WARNING: this OS runs btrbk at boot; the guard is stopping it now' <<<"$OUT")" "2"
fixture
run_driver session A
lacks "record no, a real session: no banner" "$OUT" "this OS runs btrbk at boot"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
run_driver session A --dry-run
has "record may: the reason shown" "$OUT" "              not read"
check "record may: the session goes on, the guard enforces" "$RC" "0"
matches "record may: says the guard is what enforces" "$OUT" "btrbk +may run at boot -- the session guard is what keeps it from running"

fixture
rm "${STATE_FILE:?}"
run_driver session A --dry-run
check "no record file: refused" "$RC" "1"
has "no record file: says so" "$OUT" "no boot record: $STATE_FILE does not exist"
has "no record file: offers a record without a backup (bd 58c8)" "$OUT" "(sudo btrdasd recovery-os record system-recovery-A-2tb), then start again"
check "no record file: nothing locked" "$(file "$S/flock.calls")" ""

fixture
rm "${STATE_FILE:?}"
mkdir "$STATE_FILE"
run_driver session A --dry-run
check "record that cannot be read: refused" "$RC" "1"
has "record that cannot be read: says so" "$OUT" "the boot record $STATE_FILE cannot be read"

fixture
printf 'not json\n' >"$STATE_FILE"
run_driver session A --dry-run
check "record not JSON: refused" "$RC" "1"
has "record not JSON: says so" "$OUT" "the boot record $STATE_FILE cannot be read"

fixture
: >"$STATE_FILE"
run_driver session A --dry-run
check "record empty: refused" "$RC" "1"
has "record empty: says so" "$OUT" "not one JSON document"

fixture
printf '{"schema_version":3,"drives":{}}{"schema_version":3,"drives":{}}\n' >"$STATE_FILE"
run_driver session A --dry-run
check "two documents in the record: refused" "$RC" "1"
has "two documents: says so" "$OUT" "not one JSON document"

# The same drive named twice: plain jq keeps the LAST, so 'will' then 'no'
# would read as 'no'. jq --stream sees both; never overridable (bd pc0).
fixture
write_state 4 "$(record_json system-recovery-A-2tb will)" "$(record_json system-recovery-A-2tb no)"
run_driver session A --dry-run
check "a drive named twice in the record: refused" "$RC" "1"
has "a drive named twice: names the key" "$OUT" "names a key twice (drives.system-recovery-A-2tb"
check "a drive named twice: nothing locked" "$(file "$S/flock.calls")" ""
fixture
write_state 4 "$(record_json system-recovery-A-2tb will)" "$(record_json system-recovery-A-2tb no)"
run_driver session A --dry-run --accept-boot-record-risk
check "a drive named twice: --accept-boot-record-risk does not lift it" "$RC" "1"
fixture
write_state 4 "$(record_json system-recovery-A-2tb no)" "$(record_json system-recovery-B-2tb no)"
run_driver session A --dry-run
check "two different drives, each once: not refused for it" "$RC" "0"
lacks "two different drives: no duplicate named" "$OUT" "names a key twice"

fixture
write_state 2 "$(record_json system-recovery-A-2tb no)"
run_driver session A --dry-run
check "schema 2: refused" "$RC" "1"
has "schema 2: says so" "$OUT" "is schema 2 -- this script reads schemas 3 and 4 only"
fixture
write_state 5 "$(record_json system-recovery-A-2tb no)"
run_driver session A --dry-run
check "schema 5, newer: refused too" "$RC" "1"
has "schema 5: says so" "$OUT" "is schema 5 -- this script reads schemas 3 and 4 only"
fixture
write_state 4 "$(record_json system-recovery-A-2tb no)"
run_driver session A --dry-run
check "schema 4 (the guest agent added): read" "$RC" "0"

fixture
write_state 3 "$(record_json system-recovery-B-2tb no)"
run_driver session A --dry-run
check "no entry for the label: refused" "$RC" "1"
has "no entry for the label: says so" "$OUT" "has no entry for 'system-recovery-A-2tb'"

fixture
write_state 3 "\"system-recovery-A-2tb\":{\"checked_epoch\":$(($(date +%s) - 60)),\"os\":null,\"error\":\"cannot read /mnt/x/@: No such file or directory\"}"
run_driver session A --dry-run
check "no inspected OS: refused" "$RC" "1"
has "no inspected OS: says so, with the error" "$OUT" "has no inspected OS (cannot read /mnt/x/@: No such file or directory)"

fixture
write_state 3 "\"system-recovery-A-2tb\":{\"checked_epoch\":$(($(date +%s) - 60)),\"os\":{},\"error\":null}"
run_driver session A --dry-run
check "no verdict: refused" "$RC" "1"
has "no verdict: says so" "$OUT" "has no btrbk-at-boot verdict"

fixture
write_state 3 "\"system-recovery-A-2tb\":{\"checked_epoch\":$(($(date +%s) - 60)),\"os\":{\"btrbk_at_boot\":{\"verdict\":\"sometimes\",\"reasons\":[]}},\"error\":null}"
run_driver session A --dry-run
check "an unknown verdict: refused" "$RC" "1"
has "an unknown verdict: says so" "$OUT" "has no btrbk-at-boot verdict ('sometimes')"

fixture
write_state 3 "\"system-recovery-A-2tb\":{\"os\":{\"btrbk_at_boot\":{\"verdict\":\"no\",\"reasons\":[]}},\"error\":null}"
run_driver session A --dry-run
check "no check time: refused" "$RC" "1"
has "no check time: says so" "$OUT" "has no check time"

fixture
write_state 3 "$(record_json system-recovery-A-2tb no $((9 * 86400)))"
run_driver session A --dry-run
check "record 9 days old: refused" "$RC" "1"
has "record 9 days old: says so" "$OUT" "older than 8 days"
has "record 9 days old: with its age" "$OUT" "9d 0h ago"

fixture
write_state 3 "$(record_json system-recovery-A-2tb no 7200)"
run_driver session A --dry-run
check "record 2 hours old: the session goes on" "$RC" "0"

fixture
write_state 3 "$(record_json system-recovery-A-2tb no -7200)"
run_driver session A --dry-run
check "record from the future: refused" "$RC" "1"
has "record from the future: says so" "$OUT" "dated in the future"
has "record from the future: no negative age" "$OUT" "(in the future)"

fixture
write_state 3 "$(record_json system-recovery-A-2tb no 7200)"
printf 'system-recovery-B-2tb %s\nsystem-recovery-A-2tb %s\n' "$(($(date +%s) - 60))" "$(($(date +%s) - 3600))" >"$SESSIONS"
run_driver session A --dry-run
check "record older than the last session: refused" "$RC" "1"
has "record older than the last session: says so" "$OUT" "before this drive's last VM session ended"
has "record older than the last session: offers a record without a backup (bd 58c8)" "$OUT" "or record it now, without a backup: sudo btrdasd recovery-os record system-recovery-A-2tb"

fixture
printf 'system-recovery-B-2tb %s\n' "$(($(date +%s) - 60))" >"$SESSIONS"
run_driver session A --dry-run
check "another drive's session does not count" "$RC" "0"

fixture
printf 'system-recovery-A-2tb %s\n' "$(($(date +%s) - 7200))" >"$SESSIONS"
run_driver session A --dry-run
check "a record made after the last session: the session goes on" "$RC" "0"

fixture
printf 'system-recovery-A-2tb yesterday\n' >"$SESSIONS"
run_driver session A --dry-run
check "a garbled session time: refused" "$RC" "1"
has "a garbled session time: says so" "$OUT" "cannot tell when this drive's last VM session ended"

fixture
: >"$SESSIONS"
run_driver session A --dry-run
check "an empty session-times file: refused" "$RC" "1"
has "an empty session-times file: says so" "$OUT" "$SESSIONS is empty"
run_driver session A --dry-run --accept-boot-record-risk
check "an empty session-times file: the override covers it" "$RC" "5"

fixture
printf 'system-recovery-B-2tb yesterday\nsystem-recovery-A-2tb %s\n' "$(($(date +%s) - 7200))" >"$SESSIONS"
run_driver session A --dry-run
check "another drive's garbled line: the file is not trusted" "$RC" "1"
has "another drive's garbled line: says which line" "$OUT" "line 1 of $SESSIONS is not"
has "another drive's garbled line: says how to put it right" "$OUT" "remove the bad line, or the whole file, at $SESSIONS, then run a backup with the drive attached"
lacks "another drive's garbled line: no advice that cannot help" "$OUT" "let the next backup run, with this drive attached, record it again"

fixture
printf 'system-recovery-A-2tb 0123\n' >"$SESSIONS"
run_driver session A --dry-run
check "a session time with a leading zero: refused" "$RC" "1"
has "a session time with a leading zero: says which line" "$OUT" "line 1 of $SESSIONS is not"

# Overridden, a session rewrites the file from its well-formed lines: another
# drive's line with no time it can read becomes that drive's line at "now"
# (so its next session waits for a new record), a line with no label goes.
fixture
printf 'system-recovery-B-2tb yesterday\nnot a session line at all\n' >"$SESSIONS"
run_driver session A --accept-boot-record-risk
check "overridden over a damaged file: ends, flagged" "$RC" "5"
matches "overridden over a damaged file: the other drive's line rewritten with a time" "$(grep '^system-recovery-B-2tb ' "$SESSIONS")" "^system-recovery-B-2tb [1-9][0-9]+$"
check "overridden over a damaged file: the line with no label dropped" "$(grep -c 'not a session line' "$SESSIONS")" "0"
has "overridden over a damaged file: says what it rewrote" "$OUT" "rewrote line 1 of $SESSIONS"
has "overridden over a damaged file: says what it dropped" "$OUT" "dropped line 2 of $SESSIONS"

fixture
mkdir -p "$SESSIONS"
run_driver session A --dry-run
check "session times not in a file: refused" "$RC" "1"
has "session times not in a file: says so" "$OUT" "is not a regular file"

echo "--- the boot record: --accept-boot-record-risk"
fixture
write_state 3 "$(record_json system-recovery-A-2tb will)"
run_driver session A --dry-run --accept-boot-record-risk
check "override, will: nothing to override attended (exit 0)" "$RC" "0"
lacks "override, will: nothing said overridden" "$OUT" "OVERRIDDEN"

fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
run_driver session A --dry-run --accept-boot-record-risk
check "override, may: nothing to override (exit 0)" "$RC" "0"

fixture
write_state 3 "$(record_json system-recovery-A-2tb no $((9 * 86400)))"
run_driver session A --dry-run --accept-boot-record-risk
check "override, 9 days old: goes on, flagged (exit 5)" "$RC" "5"
has "override, 9 days old: said loudly" "$OUT" "OVERRIDDEN (--accept-boot-record-risk): the record is 9d 0h old"
has "override, 9 days old: the dry run says why it exits 5" "$OUT" "dry run: the boot-record check was overridden"

fixture
write_state 3 "$(record_json system-recovery-A-2tb no 7200)"
printf 'system-recovery-A-2tb %s\n' "$(($(date +%s) - 3600))" >"$SESSIONS"
run_driver session A --dry-run --accept-boot-record-risk
check "override, before the last session: goes on, flagged (exit 5)" "$RC" "5"
has "override, before the last session: said loudly" "$OUT" "OVERRIDDEN (--accept-boot-record-risk): the record was made before this drive's last VM session ended"

fixture
write_state 3 "$(record_json system-recovery-A-2tb no $((9 * 86400)))"
run_driver session A --accept-boot-record-risk
check "override, a real session: ends, flagged" "$RC" "5"
has "override, a real session: in the summary's warnings" "$OUT" "Warnings      the boot-record check was overridden (--accept-boot-record-risk): the record is 9d 0h old"

fixture
rm "${STATE_FILE:?}"
run_driver session A --dry-run --accept-boot-record-risk
check "override never covers a missing record" "$RC" "1"
has "override never covers a missing record: that refusal, not another" "$OUT" "no boot record: $STATE_FILE does not exist"
fixture
printf 'not json\n' >"$STATE_FILE"
run_driver session A --dry-run --accept-boot-record-risk
check "override never covers a record that cannot be read" "$RC" "1"
has "override never covers a record that cannot be read: that refusal, not another" "$OUT" "the boot record $STATE_FILE cannot be read"
fixture
write_state 2 "$(record_json system-recovery-A-2tb no)"
run_driver session A --dry-run --accept-boot-record-risk
check "override never covers another schema" "$RC" "1"
has "override never covers another schema: that refusal, not another" "$OUT" "is schema 2 -- this script reads"
fixture
write_state 3 "$(record_json system-recovery-B-2tb no)"
run_driver session A --dry-run --accept-boot-record-risk
check "override never covers a missing entry" "$RC" "1"
has "override never covers a missing entry: that refusal, not another" "$OUT" "has no entry for 'system-recovery-A-2tb'"
fixture
write_state 3 "\"system-recovery-A-2tb\":{\"checked_epoch\":$(($(date +%s) - 60)),\"os\":null,\"error\":\"x\"}"
run_driver session A --dry-run --accept-boot-record-risk
check "override never covers an OS not inspected" "$RC" "1"
has "override never covers an OS not inspected: that refusal, not another" "$OUT" "has no inspected OS (x)"
fixture
write_state 3 "\"system-recovery-A-2tb\":{\"checked_epoch\":$(($(date +%s) - 60)),\"os\":{},\"error\":null}"
run_driver session A --dry-run --accept-boot-record-risk
check "override never covers a missing verdict" "$RC" "1"
has "override never covers a missing verdict: that refusal, not another" "$OUT" "has no btrbk-at-boot verdict"
fixture
write_state 3 "\"system-recovery-A-2tb\":{\"os\":{\"btrbk_at_boot\":{\"verdict\":\"no\",\"reasons\":[]}},\"error\":null}"
run_driver session A --dry-run --accept-boot-record-risk
check "override never covers a missing check time" "$RC" "1"
has "override never covers a missing check time: that refusal, not another" "$OUT" "has no check time"
fixture
write_state 3 "\"system-recovery-A-2tb\":{\"checked_epoch\":$(($(date +%s) - 60)),\"os\":{\"btrbk_at_boot\":{\"verdict\":\"no\",\"reasons\":[]}},\"error\":\"\"}"
run_driver session A --dry-run --accept-boot-record-risk
check "override never covers an error without text" "$RC" "1"
has "an error without text: still an error" "$OUT" "has no inspected OS (an error without text)"
fixture
printf '{"schema_version":"3","drives":{%s}}\n' "$(record_json system-recovery-A-2tb no)" >"$STATE_FILE"
run_driver session A --dry-run --accept-boot-record-risk
check "override never covers a schema that is not a number" "$RC" "1"
has "a string schema: said as such" "$OUT" "schema_version is not a number"
lacks "a string schema: not misreported as a missing entry" "$OUT" "has no entry for"
fixture
write_state 3 "\"system-recovery-A-2tb\":{\"checked_epoch\":100000000000000000,\"os\":{\"btrbk_at_boot\":{\"verdict\":\"no\",\"reasons\":[]}},\"error\":null}"
run_driver session A --dry-run --accept-boot-record-risk
check "override never covers a check time date cannot read" "$RC" "1"
has "a check time date cannot read: a refusal that says so" "$OUT" "REFUSED: the boot record for 'system-recovery-A-2tb' has a check time this host cannot read as a date"
fixture
write_state 3 "\"system-recovery-A-2tb\":{\"checked_epoch\":$(($(date +%s) * 1000)),\"os\":{\"btrbk_at_boot\":{\"verdict\":\"no\",\"reasons\":[]}},\"error\":null}"
run_driver session A --dry-run --accept-boot-record-risk
check "override never covers a record dated more than a day ahead (milliseconds)" "$RC" "1"
has "a record dated more than a day ahead: said" "$OUT" "more than a day in the future"
fixture
write_state 3 "$(record_json system-recovery-A-2tb no -7200)"
run_driver session A --dry-run --accept-boot-record-risk
check "override, 2 hours ahead (a clock skew): goes on, flagged (exit 5)" "$RC" "5"
for t in '"015260430204"' '"089"' '"1791099438"' 0; do
    fixture
    write_state 3 "\"system-recovery-A-2tb\":{\"checked_epoch\":$t,\"os\":{\"btrbk_at_boot\":{\"verdict\":\"no\",\"reasons\":[]}},\"error\":null}"
    run_driver session A --dry-run --accept-boot-record-risk
    check "override never covers a check time of $t" "$RC" "1"
    has "a check time of $t: said, not misread" "$OUT" "REFUSED: the boot record for 'system-recovery-A-2tb' has no check time"
done

echo "--- the boot record: the filesystem it was read from (bd DAS-Backup-Manager-df0)"
# A record describes the filesystem it was read from, not a label: a label
# pointed at another drive, or a filesystem made again, must never inherit the
# old drive's verdict. Never overridable.
fixture
run_driver session A --dry-run
check "df0, the record names config's filesystem: goes on" "$RC" "0"
matches "df0, the record names config's filesystem: shown" "$OUT" "filesystem +$UUID_A \\(the mount_uuid of system-recovery-A-2tb\\)"
for f in ABSENT null '"unknown"' '""' 7; do
    for o in "" --accept-boot-record-risk; do
        fixture
        write_state 3 "$(record_json system-recovery-A-2tb no 3600 "$f")"
        run_driver session A --dry-run $o
        check "df0, a record naming no filesystem ($f)${o:+, $o}: refused" "$RC" "1"
        has "df0, no filesystem ($f)${o:+, $o}: says so" "$OUT" "does not name the filesystem it was read from"
        check "df0, no filesystem ($f)${o:+, $o}: nothing locked" "$(file "$S/flock.calls")" ""
        check "df0, no filesystem ($f)${o:+, $o}: nothing held" "$(file "$S/holder.calls")" ""
    done
done
for o in "" --accept-boot-record-risk; do
    fixture
    write_state 3 "$(record_json system-recovery-A-2tb no 3600 '"ffffffff-0000-4000-8000-000000000000"')"
    run_driver session A --dry-run $o
    check "df0, a record of another filesystem${o:+, $o}: refused" "$RC" "1"
    has "df0, another filesystem${o:+, $o}: says which, and which config names" "$OUT" "was read from filesystem ffffffff-0000-4000-8000-000000000000, not $UUID_A, the mount_uuid of 'system-recovery-A-2tb'"
    check "df0, another filesystem${o:+, $o}: nothing locked" "$(file "$S/flock.calls")" ""
    check "df0, another filesystem${o:+, $o}: nothing held" "$(file "$S/holder.calls")" ""
done
# The filesystem was made again: config and partition 2 both name the new
# one, and the identity check passes -- only the record is of the old one.
fixture
dump_env SERIAL04 SERIAL02 system-recovery-B-2tb "ffffffff-0000-4000-8000-000000000000"
printf '%s\n' "ffffffff-0000-4000-8000-000000000000" >"$S/lsblk.uuid.sdj2"
run_driver session A --dry-run --accept-boot-record-risk
check "df0, a filesystem made again since the record: refused" "$RC" "1"
has "df0, made again: says so" "$OUT" "was read from filesystem $UUID_A, not ffffffff-0000-4000-8000-000000000000"
check "df0, made again: nothing held" "$(file "$S/holder.calls")" ""
write_state 3 "$(record_json system-recovery-A-2tb no)" "$(record_json system-recovery-B-2tb no)"
run_driver session A --dry-run
check "df0, made again, then recorded again: goes on" "$RC" "0"
# The label pointed at another drive: config now gives A's label B's drive
# (serial and filesystem); A's record is still of A's old drive.
fixture
dump_env SERIAL02 SERIAL02 system-recovery-B-2tb "$UUID_B"
run_driver session A --dry-run --accept-boot-record-risk
check "df0, the label pointed at another drive: refused" "$RC" "1"
has "df0, another drive: says so" "$OUT" "was read from filesystem $UUID_A, not $UUID_B"
check "df0, another drive: never held" "$(file "$S/holder.calls")" ""
# Partition 2 is checked against config, and config against the record: a
# record and config that agree, and a disk that does not, is refused too.
fixture
printf '%s\n' "ffffffff-0000-4000-8000-000000000000" >"$S/lsblk.uuid.sdj2"
run_driver session A --dry-run --accept-boot-record-risk
check "df0, the record and config agree, partition 2 does not: refused" "$RC" "1"
has "df0, partition 2 differs: says which" "$OUT" "carries filesystem ffffffff-0000-4000-8000-000000000000, not $UUID_A"
check "df0, partition 2 differs: never held" "$(file "$S/holder.calls")" ""
# No mount_uuid in config: neither the drive nor its record can be tied to a
# filesystem.
fixture
dump_env SERIAL04 SERIAL02 system-recovery-B-2tb ""
run_driver session A --dry-run --accept-boot-record-risk
check "df0, no mount_uuid in config: refused" "$RC" "1"
has "df0, no mount_uuid in config: says so" "$OUT" "has no mount_uuid in"
check "df0, no mount_uuid in config: nothing locked" "$(file "$S/flock.calls")" ""

echo "--- the contract: the boot record as the real btrdasd writes it (bd 1yg, df0)"
# Every test above reads a record this suite wrote to the contract. These read
# one the real btrdasd wrote. `recovery-os status --state-file` reads only a
# mounted target, and nothing here may mount, so the record is made in two
# steps, each by the binary: `recovery-os inspect --json` reads a fixture root
# as the drive's OS -- its `os` object is the very value the record stores per
# drive -- and that reading is seeded as the drive's last record, with a key
# btrdasd does not know; then `recovery-os status --state-file`, the drive not
# mounted, rewrites the whole file through btrdasd's own record types, keeping
# the drive's record as it was. The file the driver reads is the binary's: the
# unknown key gone proves the rewrite, and a mount_uuid the types did not keep
# would come back null, which the driver refuses. What only a mounted drive
# shows -- status writing the mount_uuid it read -- is the Rust tests' (and the
# first real run's): recovery_os.rs, status_records_the_filesystem_each_...
if [[ -z "${REAL_BTRDASD:-}" ]]; then
    echo "NOT RUN: the contract with the real btrdasd -- set REAL_BTRDASD to a built btrdasd (ctest does)"
else
    # A config the real btrdasd accepts, with the mirror target and the
    # mount_uuid this suite's dump-env gives system-recovery-A-2tb; its mount
    # point does not exist, so status finds the drive not mounted.
    contract_config() {
        cat >"$CW/config.toml" <<EOF
[general]
version = "0.7.22"
install_prefix = "/usr"
db_path = "$CW/index.db"
[init]
system = "systemd"
[schedule]
incremental = "03:00"
full = "Sun 04:00"
randomized_delay_min = 30
[[source]]
label = "s"
volume = "/vol"
device = "UUID=abc"
[[source.subvolumes]]
name = "@"
[[target]]
label = "primary-22tb"
serial = "SERIAL12"
mount = "$CW/not-mounted/primary"
role = "primary"
[target.retention]
daily = 7
[[target]]
label = "system-recovery-A-2tb"
serial = "SERIAL04"
mount = "$CW/not-mounted/a"
mount_uuid = "$UUID_A"
role = "mirror"
[target.retention]
daily = 7
[email]
enabled = false
[gui]
enabled = false
EOF
    }
    # An OS root whose btrbk.timer is enabled: $1 the root, $2 "config" to
    # give it btrbk's config (then btrbk will run at boot; without, it stops
    # at once, and the verdict is no).
    contract_root() {
        mkdir -p "$1/etc/systemd/system/timers.target.wants" "$1/usr/lib/systemd/system" "$1/usr/lib/modules/7.2.8-1-cachyos"
        printf 'PRETTY_NAME="Fixture"\n' >"$1/etc/os-release"
        printf '[Service]\nType=oneshot\nExecStart=/usr/bin/btrbk run\n' >"$1/usr/lib/systemd/system/btrbk.service"
        printf '[Timer]\nOnCalendar=daily\nPersistent=true\n' >"$1/usr/lib/systemd/system/btrbk.timer"
        ln -s /nonexistent/x/btrbk.timer "$1/etc/systemd/system/timers.target.wants/btrbk.timer"
        if [[ "${2:-}" == config ]]; then
            mkdir -p "$1/etc/btrbk"
            echo "volume /x" >"$1/etc/btrbk/btrbk.conf"
        fi
    }
    # The record, as above: $1 the root, $2 the seeded mount_uuid as
    # uuid_field takes it (ABSENT: as a writer before df0 left it). Sets
    # C_STATUS_RC; the record is $STATE_FILE.
    contract_record() {
        local entry os
        # Its exit status is the reading's verdict (1: stale, which a fixture
        # root without a pacman log is), not whether it printed the entry.
        entry="$("$REAL_BTRDASD" --json recovery-os inspect --root "$1" --label system-recovery-A-2tb \
            --config "$CW/config.toml" 2>&1)" || :
        os="$(jq -c '.os' <<<"$entry" 2>&1)" || os=""
        printf '{"schema_version":3,"drives":{"system-recovery-A-2tb":{"checked_epoch":%s,%s"os":%s,"error":null,"seeded":true}}}\n' \
            "$(($(date +%s) - 3600))" "$(uuid_field system-recovery-A-2tb "$2")" "${os:-null}" >"$STATE_FILE"
        C_STATUS_RC=0
        "$REAL_BTRDASD" recovery-os status --config "$CW/config.toml" --state-file "$STATE_FILE" >/dev/null 2>&1 || C_STATUS_RC=$?
    }
    contract_get() { # contract_get <jq filter on the label's record>
        jq -c --arg l system-recovery-A-2tb ".drives[\$l] | $1" "$STATE_FILE" 2>&1 || :
    }

    fixture
    CW="$T/contract"
    mkdir -p "$CW"
    contract_config
    contract_root "$CW/no"
    contract_root "$CW/will" config

    contract_record "$CW/no" ""
    check "contract, no: the real status rewrote the record (exit 0)" "$C_STATUS_RC" "0"
    check "contract, no: through btrdasd's own types (the seeded key gone)" "$(contract_get 'has("seeded")')" "false"
    check "contract, no: the verdict the binary read" "$(contract_get '.os.btrbk_at_boot.verdict')" '"no"'
    check "contract, no: the filesystem kept" "$(contract_get '.mount_uuid')" "\"$UUID_A\""
    check "contract, no: schema 4" "$(jq -c '.schema_version' "$STATE_FILE")" "4"
    run_driver session A --dry-run
    check "contract, no: the driver goes on" "$RC" "0"
    matches "contract, no: the driver read the binary's verdict" "$OUT" "btrbk +will not run at boot"
    has "contract, no: and its reason" "$OUT" "              btrbk.timer starts btrbk.service, which runs btrbk at its next scheduled time after boot, but /etc/btrbk.conf and /etc/btrbk/btrbk.conf are absent, so it stops at once"
    matches "contract, no: and its filesystem" "$OUT" "filesystem +$UUID_A \\(the mount_uuid of system-recovery-A-2tb\\)"

    contract_record "$CW/will" ""
    rm -f "${S:?}/flock.calls" "${S:?}/holder.calls" # the dry run above took and gave back both
    check "contract, will: the real status rewrote the record (exit 0)" "$C_STATUS_RC" "0"
    check "contract, will: the verdict the binary read" "$(contract_get '.os.btrbk_at_boot.verdict')" '"will"'
    run_driver session A --dry-run
    check "contract, will: the driver goes on attended, with the banner" "$RC" "0"
    has "contract, will: the banner" "$OUT" "this OS runs btrbk at boot; the guard is stopping it now"
    run_driver session A --dry-run --unattended
    check "contract, will: the driver refuses unattended" "$RC" "1"
    has "contract, will: because a will drive is attended only" "$OUT" "a \"will\" drive is updated attended only"

    # The guest agent as the real binary reads it (schema 4): installed the
    # way Arch's package lays it out, its udev rule starting it.
    contract_root "$CW/agent"
    mkdir -p "$CW/agent/var/lib/pacman/local/qemu-guest-agent-11.0.0-1" "$CW/agent/usr/lib/udev/rules.d"
    printf '%%NAME%%\nqemu-guest-agent\n\n%%VERSION%%\n11.0.0-1\n' >"$CW/agent/var/lib/pacman/local/qemu-guest-agent-11.0.0-1/desc"
    printf '[Service]\nExecStart=-/usr/bin/qemu-ga\n[Install]\n' >"$CW/agent/usr/lib/systemd/system/qemu-guest-agent.service"
    printf 'SUBSYSTEM=="virtio-ports", ENV{SYSTEMD_WANTS}="qemu-guest-agent.service"\n' >"$CW/agent/usr/lib/udev/rules.d/99-qemu-guest-agent.rules"
    contract_record "$CW/agent" ""
    check "contract, agent: the real status rewrote the record (exit 0)" "$C_STATUS_RC" "0"
    check "contract, agent: the binary read it installed and started at boot" "$(contract_get '.os.guest_agent | [.state, .installed, .enabled]')" '["read",true,true]'
    run_driver session A --dry-run --unattended
    check "contract, agent: the driver goes on unattended" "$RC" "0"
    matches "contract, agent: the driver read the binary's reading, in words" "$OUT" "guest agent +installed, starts at boot \\(started by usr/lib/udev/rules.d/99-qemu-guest-agent.rules"
    contract_record "$CW/no" ""
    check "contract, no agent: the binary read it unknown (no pacman database)" "$(contract_get '.os.guest_agent.state')" '"unreadable"'
    run_driver session A --dry-run --unattended
    check "contract, no agent: the driver refuses unattended" "$RC" "1"
    has "contract, no agent: because the agent is not known to run" "$OUT" "an unattended session needs the recovery OS's QEMU guest agent installed and started at boot"

    contract_record "$CW/no" ABSENT
    check "contract, a record from before df0: rewritten (exit 0)" "$C_STATUS_RC" "0"
    check "contract, a record from before df0: written back naming no filesystem" "$(contract_get 'has("mount_uuid"), .mount_uuid')" $'true\nnull'
    run_driver session A --dry-run --accept-boot-record-risk
    check "contract, a record from before df0: the driver refuses, overridden or not" "$RC" "1"
    has "contract, a record from before df0: because it names no filesystem" "$OUT" "does not name the filesystem it was read from"

    contract_record "$CW/no" '"ffffffff-0000-4000-8000-000000000000"'
    check "contract, a record of another filesystem: kept by the binary" "$(contract_get '.mount_uuid')" '"ffffffff-0000-4000-8000-000000000000"'
    run_driver session A --dry-run --accept-boot-record-risk
    check "contract, a record of another filesystem: the driver refuses" "$RC" "1"
    has "contract, a record of another filesystem: says which" "$OUT" "was read from filesystem ffffffff-0000-4000-8000-000000000000, not $UUID_A"
fi

echo "--- the boot record: where it is read from"
fixture
OS_STATE="$T/elsewhere.json"
cp "$STATE_FILE" "$OS_STATE"
run_driver session A --dry-run
check "DAS_RECOVERY_OS_STATE without the test hatch: refused" "$RC" "1"
has "DAS_RECOVERY_OS_STATE without the test hatch: says why" "$OUT" "honoured only with the test hatch"
OS_STATE=""

fixture
rm "${T:?}/bin/systemd-run"
ln -s "$(command -v bash)" "$T/bin/systemd-run"
DRIVER_PATH="$(minimal_path)" run_driver session A --dry-run
check "no jq: refused" "$RC" "1"
has "no jq: says so" "$OUT" "jq is not installed"
check "no jq: no lock taken" "$(file "$S/flock.calls")" ""

fixture
OS_STATE="$T/elsewhere.json"
cp "$STATE_FILE" "$OS_STATE"
mkdir -p "$STATE"
printf '%s\n%s\n' 999999999 "$DISK_A" >"$STATE/system-recovery-A-2tb.holder"
run_driver session-end A
check "session-end, DAS_RECOVERY_OS_STATE without the hatch: refused" "$RC" "1"
has "session-end, DAS_RECOVERY_OS_STATE without the hatch: says why" "$OUT" "honoured only with the test hatch"
check "session-end, DAS_RECOVERY_OS_STATE without the hatch: nothing done" "$(file "$S/virsh.calls")" ""
check "session-end, DAS_RECOVERY_OS_STATE without the hatch: no session time written" "$(file "$T/recovery-os-vm-sessions")" ""
OS_STATE=""

fixture
LOOP="$T/dev/loop7"
run_driver session-end system-recovery-A-2tb
check "session-end under the hatch without DAS_RECOVERY_OS_STATE: refused" "$RC" "1"
has "session-end under the hatch without DAS_RECOVERY_OS_STATE: says why" "$OUT" "the test hatch needs DAS_RECOVERY_OS_STATE"
LOOP=""

echo "--- the time of each session, kept for the boot-record check"
fixture
run_driver session A --dry-run
check "a dry run: no session time recorded" "$(file "$SESSIONS")" ""
fixture
printf 'system-recovery-B-2tb 1000\n' >"$SESSIONS"
run_driver session A
check "session: exit 0" "$RC" "0"
matches "session: its time recorded" "$(grep '^system-recovery-A-2tb ' "$SESSIONS")" "^system-recovery-A-2tb [0-9]+$"
check "session: the other drives' times kept" "$(grep '^system-recovery-B-2tb ' "$SESSIONS")" "system-recovery-B-2tb 1000"
check "session: one line per drive" "$(wc -l <"$SESSIONS")" "2"
matches "session: the new times flushed before they replace the old" "$(head -n 1 "$S/sync.calls")" "^-- .*/recovery-os-vm-sessions\.new\.[0-9]+$"
check "session: and the directory after, for the start and the end" "$(grep -cx -- "-- $T/var/lib/das-backup" "$S/sync.calls")" "2"
matches "session: recorded before the OS was resumed" "$(grep '^system-recovery-A-2tb ' "$S/sessions.at_resume")" "^system-recovery-A-2tb [0-9]+$"
check "session: ...and not before it started, paused (dmxt)" "$(grep -c '^system-recovery-A-2tb ' "$S/sessions.at_start" || :)" "0"
check "session: readable by all, written by its owner only" "$(stat -c %a "$SESSIONS")" "644"
run_driver session A --dry-run
check "the next session: refused until a backup run checks the OS again" "$RC" "1"
has "the next session: says why" "$OUT" "before this drive's last VM session ended"
write_state 3 "$(record_json system-recovery-A-2tb no -1)" "$(record_json system-recovery-B-2tb no)"
run_driver session A --dry-run
check "the next session, after a new check: goes on" "$RC" "0"
run_driver session B --dry-run
check "the other drive: not affected" "$RC" "0"

fixture
mkdir -p "$SESSIONS"
run_driver session A --accept-boot-record-risk
check "session time cannot be recorded: refused" "$RC" "1"
has "session time cannot be recorded: says why" "$OUT" "cannot record the start of this session"
lacks "session time cannot be recorded: the OS never ran" "$(events)" "virsh resume"
has "session time cannot be recorded: torn down while still paused" "$(events)" "virsh destroy"
check "session time cannot be recorded: lock free" "$(lock_state)" "free"

# Two sessions at once read and replace the one file (bd uk3v.12): the second
# waits for the first, or the first puts back a file without the second's line.
# write_time: one drive's record_session_time, in a shell of its own; it says
# its status, why it failed, and whether that shell still has the lock file open.
write_time() { # $1 label, $2 seconds, [$3] the wait for the lock
    env PATH="$T/bin:$PATH" STUB="$S" REAL_FLOCK="$REAL_FLOCK" REAL_STAT="$REAL_STAT" DAS_RECOVERY_VM_TEST_ROOT="$T" \
        DAS_RECOVERY_VM_SESSIONS_LOCK_SECS="${3:-20}" bash -c 'source "$1"
            LABEL=$2 SESSIONS_FILE=$4 TARGET_LABELS=(system-recovery-A-2tb system-recovery-B-2tb) rc=0
            record_session_time "$3" || rc=$?
            printf "rc=%s why=%s open=%s\n" "$rc" "$SESSIONS_FAILURE" "$(find "/proc/$$/fd" -lname "*sessions.lock" 2>/dev/null | wc -l)"' \
        _ "$DRIVER" "$1" "$2" "$SESSIONS" 2>&1
}
fixture
# The first writer to reach its flush has read the file and not replaced it:
# it stays there until the second has ended or has had 2 seconds to.
cat >"$T/bin/sync" <<'STUB'
#!/bin/bash
if mkdir "$STUB/first_sync" 2>/dev/null; then
    for ((i = 0; i < 40; i++)); do [[ -e "$STUB/second.done" ]] && break; sleep 0.05; done
fi
STUB
write_time system-recovery-A-2tb 1111 >"$S/first.out" &
first=$!
for ((i = 0; i < 200; i++)); do [[ -d "$S/first_sync" ]] && break; sleep 0.05; done
second_out="$(write_time system-recovery-B-2tb 2222)"
: >"$S/second.done"
wait "$first" || :
check "two session times at once: the first written" "$(file "$S/first.out")" "rc=0 why= open=0"
check "two session times at once: the second written" "$second_out" "rc=0 why= open=0"
check "two session times at once: both drives' lines kept" "$(sort "$SESSIONS")" "system-recovery-A-2tb 1111
system-recovery-B-2tb 2222"

# A lock that does not come free is a time that cannot be written: said, and
# at a session's start nothing is resumed.
fixture
printf 'system-recovery-B-2tb 1000\n' >"$SESSIONS"
exec {held}>"$SESSIONS.lock"
"$REAL_FLOCK" "$held"
matches "session times locked by another: a failure, with why" "$(write_time system-recovery-A-2tb 1111 1 {held}>&-)" "^rc=1 why=.*sessions\.lock.* open=0$"
DRIVER_EXTRA_ENV=(DAS_RECOVERY_VM_SESSIONS_LOCK_SECS=1)
run_driver session A
unset DRIVER_EXTRA_ENV
exec {held}>&-
check "session times locked by another: the session is refused" "$RC" "1"
has "session times locked by another: says why" "$OUT" "cannot record the start of this session"
lacks "session times locked by another: the OS never ran" "$(events)" "virsh resume"
check "session times locked by another: the file untouched" "$(file "$SESSIONS")" "system-recovery-B-2tb 1000"
run_driver session A
check "session times free again: exit 0" "$RC" "0"
check "session times: the lock file is its owner's alone" "$(stat -c %a "$SESSIONS.lock")" "600"

fixture
touch "$S/start_fail"
run_driver session A
check "start failed: refused" "$RC" "1"
check "start failed: no session time -- the OS never ran (dmxt)" "$(file "$SESSIONS")" ""
rm -f "${S:?}/start_fail"
run_driver session A --dry-run
check "start failed: the retry is admitted (dmxt)" "$RC" "0"
lacks "start failed: ...not refused for a session that never ran" "$OUT" "before this drive's last VM session ended"

# A managed-save image refuses the start; the OS never ran, so the retry the
# refusal promises is admitted (dmxt).
fixture
touch "$S/managed_save_at_attach"
run_driver session A
check "managed save at the start: refused" "$RC" "1"
check "managed save at the start: no session time (dmxt)" "$(file "$SESSIONS")" ""
rm -f "${S:?}/managed_save_at_attach"
run_driver session A --dry-run
check "managed save at the start: the retry is admitted (dmxt)" "$RC" "0"

# Started paused without the guard and torn down: nothing ran, and the retry
# never_ran_text promises is admitted (dmxt).
fixture
touch "$S/live_drops_guard"
run_driver session A
check "destroyed paused: exit 1" "$RC" "1"
has "destroyed paused: a retry is safe" "$OUT" "A retry is safe: run the session again"
check "destroyed paused: no session time (dmxt)" "$(file "$SESSIONS")" ""
rm -f "${S:?}/live_drops_guard"
run_driver session A --dry-run
check "destroyed paused: the retry is admitted (dmxt)" "$RC" "0"

echo "--- the session guard: btrbk cannot run in the booted recovery OS (bd 0zm)"
# A report line, as a recovery OS whose guard holds writes it: $1 the body,
# $2 its boot (BOOT_A by default).
# The stub's guest reports this boot, as the test's own lines do.
BOOT_A=aaaaaaaa-1111-4222-8333-444444444444
ENG4="das-vm-guard engaged 4 masks btrbk.service,btrbk.timer,cronie.service,crond.service"
LIFT4="das-vm-guard lifted 4 masks btrbk.service,btrbk.timer,cronie.service,crond.service"
BOOT_B=bbbbbbbb-1111-4222-8333-444444444444
# $3 its number in that boot (1 by default).
line() { printf '%s seq %s boot %s\n' "$1" "${3:-1}" "${2:-$BOOT_A}"; }
# A guest that keeps running until asked to stop, and stops when asked.
keeps_running() {
    for ((i = 0; i < 400; i++)); do echo running; done >"$S/states.running"
    printf 'shut off\n' >"$S/states.after_shutdown"
}

fixture
run_driver session A
check "guard: a session ends" "$RC" "0"
x="$S/defined.at_start.xml"
has "guard: the VM booted with SMBIOS strings" "$(file "$x")" "<sysinfo type='smbios'>"
has "guard: ...read from its sysinfo" "$(file "$x")" "<smbios mode='sysinfo'/>"
has "guard: the guard unit, a credential" "$(file "$x")" "<entry>io.systemd.credential.binary:systemd.extra-unit.das-vm-guard.service="
has "guard: the reporter unit, a credential" "$(file "$x")" "<entry>io.systemd.credential.binary:systemd.extra-unit.das-vm-guard-report.service="
has "guard: pulled in by sysinit.target" "$(file "$x")" "<entry>io.systemd.credential.binary:systemd.unit-dropin.sysinit.target~das-vm-guard="
has "guard: the refusing btrbk, a credential" "$(file "$x")" "<entry>io.systemd.credential.binary:das-vm-guard.btrbk="
for u in btrbk.service btrbk.timer cronie.service crond.service; do
    has "guard: $u masked" "$(file "$x")" "<entry>io.systemd.credential:systemd.extra-unit.$u=</entry>"
    check "guard: $u also held by a never-true condition, sorting last" \
        "$(credential "$x" "systemd.unit-dropin.$u~zzzzzzzz-das-vm-guard")" $'[Unit]\nConditionPathExists=/dev/null/das-vm-guard'
done
check "guard: those four masks, no more" "$(grep -c '<entry>io.systemd.credential:systemd.extra-unit\.' "$x")" "4"
check "guard: and four conditions" "$(grep -c '<entry>io.systemd.credential.binary:systemd.unit-dropin\.[^<]*~zzzzzzzz-das-vm-guard=' "$x")" "4"
check "guard: 4 units and drop-ins of its own, 2 strings per mask" "$(grep -c '<entry>' "$x")" "12"
has "guard: a confirmation channel" "$(file "$x")" "<target type='virtio' name='org.dasbackup.guard'/>"
has "guard: ...into a file" "$(file "$x")" "<channel type='file'>"
has "guard: ...in the session's own root-only directory" "$(file "$x")" "<source path='$STATE/system-recovery-A-2tb.guard'/>"
if command -v virt-xml-validate >/dev/null; then
    check "guard: the definition it boots is valid libvirt XML" "$(virt-xml-validate "$x" domain 2>&1 | tail -n 1)" "$x validates"
fi
g="$(credential "$x" systemd.extra-unit.das-vm-guard.service)"
for want in "DefaultDependencies=no" "ConditionPathExists=!/etc/initrd-release" "After=systemd-remount-fs.service" \
    "Before=systemd-udev-trigger.service local-fs-pre.target sysinit.target" "Type=oneshot" "RemainAfterExit=yes" \
    "TimeoutStartSec=60" "ImportCredential=das-vm-guard.btrbk" \
    "install -D -m 0755 \"\$\$CREDENTIALS_DIRECTORY/das-vm-guard.btrbk\" /run/das-vm-guard/btrbk" \
    "for p in /usr/bin/btrbk /usr/local/bin/btrbk /usr/local/sbin/btrbk /usr/sbin/btrbk /bin/btrbk /sbin/btrbk;" \
    "/usr/bin/mount --bind /run/das-vm-guard/btrbk" "> /dev/console" "> /run/issue.d/das-vm-guard.issue"; do
    has "guard unit: $want" "$g" "$want"
done
lacks "guard unit: not ordered after local-fs.target (udev coldplug runs before that)" "$g" "After=local-fs.target"
has "guard unit: announces itself on /dev/kmsg" "$g" "ExecStart=-/usr/bin/sh -c 'echo \"das-vm-guard: btrbk cannot run in this VM session; before pacman: systemctl stop das-vm-guard; after it: pacman -Qkk btrbk must find 0 altered files\" > /dev/kmsg'"
for want in "das-vm-guard: btrbk cannot run in this VM session (DAS recovery OS updater)." \
    "  To update, follow the first update in the disaster recovery guide. In short:" \
    "  1. lift it:    systemctl stop das-vm-guard   (if it failed: umount /usr/bin/btrbk /usr/local/bin/btrbk /usr/local/sbin/btrbk /usr/sbin/btrbk /bin/btrbk /sbin/btrbk)" \
    "  2. keyrings:   pacman -Sy archlinux-keyring cachyos-keyring" \
    "  3. drivers:    pin both worlds into the initramfs first (the guide, step 2)" \
    "  4. upgrade:    pacman -Su" \
    "  5. check:      pacman -Qkk btrbk   must find 0 altered files" \
    "  6. re-engage:  systemctl start das-vm-guard   (lifted, pacman hooks and units not masked can run btrbk)" \
    "  7. reboot, check uname -r, then systemctl poweroff"; do
    check "guard unit: at the console and the login prompt: ${want# }" "$(grep -c -F "echo \"$want\";" <<<"$g")" "2"
done
check "guard unit: stopping it lifts it, in reverse" "$(grep '^ExecStop=' <<<"$g")" \
    "ExecStop=-/usr/bin/umount /sbin/btrbk
ExecStop=-/usr/bin/umount /bin/btrbk
ExecStop=-/usr/bin/umount /usr/sbin/btrbk
ExecStop=-/usr/bin/umount /usr/local/sbin/btrbk
ExecStop=-/usr/bin/umount /usr/local/bin/btrbk
ExecStop=-/usr/bin/umount /usr/bin/btrbk
ExecStop=-/usr/bin/rm -f /run/issue.d/das-vm-guard.issue
ExecStop=-/usr/bin/sh -c 'echo \"das-vm-guard: lifted: btrbk can run again; its units and cron stay masked until the VM powers off\" > /dev/kmsg'"
has "guard unit: the console write cannot hold up the boot" "$g" "ExecStart=-/usr/bin/timeout 5 /usr/bin/sh -c '{ echo;"
check "guard: the drop-in, exactly" "$(credential "$x" 'systemd.unit-dropin.sysinit.target~das-vm-guard')" $'[Unit]\nWants=das-vm-guard.service das-vm-guard-report.service'
r="$(credential "$x" systemd.extra-unit.das-vm-guard-report.service)"
for want in "After=das-vm-guard.service" "ConditionPathExists=!/etc/initrd-release" "/dev/virtio-ports/org.dasbackup.guard" \
    "for u in btrbk.service btrbk.timer cronie.service crond.service;" "LoadState" "FragmentPath" "DropInPaths" \
    "masked) ;;" "/proc/sys/kernel/random/boot_id" "sleep 60; done" "findmnt -rn -o TARGET" "Type=simple" \
    "Restart=on-failure" "RestartSec=5" "StartLimitIntervalSec=1h" "StartLimitBurst=4" "/run/das-vm-guard/report.state"; do
    has "reporter unit: $want" "$r" "$want"
done
lacks "reporter unit: ordered before nothing" "$r" "Before="
lacks "reporter unit: runs as long as the VM does" "$r" "RuntimeMaxSec="
stub="$(credential "$x" das-vm-guard.btrbk)"
check "guard: the refusing btrbk is shell" "$(sh -n -c "$stub" 2>&1 && echo ok)" "ok"
has "guard: the refusing btrbk says so on /dev/kmsg" "$stub" "> /dev/kmsg"
has "guard: ...and exits nonzero" "$stub" "exit 1"
has "guard: confirmed, and said" "$OUT" "the session guard is engaged: $ENG4"
has "guard: in the summary" "$OUT" "Guard         engaged -- $ENG4 (1 boot; lifted 0 times)"
has "guard: the operator told what to do inside" "$OUT" "inside it, before updating: systemctl stop das-vm-guard; after: pacman -Qkk btrbk must find 0 altered files, then systemctl start das-vm-guard"
check "guard: defined before the attach and the start, the template again after the detach" \
    "$(calls_in_order "define --validate $STATE/system-recovery-A-2tb.domain.xml" "attach-device" "start --paused --force-boot recovery-os-updater-system-recovery-A-2tb" "detach-disk" "define --validate $STATE/system-recovery-A-2tb.plain.xml")" "yes"
check "guard: started paused, read back while paused, then resumed" \
    "$(calls_in_order "start --paused --force-boot recovery-os-updater-system-recovery-A-2tb" "dumpxml recovery-os-updater-system-recovery-A-2tb" "resume recovery-os-updater-system-recovery-A-2tb")" "yes"
lacks "guard: out of the definition afterwards (strings)" "$(file "$S/defined.xml")" "oemStrings"
lacks "guard: ...(channel)" "$(file "$S/defined.xml")" "org.dasbackup.guard"
lacks "guard: ...(smbios)" "$(file "$S/defined.xml")" "smbios"
check "guard: nothing of it left in the session's directory" "$(ls -A "$STATE")" ""
check "guard: never destroyed" "$(file "$S/forbidden")" ""
# The last report, and the domain's start and stop, kept beside the session
# history once the session's own files are gone (bd yvcs).
KEPT="$T/var/lib/das-backup/recovery-os-vm-guard"
has "guard: its last report kept beside the history" "$(file "$KEPT/system-recovery-A-2tb.report")" "$ENG4 seq 1 boot $BOOT_A"
matches "guard: ...with when the domain was resumed" "$(file "$KEPT/system-recovery-A-2tb.state")" "(^|"$'\n'")resumed=[[:digit:]]+("$'\n'"|$)"
matches "guard: ...and when it was seen off" "$(file "$KEPT/system-recovery-A-2tb.state")" "(^|"$'\n'")stopped=[[:digit:]]+("$'\n'"|$)"
check "guard: the kept report root's only" "$(stat -c %a "$KEPT/system-recovery-A-2tb.report" 2>/dev/null)" "600"
has "guard: where it is kept, said" "$OUT" "the session guard's last report is kept in $KEPT/system-recovery-A-2tb.report"

fixture
GUARD_SECS=default run_driver session A --dry-run
has "guard: the deadline without the knob is 15 minutes" "$OUT" "the session guard must report within 0h 15m 00s"

# What the record names is masked too -- by name, and only names that are
# unit names; nothing else from the record reaches a credential. A "no"
# record, so the names it will not mask cost a warning, not the session.
fixture
write_state 3 "$(record_with_runners system-recovery-A-2tb no \
    '["btrbk-hourly.timer starts btrbk-hourly.service, which runs btrbk at its next scheduled time after boot, its config unknown: a test","mkinitcpio-generate-shutdown-ramfs.service may run btrbk: a script not read","x=y.service may run btrbk: a test","more than 4096 units start at boot: the rest were not read"]' \
    '[{"source":"spike-btrbk-at-boot.service","via":"multi-user.target"},{"source":"etc/cron.d/backup","via":"cronie.service"},{"source":"a=b.service","via":"x y.timer"},{"source":"das-vm-guard.service","via":null},{"source":"sysinit.target","via":null},{"source":"../evil.service","via":"das-vm-guard-report.service"},{"source":"evil.service\n<entry>io.systemd.credential:systemd.extra-unit.sshd.service=</entry>","via":"multi-user.target"},{"source":"evil\u001b[31m.service","via":null},{"source":"etc/cron.d/other","via":"fcron.service"},{"source":"backup@.service","via":null},{"source":"backup@daily.service","via":"backup.timer"},{"source":"etc/cron.d/third","via":"bcron.service"},{"source":"tail.service=x","via":null},{"source":"systemd-backlight@backlight:acpi_video0.service","via":null},{"source":"é.service","via":null}]' \
    fcron.service anacron.timer)"
LC_ALL=en_US.UTF-8 run_driver session A
check "guard, what the record names: a session ends, flagged" "$RC" "5"
check "guard, what the record names: virsh runs in the C locale (its answers in English)" "$(sort -u "$S/virsh.lc_all")" "C"
x="$S/defined.at_start.xml"
masks="btrbk.service btrbk.timer cronie.service crond.service anacron.timer backup@daily.service bcron.service btrbk-hourly.service btrbk-hourly.timer fcron.service mkinitcpio-generate-shutdown-ramfs.service spike-btrbk-at-boot.service"
for u in $masks; do
    has "guard, what the record names: $u masked" "$(file "$x")" "<entry>io.systemd.credential:systemd.extra-unit.$u=</entry>"
done
check "guard, what the record names: twelve masks, no more" "$(grep -c '<entry>io.systemd.credential:systemd.extra-unit\.' "$x")" "12"
for bad in "a=b.service" "x y.timer" "x=y.service" "evil." "evil?" "sshd.service" "multi-user.target=" "sysinit.target=" \
    "systemd.extra-unit.das-vm-guard.service=</entry>" "systemd.extra-unit.das-vm-guard-report.service=</entry>" "cron.d" \
    "backup@.service" "tail.service" "acpi_video0" $'\xc3\xa9'; do
    lacks "guard, a name that is no plain unit never reaches a credential: $bad" "$(file "$x")" "$bad"
done
for said in "a=b.service" "x=y.service" "das-vm-guard.service" "das-vm-guard-report.service" "sysinit.target" "multi-user.target" "evil?[31m.service" "backup@.service" "tail.service=x" "systemd-backlight@backlight:acpi_video0.service" "??.service"; do
    has "guard, a name it will not mask, said: $said" "$OUT" "not masked: '$said'"
done
lacks "guard, a name it will not mask: no control character reaches the terminal" "$OUT" $'\e'
has "guard, what the record names: the reporter checks every mask" "$(credential "$x" systemd.extra-unit.das-vm-guard-report.service)" "for u in ${masks};"
has "guard, what the record names: confirmed with all twelve" "$OUT" "das-vm-guard engaged 12 masks ${masks// /,}"
has "guard, what the record names: what it would not mask, in the summary" "$OUT" "Warnings      the boot record names units the guard cannot mask:"

# M-2: on a "may" record, a named runner the guard cannot mask refuses the
# session before anything is taken -- whatever the reason it cannot.
fixture
write_state 3 "$(record_with_runners system-recovery-A-2tb may '["a test"]' '[{"source":"a=b.service","via":null}]')"
run_driver session A --dry-run
check "guard, may, a runner it cannot mask: refused" "$RC" "1"
has "guard, may, a runner it cannot mask: says which" "$OUT" "REFUSED: the boot record says btrbk may run when this OS boots, and names units the session guard cannot mask: 'a=b.service'"
check "guard, may, a runner it cannot mask: nothing locked" "$(file "$S/flock.calls")" ""

fixture
runners='['
for ((i = 1; i <= 70; i++)); do runners+="$(printf '{"source":"r%02d.service","via":null},' "$i")"; done
write_state 3 "$(record_with_runners system-recovery-A-2tb may '["a test"]' "${runners%,}]")"
run_driver session A
check "guard, may, 70 runners: refused" "$RC" "1"
has "guard, may, 70 runners: names the ones past the limit" "$OUT" "names units the session guard cannot mask: r61.service r62.service r63.service r64.service r65.service r66.service r67.service r68.service r69.service r70.service (it masks at most 64)"
lacks "guard, may, 70 runners: never booted" "$(events)" "virsh start"

fixture
write_state 3 "$(record_with_runners system-recovery-A-2tb no '["a test"]' "${runners%,}]")"
run_driver session A
check "guard, no, 70 runners: a session ends, flagged" "$RC" "5"
check "guard, no, 70 runners: 64 masks in all" "$(grep -c '<entry>io.systemd.credential:systemd.extra-unit\.' "$S/defined.at_start.xml")" "64"
has "guard, no, 70 runners: the first 60 of them, in order" "$(file "$S/defined.at_start.xml")" "systemd.extra-unit.r60.service="
has "guard, no, 70 runners: the rest in the summary" "$OUT" "Warnings      the boot record names units the guard cannot mask: r61.service r62.service"
# The SMBIOS budget at the limit: OEM strings are counted in one byte.
entries=$(grep -c '<entry>' "$S/defined.at_start.xml" 2>/dev/null) || entries=0
check "guard, 64 masks: strings within SMBIOS's 255" "$((entries <= 255))" "1"
bytes=$(sed -n 's|.*<entry>\(.*\)</entry>.*|\1|p' "$S/defined.at_start.xml" 2>/dev/null | wc -c) || bytes=0
check "guard, 64 masks: under 64 KiB of strings ($entries strings, $bytes bytes)" "$((bytes < 65536))" "1"

# I-1: the guard is checked in the started domain while it is paused, before
# it runs. Without it there, the domain is destroyed -- it never ran a single
# instruction -- and nothing boots.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/live_drops_guard"
keeps_running
run_driver session A
check "guard not in the started domain, may: refused" "$RC" "1"
has "guard not in the started domain, may: said" "$OUT" "the started domain does not carry the session guard (missing: io.systemd.credential.binary:systemd.extra-unit.das-vm-guard.service"
has "guard not in the started domain, may: destroyed while paused" "$(events)" "virsh start|virsh destroy|virsh detach|virsh define|holder released|"
lacks "guard not in the started domain, may: never resumed" "$(events)" "virsh resume"
has "guard not in the started domain, may: says it never ran" "$OUT" "it was destroyed while still paused, before it ran a single instruction"
check "guard not in the started domain, may: no forbidden destroy" "$(file "$S/forbidden")" ""
check "guard not in the started domain, may: lock free" "$(lock_state)" "free"

fixture
touch "$S/live_drops_guard"
run_driver session A
check "guard not in the started domain, no record: refused too" "$RC" "1"
lacks "guard not in the started domain, no record: never resumed" "$(events)" "virsh resume"

# 1518 (3): the started domain's definition cannot be read.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/dumpxml_live_fail"
run_driver session A
check "the started domain cannot be read: refused" "$RC" "1"
has "the started domain cannot be read: said" "$OUT" "cannot read the started domain's definition"
has "the started domain cannot be read: destroyed while paused" "$(events)" "virsh start|virsh destroy|"
lacks "the started domain cannot be read: never resumed" "$(events)" "virsh resume"

# virsh start says it failed, though the domain started (paused): it never
# ran, so it is destroyed, and the session ends.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/start_error_but_started"
run_driver session A
check "start fails though the domain started: exit 1" "$RC" "1"
has "start fails though the domain started: destroyed while paused" "$(events)" "virsh start|virsh destroy|virsh detach|"
lacks "start fails though the domain started: never resumed" "$(events)" "virsh resume"
check "start fails though the domain started: no forbidden destroy" "$(file "$S/forbidden")" ""
check "start fails though the domain started: lock free" "$(lock_state)" "free"

# Interrupted just as the recovery OS powered off: its report is judged before
# the disk -- and the report with the guard -- is given back.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
printf 'shut off\n' >"$S/states.running"
POLL=2 GUARD_SECS=300 run_interrupted session A
check "interrupted as it powers off, no report, may: exit 6" "$RC" "6"
has "interrupted as it powers off, no report, may: said" "$OUT" "but the session guard did not confirm on a \"may\" record (the recovery OS powered off without reporting, 0h 00m"
check "interrupted as it powers off, no report, may: the disk given back" "$(file "$S/attached.xml")" ""
check "interrupted as it powers off, no report, may: lock free" "$(lock_state)" "free"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
printf 'shut off\n' >"$S/states.running"
POLL=2 GUARD_SECS=300 run_interrupted session A
check "interrupted as it powers off, engaged: exit 1" "$RC" "1"
has "interrupted as it powers off, engaged: said" "$OUT" "session guard: engaged -- $ENG4 (1 boot; lifted 0 times)"

# The destroy of the paused domain fails: kept, never said to be destroyed,
# told it never ran and how to end it; session-end then finds nothing to judge.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/live_drops_guard" "$S/destroy_fail"
run_driver session A
check "guard missing, the destroy fails: kept (exit 3)" "$RC" "3"
lacks "guard missing, the destroy fails: never said to be destroyed" "$OUT" "it was destroyed while still paused"
has "guard missing, the destroy fails: said" "$OUT" "and it could not be destroyed: it is still paused, and has run nothing"
has "guard missing, the destroy fails: says it never ran" "$OUT" "was started paused and never resumed: it has not run a single instruction"
has "guard missing, the destroy fails: how to end it, once it reads paused and never run" "$OUT" "virsh --connect qemu:///system domstats --state --vcpu recovery-os-updater-system-recovery-A-2tb"
has "guard missing, the destroy fails: what the read must say" "$OUT" "(must say state.state=3, and vcpu.N.time=0 for every vCPU)"
lacks "guard missing, the destroy fails: never resumed" "$(events)" "virsh resume"
check "guard missing, the destroy fails: no forbidden destroy" "$(file "$S/forbidden")" ""
rm -f "${S:?}/destroy_fail"
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "session-end, started but never resumed: exit 0" "$RC" "0"
has "session-end, started but never resumed: nothing to judge" "$OUT" "session guard: never ran (started paused, never resumed): nothing to judge"

# A resume that fails: it may have run, so it is never destroyed.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/resume_fail"
run_driver session A
check "resume fails: the session is kept" "$RC" "3"
lacks "resume fails: never destroyed" "$(file "$S/virsh.calls")" "destroy"
check "resume fails: no forbidden destroy" "$(file "$S/forbidden")" ""
has "resume fails: the guard not judged, said" "$OUT" "THE SESSION GUARD HAS NOT BEEN JUDGED"

# I-1: a stop for the guard is ACPI, re-sent until the recovery OS is off.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
keeps_running
echo 2 >"$S/shutdown_ignore"
DRIVER_TIMEOUT=30 GRACE=10 RESEND=1 GUARD_SECS=1 run_driver session A
check "guard silent, may, the first requests dropped: exit 6" "$RC" "6"
check "guard silent, may, the first requests dropped: asked three times" "$(grep -c '^shutdown' "$S/virsh.calls")" "3"
check "guard silent, may, the first requests dropped: never destroyed" "$(file "$S/forbidden")" ""

# ...and when it never goes: kept, and told plainly what to do -- not to let
# an update finish.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
for ((i = 0; i < 400; i++)); do echo running; done >"$S/states.running"
DRIVER_TIMEOUT=30 GRACE=3 RESEND=1 GUARD_SECS=1 run_driver session A
check "guard silent, may, the guest ignores every request: kept (exit 3)" "$RC" "3"
matches "guard silent, may, the guest ignores every request: asked again and again" "$(grep -c '^shutdown' "$S/virsh.calls")" "^[2-9]$"
check "guard silent, may, the guest ignores every request: never destroyed" "$(file "$S/forbidden")" ""
has "guard silent, may, the guest ignores every request: says it is unguarded" "$OUT" "THE RECOVERY OS IS RUNNING WITHOUT A CONFIRMED SESSION GUARD"
has "guard silent, may, the guest ignores every request: says to power it off now" "$OUT" "Shut it down now"
lacks "guard silent, may, the guest ignores every request: never says to let the update finish" "$OUT" "Let the update finish"

# The recovery OS stays silent. On a "may" record: shut down (never
# destroyed), the disk given back, exit 6.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
keeps_running
DRIVER_TIMEOUT=20 GUARD_SECS=1 run_driver session A
check "guard silent, may: exit 6" "$RC" "6"
has "guard silent, may: said" "$OUT" "the session guard did not confirm: no report from the recovery OS within 0h 00m 01s of its start"
has "guard silent, may: asked to shut down" "$(events)" "virsh start|virsh resume|virsh shutdown|virsh detach|virsh define|holder released|"
check "guard silent, may: asked once" "$(grep -c '^shutdown' "$S/virsh.calls")" "1"
check "guard silent, may: never destroyed" "$(file "$S/forbidden")" ""
has "guard silent, may: in the summary" "$OUT" "Guard         NOT confirmed: no report from the recovery OS"
has "guard silent, may: a warning in the summary" "$OUT" "Warnings      the session guard did not confirm on a \"may\" record, so the recovery OS was asked to shut down"
check "guard silent, may: the disk given back" "$(file "$S/attached.xml")" ""
check "guard silent, may: lock free" "$(lock_state)" "free"
lacks "guard silent, may: out of the definition" "$(file "$S/defined.xml")" "oemStrings"

fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
keeps_running
DRIVER_TIMEOUT=20 GUARD_SECS=3 run_driver session A
check "guard silent, may, 3s: exit 6" "$RC" "6"
matches "guard silent, may, 3s: not before the deadline" "$OUT" "VM ran        0h 00m 0[3-9]s"

# On a "no" record: a loud warning, the session goes on, exit 5.
fixture
touch "$S/guard_silent"
for ((i = 0; i < 60; i++)); do echo running; done >"$S/states.running"
echo "shut off" >>"$S/states.running"
GUARD_SECS=1 run_driver session A
check "guard silent, no record: exit 5" "$RC" "5"
lacks "guard silent, no record: no shutdown" "$(events)" "virsh shutdown"
has "guard silent, no record: a warning in the summary" "$OUT" "Warnings      the session guard did not confirm (no report from the recovery OS"

# A "will" record, attended (decision 3), is no safer than "may".
fixture
write_state 3 "$(record_json system-recovery-A-2tb will)"
touch "$S/guard_silent"
keeps_running
DRIVER_TIMEOUT=20 GUARD_SECS=1 run_driver session A
check "guard silent, will: exit 6" "$RC" "6"
has "guard silent, will: shut down" "$(events)" "virsh shutdown"

# Off before it reported: nothing to shut down, the same verdict.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
GUARD_SECS=300 run_driver session A
check "guard, off before it reported, may: exit 6" "$RC" "6"
has "guard, off before it reported, may: said" "$OUT" "the recovery OS powered off without reporting"
matches "guard, off before it reported, may: how long it ran, said (bd yvcs)" "$OUT" "the recovery OS powered off without reporting, 0h 00m [[:digit:]]{2}s after its start"
lacks "guard, off before it reported, may: nothing to shut down" "$(events)" "virsh shutdown"

fixture
touch "$S/guard_silent"
GUARD_SECS=300 run_driver session A
check "guard, off before it reported, no record: exit 5" "$RC" "5"

# Every line is judged (1518 1), not only the first.
REPLY="$(mktemp)"
ROOTS+=("$REPLY")
judged() { # $1 the case, $2 the expected exit, $3 the expected words, $4 GUARD_SECS; the reply in $REPLY
    fixture
    write_state 3 "$(record_json system-recovery-A-2tb may)"
    cp "$REPLY" "$S/guard_reply"
    keeps_running
    DRIVER_TIMEOUT=20 GUARD_SECS="${4:-300}" run_driver session A
    check "guard, $1: exit $2" "$RC" "$2"
    has "guard, $1: said" "$OUT" "$3"
}
line "das-vm-guard NOT engaged: btrbk.timer is not masked (loaded);" >"$REPLY"
judged "not engaged" 6 "the recovery OS reports it NOT engaged: btrbk.timer is not masked (loaded);"
{ line "$ENG4"; line "das-vm-guard NOT engaged: das-vm-guard.service is failed;" "$BOOT_A" 2; } >"$REPLY"
judged "engaged, then not" 6 "the recovery OS reports it NOT engaged: das-vm-guard.service is failed;"
{ line "$ENG4"; line "$ENG4" "$BOOT_B"; line "das-vm-guard NOT engaged: btrbk.service is not masked (loaded);" "$BOOT_B" 2; } >"$REPLY"
judged "a second boot not engaged" 6 "the recovery OS reports it NOT engaged: btrbk.service is not masked (loaded);"
{ line "$ENG4"; line "$LIFT4" "$BOOT_B"; } >"$REPLY"
judged "a second boot that begins lifted" 6 "boot $BOOT_B began without the guard engaged"
{ line "$ENG4"; line "das-vm-guard engaged 3 masks btrbk.service,btrbk.timer,cronie.service" "$BOOT_A" 2; } >"$REPLY"
judged "a later line of another kind" 6 "a report line that is no report: 'das-vm-guard engaged 3 masks btrbk.service,btrbk.timer,cronie.service seq 2 boot $BOOT_A'"
line "das-vm-guard engaged 3 masks btrbk.service,btrbk.timer,cronie.service" >"$REPLY"
judged "another line" 6 "a report line that is no report: 'das-vm-guard engaged 3 masks btrbk.service,btrbk.timer,cronie.service seq 1 boot $BOOT_A'"
printf '%s\n' "$ENG4" >"$REPLY"
judged "a line without its boot" 6 "a report line that is no report: '$ENG4'"
printf 'das-vm-guard engaged 4 masks btrbk.service,btrbk.timer,cronie.service,crond.service\e[2J' >"$REPLY"
judged "an unfinished line" 6 "(an unfinished line: 'das-vm-guard engaged 4 masks btrbk.service,btrbk.timer,cronie.service,crond.service?[2J')" 1
lacks "guard, an unfinished line: no control character reaches the terminal" "$OUT" $'\e'
printf '%s seq 1 boot %s' "$ENG4" "$BOOT_A" >"$REPLY"
judged "the right line unfinished" 6 "no report from the recovery OS within" 1
# Lifted for the update, re-engaged, rebooted engaged: all as it should be.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
{ line "$ENG4"; line "$LIFT4" "$BOOT_A" 2; line "$ENG4" "$BOOT_A" 3; line "$ENG4" "$BOOT_B"; } >"$S/guard_reply"
run_driver session A
check "guard, lifted and rebooted: exit 0" "$RC" "0"
has "guard, lifted and rebooted: the summary counts both" "$OUT" "Guard         engaged -- $ENG4 (2 boots; lifted 1 time)"

# Reports for longer than the deadline, one at every look: each one counts.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
for ((i = 0; i < 80; i++)); do echo running; done >"$S/states.running"
echo "shut off" >>"$S/states.running"
GUARD_SECS=2 run_driver session A
check "guard, reporting for longer than the deadline: exit 0" "$RC" "0"
matches "guard, reporting for longer than the deadline: it ran past it" "$OUT" "VM ran        0h (00m 0[3-9]|00m [1-5][0-9]|0[1-9]m [0-5][0-9])s"

# The report cut in place (not virtlogd's way): what it held unread is lost,
# and said; the lines after it still judged -- a warning, exit 5.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
for ((i = 0; i < 8; i++)); do echo running; done >"$S/states.running"
echo "shut off" >>"$S/states.running"
echo "3 truncate" >"$S/guest.script"
DRIVER_TIMEOUT=20 GUARD_SECS=300 run_driver session A
check "guard, the report cut in place: exit 5" "$RC" "5"
has "guard, the report cut in place: said" "$OUT" "the report was cut in place"
has "guard, the report cut in place: in the summary" "$OUT" "Warnings      the session guard's report: the report was cut in place"
lacks "guard, the report cut in place: no shutdown" "$(events)" "virsh shutdown"

# Fail closed: no guard, no boot; and it never outlives a failed session.
fixture
touch "$S/define_fail_guarded"
run_driver session A
check "guard cannot be defined: refused" "$RC" "1"
has "guard cannot be defined: says so" "$OUT" "REFUSED: cannot define the session guard into recovery-os-updater-system-recovery-A-2tb"
lacks "guard cannot be defined: never booted" "$(events)" "virsh start"
check "guard cannot be defined: nothing attached" "$(file "$S/attach.log")" ""
check "guard cannot be defined: lock free" "$(lock_state)" "free"
check "guard cannot be defined: nothing left in the session's directory" "$(ls -A "$STATE")" ""

fixture
touch "$S/define_drops_guard"
run_driver session A
check "guard not kept by libvirt: refused" "$RC" "1"
has "guard not kept by libvirt: says so" "$OUT" "recovery-os-updater-system-recovery-A-2tb's definition does not carry the session guard after defining it (missing: io.systemd.credential.binary:systemd.extra-unit.das-vm-guard.service"
lacks "guard not kept by libvirt: never booted" "$(events)" "virsh start"
has "guard not kept by libvirt: the template defined again after it" "$(events)" "virsh define|virsh define|holder released|"

fixture
sed -i "s|^  </os>|  </os>\n  </os>|" "$T/usr/lib/das-backup/libvirt/recovery-os-updater.xml"
run_driver session A
check "guard, a template of another shape: refused" "$RC" "1"
has "guard, a template of another shape: says so" "$OUT" "cannot add the session guard to $STATE/system-recovery-A-2tb.plain.xml"
lacks "guard, a template of another shape: nothing defined" "$(file "$S/virsh.calls")" "define"
check "guard, a template of another shape: nothing left in the session's directory" "$(ls -A "$STATE")" ""

fixture
sed -i "s|^  </os>|  </os>\n  <sysinfo type='smbios'/>|" "$T/usr/lib/das-backup/libvirt/recovery-os-updater.xml"
run_driver session A
check "guard, a template with SMBIOS strings of its own: refused" "$RC" "1"

fixture
mkdir -p "$STATE"
line "$ENG4" >"$STATE/system-recovery-A-2tb.guard"
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
GUARD_SECS=300 run_driver session A
check "guard, an old report left behind: never taken for this session's" "$RC" "6"
has "guard, an old report left behind: this session's has none" "$OUT" "the recovery OS powered off without reporting"
lacks "guard, an old report left behind: never said to be engaged" "$OUT" "the session guard is engaged"

fixture
touch "$S/attach_fail"
run_driver session A
check "guard, the attach fails: refused" "$RC" "1"
lacks "guard, the attach fails: out of the definition again" "$(file "$S/defined.xml")" "oemStrings"

fixture
touch "$S/start_fail"
run_driver session A
check "guard, the start fails: refused" "$RC" "1"
lacks "guard, the start fails: out of the definition again" "$(file "$S/defined.xml")" "oemStrings"

fixture
touch "$S/define_fail_plain"
run_driver session A
check "guard cannot be taken out: exit 5" "$RC" "5"
has "guard cannot be taken out: in the summary" "$OUT" "Warnings      the session guard is still in recovery-os-updater-system-recovery-A-2tb's definition (virsh define $STATE/system-recovery-A-2tb.plain.xml failed"
check "guard cannot be taken out: the disk given back all the same" "$(file "$S/attached.xml")" ""
check "guard cannot be taken out: lock free" "$(lock_state)" "free"

fixture
touch "$S/define_keeps_guard"
run_driver session A
check "guard still there after the template is defined: exit 5" "$RC" "5"
has "guard still there after the template is defined: said" "$OUT" "Warnings      the session guard is still in recovery-os-updater-system-recovery-A-2tb's definition (recovery-os-updater-system-recovery-A-2tb's definition still carries it after defining"

fixture
run_driver session A --dry-run
check "guard, dry run: exit 0" "$RC" "0"
lacks "guard, dry run: nothing defined" "$(file "$S/virsh.calls")" "define"
has "guard, dry run: the guard it would carry, shown" "$OUT" "a refusing btrbk bound over 6 paths where present (/usr/bin/btrbk, /usr/local/bin/btrbk, /usr/local/sbin/btrbk, /usr/sbin/btrbk, /bin/btrbk and /sbin/btrbk); masks btrbk.service, btrbk.timer, cronie.service, crond.service"

for knob in 0 12x; do
    GUARD_SECS=$knob run_driver status
    check "guard knob $knob: a usage error" "$RC" "2"
    has "guard knob $knob: says which" "$OUT" "_GUARD_SECS, _RESEND_SECS, _CLOCK_GAP_SECS, _UPDATE_SECS, _AGENT_SECS, _AGENT_GRACE_SECS, _NET_SECS and _CARRIER_SECS take numbers above 0"
done
RESEND=0 run_driver status
check "resend knob 0: a usage error" "$RC" "2"
CLOCK_GAP=0 run_driver status
check "clock-gap knob 0: a usage error" "$RC" "2"

echo "--- I-2: a guard the driver never judged is judged by status and session-end"
# Interrupted before the recovery OS reported: the message says so.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
GUARD_SECS=300 run_interrupted session A
check "interrupted, not judged: kept (exit 3)" "$RC" "3"
has "interrupted, not judged: said" "$OUT" "THE SESSION GUARD HAS NOT BEEN JUDGED"
has "interrupted, not judged: where its report lands" "$OUT" "its report lands in $STATE/system-recovery-A-2tb.guard"
lacks "interrupted, not judged: never says to let the update finish" "$OUT" "Let the update finish"
check "interrupted, not judged: its session state root's only" "$(stat -c %a "$STATE/system-recovery-A-2tb.guard.state")" "600"
GUARD_SECS=300 run_driver status
check "status, a report not yet in: exit 0 within the deadline" "$RC" "0"
has "status, a report not yet in: said" "$OUT" "  Session guard   in the definition; no report yet"
echo "resumed=$(($(date +%s) - 1000))" >>"$STATE/system-recovery-A-2tb.guard.state" 2>/dev/null || :
GUARD_SECS=300 run_driver status
check "status, no report past the deadline: exit 6" "$RC" "6"
has "status, no report past the deadline: said" "$OUT" "  Session guard   in the definition; NOT engaged: no report from a recovery OS that ran"
line "das-vm-guard NOT engaged: btrbk.timer is not masked (loaded);" >"$STATE/system-recovery-A-2tb.guard" 2>/dev/null || :
run_driver status
check "status, a report NOT engaged: exit 6" "$RC" "6"
has "status, a report NOT engaged: said" "$OUT" "  Session guard   in the definition; NOT engaged: the recovery OS reports it NOT engaged: btrbk.timer is not masked (loaded);"
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "session-end, a report NOT engaged: exit 6" "$RC" "6"
has "session-end, a report NOT engaged: said, before anything is removed" "$OUT" "session guard: NOT engaged: the recovery OS reports it NOT engaged: btrbk.timer is not masked (loaded);"
check "session-end, a report NOT engaged: the disk given back all the same" "$(file "$S/attached.xml")" ""
check "session-end, a report NOT engaged: lock free" "$(lock_state)" "free"

for sig in TERM HUP; do
    fixture
    write_state 3 "$(record_json system-recovery-A-2tb may)"
    touch "$S/guard_silent"
    for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
    SIG=$sig GUARD_SECS=300 run_interrupted session A
    check "SIG$sig, not judged: kept (exit 3)" "$RC" "3"
    has "SIG$sig, not judged: said" "$OUT" "THE SESSION GUARD HAS NOT BEEN JUDGED"
done
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "session-end, no report from a domain that ran: exit 6" "$RC" "6"
has "session-end, no report from a domain that ran: said" "$OUT" "session guard: NOT engaged: no report from a recovery OS that ran"
has "session-end, no report, no libvirt log: how long it ran is not known, said (bd yvcs)" "$OUT" "how long it ran before it powered off is not known: its session had ended, and libvirt's log of recovery-os-updater-system-recovery-A-2tb has no shutdown after its start"
KEPT="$T/var/lib/das-backup/recovery-os-vm-guard"
check "session-end, no report: an empty report kept" "$(stat -c %s "$KEPT/system-recovery-A-2tb.report" 2>/dev/null)" "0"
matches "session-end, no report: its start kept" "$(file "$KEPT/system-recovery-A-2tb.state")" "(^|"$'\n'")resumed=[[:digit:]]+("$'\n'"|$)"
lacks "session-end, no report: no stop it does not know" "$(file "$KEPT/system-recovery-A-2tb.state")" "stopped="
check "session-end, no report: the session's own files gone" "$(ls -A "$STATE")" ""

# The same, with libvirt's log of the domain saying when it shut down: a
# shutdown 42 s after the start -- in the middle of a boot -- is said so.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
GUARD_SECS=300 run_interrupted session A
check "no report, libvirt's log: kept (exit 3)" "$RC" "3"
t0=$(($(date +%s) - 600))
echo "resumed=$t0" >>"$STATE/system-recovery-A-2tb.guard.state" 2>/dev/null || :
mkdir -p "$T/var/log/libvirt/qemu"
{
    printf '%s: starting up libvirt version: 11.9.0\n' "$(date -u -d "@$t0" '+%Y-%m-%d %H:%M:%S.123+0000')"
    printf '%s: shutting down, reason=shutdown\n' "$(date -u -d "@$((t0 - 7200))" '+%Y-%m-%d %H:%M:%S.000+0000')"
    printf '%s: shutting down, reason=shutdown\n' "$(date -u -d "@$((t0 + 42))" '+%Y-%m-%d %H:%M:%S.456+0000')"
} >"$T/var/log/libvirt/qemu/recovery-os-updater-system-recovery-A-2tb.log"
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "session-end, no report, libvirt's log: exit 6" "$RC" "6"
has "session-end, no report, libvirt's log: how long it ran, said" "$OUT" "session guard: NOT engaged: no report from a recovery OS that ran; it ran 0h 00m 42s from its start before it powered off (libvirt's log of recovery-os-updater-system-recovery-A-2tb)"
has "session-end, no report, libvirt's log: the stop kept with the report" "$(file "$T/var/lib/das-backup/recovery-os-vm-guard/system-recovery-A-2tb.state")" "stopped=$((t0 + 42))"
# A shutdown line from before this start is not this run's: unknown.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
GUARD_SECS=300 run_interrupted session A
t0=$(($(date +%s) - 600))
echo "resumed=$t0" >>"$STATE/system-recovery-A-2tb.guard.state" 2>/dev/null || :
mkdir -p "$T/var/log/libvirt/qemu"
printf '%s: shutting down, reason=shutdown\n' "$(date -u -d "@$((t0 - 7200))" '+%Y-%m-%d %H:%M:%S.000+0000')" >"$T/var/log/libvirt/qemu/recovery-os-updater-system-recovery-A-2tb.log"
printf 'shut off\n' >"$S/states"
run_driver session-end A
has "session-end, no report, only an older shutdown in libvirt's log: not known, said" "$OUT" "how long it ran before it powered off is not known"

fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
GUARD_SECS=300 run_interrupted session A
{ line "$ENG4"; line "$LIFT4" "$BOOT_A" 2; } >"$STATE/system-recovery-A-2tb.guard" 2>/dev/null || :
run_driver status
check "status, engaged: exit 0" "$RC" "0"
has "status, engaged: said" "$OUT" "  Session guard   in the definition; engaged (1 boot; lifted 1 time)"
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "session-end, engaged: exit 0" "$RC" "0"
has "session-end, engaged: said" "$OUT" "session guard: engaged (1 boot; lifted 1 time)"
check "session-end, engaged: then removed" "$(ls -A "$STATE")" ""

fixture
touch "$S/guard_silent"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
GUARD_SECS=300 run_interrupted session A
line "das-vm-guard NOT engaged: btrbk.timer is not masked (loaded);" >"$STATE/system-recovery-A-2tb.guard" 2>/dev/null || :
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "session-end, NOT engaged on a no record: exit 5" "$RC" "5"

fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
GUARD_SECS=300 run_interrupted session A
rm -f "${STATE:?}/system-recovery-A-2tb.guard"
mkdir "$STATE/system-recovery-A-2tb.guard" 2>/dev/null || :
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "session-end, a report it cannot read: exit 6" "$RC" "6"
has "session-end, a report it cannot read: said" "$OUT" "cannot be read"

echo "--- a session's guard left behind: session-end takes it out, under the lock"
fixture
run_driver session A
cp "$S/defined.at_start.xml" "$S/defined.xml" 2>/dev/null || :
run_driver status
has "status: a guard left in the definition" "$OUT" "  Session guard   in the definition"
check "status, a guard left without its session state: exit 6" "$RC" "6"
has "status, a guard left without its session state: cannot be judged" "$OUT" "  Session guard   in the definition; cannot be judged: no session state for it"
rm -f "${S:?}/lock.at_define"
run_driver session-end A
check "session-end, guard left, its session state gone: exit 6" "$RC" "6"
has "session-end, guard left, its session state gone: says it cannot be judged" "$OUT" "session guard: cannot be judged"
has "session-end, guard left: says so" "$OUT" "the session guard was still in recovery-os-updater-system-recovery-A-2tb's definition and is out of it now"
lacks "session-end, guard left: out of the definition" "$(file "$S/defined.xml")" "io.systemd.credential"
check "session-end, guard left: from the template" "$(tail -n 2 "$S/virsh.calls" | head -n 1)" "define --validate $STATE/system-recovery-A-2tb.plain.xml"
matches "session-end, guard left: under the maintenance lock, its own" "$(tail -n 1 "$S/lock.at_define")" "^recovery-os VM session system-recovery-A-2tb pid [0-9]+$"
check "session-end, guard left: the lock free again" "$(lock_state)" "free"
run_driver status
has "status: then no guard" "$OUT" "  Session guard   none"
grep -v "org.dasbackup.guard" "$S/defined.at_start.xml" >"$S/defined.xml" || :
run_driver status
has "status: strings left without the port, seen" "$OUT" "  Session guard   in the definition"
grep -v "<entry>" "$S/defined.at_start.xml" >"$S/defined.xml" || :
run_driver status
has "status: the port left without the strings, seen" "$OUT" "  Session guard   in the definition"
cp "$S/defined.at_start.xml" "$S/defined.xml" 2>/dev/null || :
start_blocker
run_driver session-end A
check "session-end, guard left, the lock held: refused" "$RC" "1"
has "session-end, guard left, the lock held: says by whom" "$OUT" "is held by"
has "session-end, guard left, the lock held: the guard stays" "$(file "$S/defined.xml")" "org.dasbackup.guard"
stop_blocker
cp "$S/defined.at_start.xml" "$S/defined.xml" 2>/dev/null || :
touch "$S/define_fail_plain"
run_driver session-end A
check "session-end, guard left, cannot take it out: nonzero" "$((RC != 0))" "1"
has "session-end, guard left, cannot take it out: says so" "$OUT" "the session guard is still in recovery-os-updater-system-recovery-A-2tb's definition"

echo "--- izn9: after the guard confirmed, silence is a warning; after a reset, a new boot must confirm"
# The masks' digest, as a heartbeat names them.
ENG4C="das-vm-guard engaged 4 masks sha256:$(printf '%s' btrbk.service,btrbk.timer,cronie.service,crond.service | sha256sum | cut -c1-16)"
# A guest that runs $1 looks, then powers off by itself -- or when asked.
runs_for() {
    for ((i = 0; i < $1; i++)); do echo running; done >"$S/states.running"
    echo "shut off" >>"$S/states.running"
    printf 'shut off\n' >"$S/states.after_shutdown"
}

# The reporter dies after the guard confirmed: the guard itself (the bind
# mount, the masks) does not depend on it, so nothing is stopped for it -- a
# warning, said again, and in the summary.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 60
echo "3 silence" >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=1 run_driver session A
check "reporter silent after it confirmed, may: a warning, not a stop (exit 5)" "$RC" "5"
lacks "reporter silent after it confirmed, may: never asked to shut down" "$(events)" "virsh shutdown"
check "reporter silent after it confirmed, may: never destroyed" "$(file "$S/forbidden")" ""
matches "reporter silent after it confirmed, may: the warning, said again" "$(grep -c "THE SESSION GUARD'S REPORTER IS SILENT" <<<"$OUT")" "^([2-9]|[1-9][0-9]+)$"
has "reporter silent after it confirmed, may: both causes it cannot tell apart" "$OUT" "Either its reporter stopped -- the guard itself, the bind mount and the masks, does not depend on it -- or the recovery OS has hung: this script cannot tell which, and does not stop it for that"
has "reporter silent after it confirmed, may: how to look" "$OUT" "Look: virt-viewer --connect qemu:///system --attach recovery-os-updater-system-recovery-A-2tb (inside it: systemctl status das-vm-guard-report das-vm-guard)"
has "reporter silent after it confirmed, may: in the summary" "$OUT" "Warnings      the session guard's reporter went silent 1 time"
has "reporter silent after it confirmed, may: the guard engaged all the same" "$OUT" "Guard         engaged -- $ENG4 (1 boot; lifted 0 times)"
check "reporter silent after it confirmed, may: the reset watch ended by the driver" "$(watch_ended)" "1 started, 1 ended by the driver"

# ...unless the reset watch is down: then a reset cannot be ruled out, and
# silence fails closed as a boot without the guard would.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 60
echo "3 silence" >"$S/guest.script"
touch "$S/event_dies"
DRIVER_TIMEOUT=40 GUARD_SECS=1 run_driver session A
check "reset watch down, then silence, may: shut down (exit 6)" "$RC" "6"
has "reset watch down, then silence, may: the watch's end said, with why" "$OUT" "THE RESET WATCH HAS STOPPED (libvirt's event stream ended: error: internal error: client socket is closed)"
has "reset watch down, then silence, may: said" "$OUT" "with the reset watch down (libvirt's event stream ended"
has "reset watch down, then silence, may: asked to shut down" "$(events)" "virsh shutdown"
check "reset watch down, then silence, may: never destroyed" "$(file "$S/forbidden")" ""

# A reset, then nothing from a new boot: a boot that came without the guard
# says nothing -- shut down (ACPI), exit 6.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 60
printf '3 reset %s\n3 silence\n' "$BOOT_B" >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=1 run_driver session A
check "a reset, then silence, may: shut down (exit 6)" "$RC" "6"
has "a reset, then silence, may: the reset seen" "$OUT" "the recovery OS was reset (a reboot inside it, or virsh reset): a boot after that must report its guard engaged within 0h 00m 01s"
has "a reset, then silence, may: said" "$OUT" "the session guard did not confirm: the recovery OS was reset, and no boot after that reported its guard engaged within 0h 00m 01s"
has "a reset, then silence, may: asked to shut down" "$(events)" "virsh resume|virsh shutdown|virsh detach"
check "a reset, then silence, may: never destroyed" "$(file "$S/forbidden")" ""

# A reset, then the new boot reports engaged: nothing to do.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 12
printf '3 reset %s\n' "$BOOT_B" >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=2 run_driver session A
check "a reset, then the new boot engaged, may: exit 0" "$RC" "0"
has "a reset, then the new boot engaged, may: said" "$OUT" "the boot after the reset reports its guard engaged (boot $BOOT_B)"
has "a reset, then the new boot engaged, may: in the summary" "$OUT" "Guard         engaged -- $ENG4 (2 boots; lifted 0 times; 1 reset)"
lacks "a reset, then the new boot engaged, may: no shutdown" "$(events)" "virsh shutdown"

# A reset, then lines only of the boot from before it: no new boot answered.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 60
printf '3 reset %s\n' "$BOOT_A" >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=1 run_driver session A
check "a reset, then only the old boot's lines, may: shut down (exit 6)" "$RC" "6"
has "a reset, then only the old boot's lines, may: said" "$OUT" "no boot after that reported its guard engaged"

# A boot loop: a reset every few looks, no boot reporting. The deadline runs
# from the first reset not answered -- the next ones do not push it out.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 200
for ((p = 3; p < 200; p += 3)); do printf '%s reset %s\n%s silence\n' "$p" "$BOOT_B" "$p"; done >"$S/guest.script"
DRIVER_TIMEOUT=60 GUARD_SECS=2 run_driver session A
check "a boot loop of resets, none reporting, may: exit 6" "$RC" "6"
has "a boot loop of resets, none reporting, may: asked to shut down while it ran" "$(events)" "virsh resume|virsh shutdown|"
has "a boot loop of resets, none reporting, may: said" "$OUT" "no boot after that reported its guard engaged within 0h 00m 02s"

# Off before a boot after a reset reported: the same verdict.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 4
printf '3 reset %s\n3 silence\n' "$BOOT_B" >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=300 run_driver session A
check "a reset, then off before a new boot reported, may: exit 6" "$RC" "6"
has "a reset, then off before a new boot reported, may: said" "$OUT" "the recovery OS was reset, and powered off before a boot after that reported its guard engaged"

# A new boot with no reset (kexec): it must begin with its line 1, engaged.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 8
printf '3 boot %s\n' "$BOOT_B" >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=300 run_driver session A
check "a new boot without a reset, engaged: exit 0" "$RC" "0"
has "a new boot without a reset, engaged: said" "$OUT" "the recovery OS booted again (boot $BOOT_B), and its guard is engaged (2 boots so far)"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 60
printf '3 boot %s 2\n' "$BOOT_B" >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=300 run_driver session A
check "a new boot without a reset, its line 1 lost, may: exit 6" "$RC" "6"
has "a new boot without a reset, its line 1 lost, may: said" "$OUT" "boot $BOOT_B: its first report was not seen (this is its line 2)"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 60
printf '3 boot %s\n3 lift\n' "$BOOT_B" >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=300 run_driver session A
check "a new boot without a reset, lifted from its start, may: exit 6" "$RC" "6"
has "a new boot without a reset, lifted from its start, may: said" "$OUT" "boot $BOOT_B began without the guard engaged"

# Heartbeats name the masks by their digest; a full line again in the same
# state is a reporter that started again -- said, not a failure.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
{ line "$ENG4"; line "$ENG4C" "$BOOT_A" 2; line "$ENG4" "$BOOT_A" 3; } >"$S/guard_reply"
run_driver session A
check "heartbeats by digest, a reporter that started again: exit 0" "$RC" "0"
has "heartbeats by digest, a reporter that started again: said" "$OUT" "the guard's reporter in the recovery OS started again (boot $BOOT_A); the guard does not depend on it"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
{ line "$ENG4"; line "das-vm-guard engaged 4 masks sha256:0000000000000000" "$BOOT_A" 2; } >"$S/guard_reply"
run_driver session A
check "a heartbeat with another digest, may: exit 6" "$RC" "6"
has "a heartbeat with another digest, may: said" "$OUT" "a report line that is no report: 'das-vm-guard engaged 4 masks sha256:0000000000000000 seq 2"
# The same on a host so loaded that every look takes 4 s (bd 4haj): a guest
# that powers off when asked is off at the first look after the request, so
# the grace -- whole seconds -- never decides which exit this is.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
{ line "$ENG4"; line "das-vm-guard engaged 4 masks sha256:0000000000000000" "$BOOT_A" 2; } >"$S/guard_reply"
echo 4 >"$S/domstate_takes"
run_driver session A
check "a heartbeat with another digest, on a loaded host: exit 6" "$RC" "6"
has "a heartbeat with another digest, on a loaded host: off when asked" "$OUT" "the recovery OS shut down on request"
# Lines of a boot that never arrived: noted, never a failure.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
{ line "$ENG4"; line "$ENG4C" "$BOOT_A" 4; } >"$S/guard_reply"
run_driver session A
check "lines of a boot that never arrived: a warning (exit 5)" "$RC" "5"
has "lines of a boot that never arrived: said" "$OUT" "Warnings      the session guard's report: 2 lines of boot $BOOT_A never arrived (its 2 to 3): a NOT engaged one among them would not have been seen"

echo "--- N5: virtlogd's rotation of the report is followed, never a failure"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 8
echo "3 rotate" >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=300 run_driver session A
check "the report rotated: exit 0" "$RC" "0"
lacks "the report rotated: nothing lost" "$OUT" "Warnings"
has "the report rotated: every line judged" "$OUT" "Guard         engaged -- $ENG4 (1 boot; lifted 0 times)"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 8
printf '3 rotate\n3 rotate\n4 rotate-split\n' >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=300 run_driver session A
check "rotated twice between two looks, then a line cut by a rotation: exit 0" "$RC" "0"
lacks "rotated twice between two looks, then a line cut by a rotation: nothing lost, nothing odd" "$OUT" "Warnings"
# A NOT engaged line written just before the rotation, unread: found in .0.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 60
printf '3 notengaged\n3 rotate\n' >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=300 run_driver session A
check "a NOT engaged line in the unread end of the rotated file, may: exit 6" "$RC" "6"
has "a NOT engaged line in the unread end of the rotated file, may: said" "$OUT" "the recovery OS reports it NOT engaged: btrbk.timer is not masked (loaded);"

echo "--- neither a host suspend nor a paused domain is the guest's silence"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 100
printf '0 silence\n12 talk\n' >"$S/guest.script"
GUARD_SECS=5 CLOCK_GAP=4 STOP_SECS=8 run_stopped session A
# The gap is a warning (exit 5), never a failure: this script cannot tell a
# host suspend from its own stop, and in the second the guest ran unwatched.
check "stopped 8 s while the first report is due within 5 s: a warning, not a failure (exit 5)" "$RC" "5"
matches "stopped 8 s while the first report is due within 5 s: the gap in the summary" "$OUT" "Warnings      0h 00m 0[89]s passed in 1 gap between two looks at the recovery OS, and the guard's deadlines and its silence did not count it"
has "stopped 8 s while the first report is due within 5 s: the gap said" "$OUT" "passed between two looks at the recovery OS (a host suspend, or this script was stopped): the guard's deadlines and its silence do not count that time"
lacks "stopped 8 s while the first report is due within 5 s: no failure" "$OUT" "did not confirm"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
{
    for ((i = 0; i < 3; i++)); do echo running; done
    for ((i = 0; i < 60; i++)); do echo paused; done
    for ((i = 0; i < 3; i++)); do echo running; done
    echo "shut off"
} >"$S/states.running"
DRIVER_TIMEOUT=40 GUARD_SECS=2 run_driver session A
check "paused for longer than the deadline, nothing reported meanwhile: exit 0" "$RC" "0"
lacks "paused for longer than the deadline: no silence counted" "$OUT" "SILENT"
has "paused for longer than the deadline: it was paused" "$OUT" "domain state: running -> paused"

echo "--- N1: a managed-save image refuses the session; the start is always afresh"
fixture
echo yes >"$S/managed_save"
run_driver session A
check "managed save: refused" "$RC" "1"
has "managed save: says what it is" "$OUT" "has a managed-save image: the saved memory of a recovery OS that was RUNNING when it was saved"
has "managed save: never discarded by the script" "$OUT" "This script never discards it: the decision is yours"
lacks "managed save: not discarded" "$(file "$S/virsh.calls")" "managedsave-remove"
check "managed save: nothing locked" "$(file "$S/flock.calls")" ""
lacks "managed save: never started" "$(events)" "virsh start"
for v in unknown none; do
    fixture
    echo "$v" >"$S/managed_save"
    run_driver session A
    check "managed save $v: refused" "$RC" "1"
    has "managed save $v: says it cannot tell" "$OUT" "cannot tell whether recovery-os-updater-system-recovery-A-2tb has a managed-save image"
done
fixture
touch "$S/managed_save_at_attach"
run_driver session A
check "managed save appearing before the start: refused" "$RC" "1"
lacks "managed save appearing before the start: never started" "$(events)" "virsh start"
check "managed save appearing before the start: the disk given back" "$(file "$S/attached.xml")" ""
check "managed save appearing before the start: lock free" "$(lock_state)" "free"
fixture
run_driver session A
has "the start: paused and afresh (--force-boot), never from a saved image" "$(file "$S/virsh.calls")" "start --paused --force-boot recovery-os-updater-system-recovery-A-2tb"

echo "--- the destroy path: what it means, said (the operator's review requirement)"
for how in live_drops_guard start_error_but_started; do
    fixture
    write_state 3 "$(record_json system-recovery-A-2tb may)"
    touch "$S/$how"
    run_driver session A
    check "destroyed ($how): exit 1" "$RC" "1"
    has "destroyed ($how): destroyed while paused" "$(events)" "virsh start|virsh destroy|"
    has "destroyed ($how): nothing ran" "$OUT" "Nothing ran in recovery-os-updater-system-recovery-A-2tb: it was destroyed while still paused, before it ran a single instruction -- no firmware, no OS, no write to the disk."
    has "destroyed ($how): a retry is safe" "$OUT" "A retry is safe: run the session again."
    has "destroyed ($how): a repeat means a persistent cause to fix" "$OUT" "If it fails the same way again, the cause is persistent -- libvirt not applying the session guard's SMBIOS strings to the started domain, for one -- and needs a fix before any session can boot"
    lacks "destroyed ($how): the guard out of the definition" "$(file "$S/defined.xml")" "oemStrings"
    check "destroyed ($how): the template itself defined again" "$(file "$S/defined.xml")" "$(rendered A)"
    check "destroyed ($how): lock free" "$(lock_state)" "free"
    check "destroyed ($how): the reset watch ended by the driver" "$(watch_ended)" "1 started, 1 ended by the driver"
done

echo "--- N2: destroy reads the state itself, right before"
# Something else resumes the domain while the driver reads it: never
# destroyed; an OS without the guard, it is asked to shut down.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/live_drops_guard" "$S/resume_at_live_dumpxml"
runs_for 60
DRIVER_TIMEOUT=40 run_driver session A
check "resumed by another at the check, may: exit 6" "$RC" "6"
check "resumed by another at the check, may: never destroyed" "$(file "$S/forbidden")" ""
lacks "resumed by another at the check, may: no destroy" "$(file "$S/virsh.calls")" "destroy"
has "resumed by another at the check, may: said" "$OUT" "not destroying recovery-os-updater-system-recovery-A-2tb: it is running, not paused"
has "resumed by another at the check, may: asked to shut down" "$(events)" "virsh start|virsh shutdown|virsh detach"
# Interrupted while paused; by the time on_exit destroys, something else has
# resumed it: never destroyed, kept.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
printf 'paused\nrunning\n' >"$S/states.after_start"
touch "$S/dumpxml_live_sleep"
WAIT_FILE="$S/in_live_dumpxml" run_interrupted session A
check "interrupted while paused, resumed by another before the destroy: kept (exit 3)" "$RC" "3"
check "interrupted while paused, resumed by another before the destroy: never destroyed" "$(file "$S/forbidden")" ""
has "interrupted while paused, resumed by another before the destroy: said" "$OUT" "not destroying recovery-os-updater-system-recovery-A-2tb: it is running, not paused"
# Interrupted while paused, still paused: destroyed, and what that means said.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/dumpxml_live_sleep"
WAIT_FILE="$S/in_live_dumpxml" run_interrupted session A
check "interrupted while paused: exit 1" "$RC" "1"
has "interrupted while paused: destroyed" "$(events)" "virsh start|virsh destroy|"
has "interrupted while paused: a retry is safe" "$OUT" "A retry is safe: run the session again."

echo "--- N3: past the bound, the facts and the trade-off; destroy only as the operator's choice"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
for ((i = 0; i < 400; i++)); do echo running; done >"$S/states.running"
DRIVER_TIMEOUT=30 GRACE=3 RESEND=1 GUARD_SECS=1 run_driver session A
check "never goes, may: kept (exit 3)" "$RC" "3"
matches "never goes, may: the facts -- asked how often, over how long" "$OUT" "It was asked to shut down [2-9] times over 0h 00m 0[2-9]s \\(ACPI\\), and has not gone"
has "never goes, may: the operator's choice, which the script never makes" "$OUT" "Forcing it off is your choice to make, and this script never"
has "never goes, may: one side of the trade-off" "$OUT" "on one side, a recovery OS without a confirmed session guard, running beside the backups on $DISK_A"
has "never goes, may: the other side" "$OUT" "on the other, an update in it cut short"
lacks "never goes, may: no clock on it" "$OUT" "within a minute"
lacks "never goes, may: not called an update for a guard stop" "$OUT" "it may still be updating"
check "never goes, may: the reset watch ended by the driver" "$(watch_ended)" "1 started, 1 ended by the driver"
fixture
printf 'running\n' >"$S/states.running"
run_driver session A --timeout 1
has "--timeout, never goes: it may still be updating" "$OUT" "-- it may still be updating"
check "--timeout, never goes: the reset watch ended by the driver" "$(watch_ended)" "1 started, 1 ended by the driver"
# Not judged: status first, before any power-off.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
GUARD_SECS=300 run_interrupted session A
check "not judged: kept (exit 3)" "$RC" "3"
matches "not judged: status first, then the power-off" "$(tr '\n' ' ' <<<"$OUT")" "0\\. Judge the guard first: .*recovery-os-vm\\.sh status .* 1\\. Shut it down now"
# A resume that failed leaves it paused: never told to power it off from a
# console that runs nothing.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/resume_fail"
run_driver session A
check "paused after a failed resume: kept (exit 3)" "$RC" "3"
has "paused after a failed resume: resume it first" "$OUT" "virsh --connect qemu:///system resume recovery-os-updater-system-recovery-A-2tb"
lacks "paused after a failed resume: never systemctl poweroff in a paused guest" "$OUT" "systemctl poweroff"
has "paused after a failed resume: or destroy, as the operator's choice" "$OUT" "on one side, a paused recovery OS that may have run"

echo "--- lorz: the reset watch's virsh is waited for, and killed only past its time"
# Whether the reset watch's virsh (the first the stub recorded) still runs.
event_virsh_state() {
    local pid st
    pid=$(head -n 1 "$S/event.pids") || pid=""
    [[ -n "$pid" ]] || { echo "never started"; return; }
    [[ -d "/proc/$pid" ]] || { echo gone; return; }
    st=$(awk '/^State:/ {print $2}' "/proc/$pid/status" 2>/dev/null) || st=""
    case "$st" in
    Z) echo gone ;;
    "") if [[ -d "/proc/$pid" ]]; then echo "unreadable"; else echo gone; fi ;;
    *) echo "still runs ($st)" ;;
    esac
}
# How many of this fixture's stub virsh event processes run (not zombies):
# found by their command line, which names this fixture's own stub, so one
# that never got as far as writing its pid down is counted too.
virsh_events_left() {
    local p cmd st n=0 args=()
    for p in /proc/[0-9]*; do
        { mapfile -d '' -t args <"$p/cmdline"; } 2>/dev/null || continue
        cmd="${args[*]} "
        [[ "$cmd" == *"$T/bin/virsh "*" event "* ]] || continue
        { read -r st <"$p/stat"; } 2>/dev/null || continue
        st=${st##*) }
        [[ "${st%% *}" == Z ]] || n=$((n + 1))
    done
    echo "$n"
}
# Slow to end on the SIGTERM it was sent, as on a loaded host: waited for,
# so it ends on that signal -- killed at once, it could say nothing, and the
# driver went on before it had gone.
fixture
touch "$S/event_slow_end"
run_driver session A
check "a virsh slow to end: exit 0" "$RC" "0"
check "a virsh slow to end: the reset watch ended by the driver" "$(watch_ended)" "1 started, 1 ended by the driver"
check "a virsh slow to end: gone when the driver ended" "$(event_virsh_state)" "gone"
# The same where the session is kept (the guard and its files stay).
fixture
touch "$S/event_slow_end"
printf 'running\n' >"$S/states.running"
run_driver session A --timeout 1
check "a virsh slow to end, session kept: exit 3" "$RC" "3"
check "a virsh slow to end, session kept: the reset watch ended by the driver" "$(watch_ended)" "1 started, 1 ended by the driver"
check "a virsh slow to end, session kept: gone when the driver ended" "$(event_virsh_state)" "gone"
# Deaf to SIGTERM: killed past its time, and gone before the driver ends.
fixture
touch "$S/event_ignores_term"
run_driver session A
check "a virsh deaf to SIGTERM: exit 0" "$RC" "0"
check "a virsh deaf to SIGTERM: killed before the driver ended" "$(event_virsh_state)" "gone"
check "a virsh deaf to SIGTERM: killed, it said nothing" "$(watch_ended)" "1 started, 0 ended by the driver"
# The watch itself cannot end on its SIGTERM (stopped, and never let go):
# killed past its time, and the virsh -- which it never told -- ended by the
# driver's own SIGTERM, on which it says it ended.
fixture
for ((i = 0; i < 60; i++)); do echo running; done >"$S/states.running"
echo "shut off" >>"$S/states.running"
run_watch_hung session A
check "a watch that cannot end: found, and stopped" "${WATCH_PID:+found}" "found"
check "a watch that cannot end: exit 0" "$RC" "0"
check "a watch that cannot end: killed before the driver ended" "$(if [[ -n "$WATCH_PID" && -d "/proc/$WATCH_PID" ]]; then echo "still there"; else echo gone; fi)" "gone"
check "a watch that cannot end: its virsh ended by the driver" "$(watch_ended)" "1 started, 1 ended by the driver"
check "a watch that cannot end: its virsh gone when the driver ended" "$(event_virsh_state)" "gone"
# A SIGTERM to the driver the moment its virsh exists -- the start of the
# watch is no window in which that virsh can be lost: ended by the driver,
# and gone when it ends.
fixture
touch "$S/event_terms_driver"
run_driver session A
check "a SIGTERM as the virsh starts: the virsh ended by the driver" "$(watch_ended)" "1 started, 1 ended by the driver"
check "a SIGTERM as the virsh starts: gone when the driver ended" "$(event_virsh_state)" "gone"
check "a SIGTERM as the virsh starts: nothing forbidden" "$(file "$S/forbidden")" ""
# No stub can reach the one window left -- the virsh started, its pid not yet
# taken from $! -- so this test's copy of the driver signals itself there:
# the trap runs between those two commands, and on_exit must still find the
# virsh, end it, and leave nothing running.
fixture
sed -i '/^    RESET_VIRSH_PID=\$!$/i\    kill -TERM $$' "$DRIVER"
check "a SIGTERM before the virsh's pid is taken: injected, once" "$(grep -c '^    kill -TERM \$\$$' "$DRIVER")" "1"
run_driver session A
# Ended so soon, it may not have become virsh yet, nor said it started: what
# counts is that none of this fixture's runs on.
check "a SIGTERM before the virsh's pid is taken: no virsh event left running" "$(virsh_events_left)" "0"
check "a SIGTERM before the virsh's pid is taken: nothing forbidden" "$(file "$S/forbidden")" ""
# The same while the virsh is still forked but not yet virsh (held there a
# second, in this copy only): its command line is still the driver's, so it
# is known to run by being the driver's child, not by its name -- or it would
# be waited for, and become a virsh no one ends.
fixture
# shellcheck disable=SC2016 # lines of the driver, matched and inserted as written
sed -i -e '/^    RESET_VIRSH_PID=\$!$/i\    kill -TERM $$' \
    -e '/^        exec virsh --connect "\$LIBVIRT_URI" event /i\        sleep 1' "$DRIVER"
check "a SIGTERM before the virsh has become virsh: injected, once each" \
    "$(grep -c '^    kill -TERM \$\$$' "$DRIVER") $(grep -c '^        sleep 1$' "$DRIVER")" "1 1"
DRIVER_TIMEOUT=20 run_driver session A
check "a SIGTERM before the virsh has become virsh: the driver ended (not timed out)" "$([[ "$RC" != 124 ]] && echo ended)" "ended"
sleep 1.5
check "a SIGTERM before the virsh has become virsh: no virsh event left running" "$(virsh_events_left)" "0"

echo "--- N4: status counts silence (it cannot see resets); information only"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
GUARD_SECS=300 run_interrupted session A
check "N4: the session is kept, engaged (exit 3)" "$RC" "3"
calls_before=$(grep -c . "$S/virsh.calls")
GUARD_SECS=300 run_driver status
check "status, a report written just now: exit 0" "$RC" "0"
has "status, a report written just now: its age" "$OUT" "engaged (1 boot; lifted 0 times); its last report 0h 00m 0"
touch "$S/guest.silent"   # the guest's reporter stops
touch -d '-20 minutes' "$STATE/system-recovery-A-2tb.guard"
GUARD_SECS=300 run_driver status
check "status, a report silent past the deadline, may: exit 6" "$RC" "6"
has "status, a report silent past the deadline: said" "$OUT" "NOT confirmed: silent for 0h 20m"
has "status, a report silent past the deadline: both causes" "$OUT" "the reporter stopped, or a boot came without the guard (status cannot see a reset made after the session's driver ended"
printf 'paused\n' >"$S/states"
GUARD_SECS=300 run_driver status
check "status, silent but paused: not counted (exit 0)" "$RC" "0"
lacks "status never stops anything" "$(tail -n +"$((calls_before + 1))" "$S/virsh.calls")" "shutdown"
lacks "status never destroys anything" "$(tail -n +"$((calls_before + 1))" "$S/virsh.calls")" "destroy"
fixture
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
GUARD_SECS=300 run_interrupted session A
touch "$S/guest.silent"   # the guest's reporter stops
touch -d '-20 minutes' "$STATE/system-recovery-A-2tb.guard"
GUARD_SECS=300 run_driver status
check "status, a report silent past the deadline, no record: exit 5" "$RC" "5"

echo "--- the last look: what reached the report just before an interrupt is judged"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
# shellcheck disable=SC2016 # expanded by run_interrupted's eval, at the signal
POLL=3 BEFORE_SIG='line "das-vm-guard NOT engaged: btrbk.timer is not masked (loaded);" "$BOOT_A" 2 >>"$STATE/system-recovery-A-2tb.guard"' run_interrupted session A
check "a NOT engaged line just before the interrupt: kept (exit 3)" "$RC" "3"
has "a NOT engaged line just before the interrupt: said" "$OUT" "THE RECOVERY OS IS RUNNING WITHOUT A CONFIRMED SESSION GUARD (the recovery OS reports it NOT engaged: btrbk.timer is not masked (loaded);"

echo "--- smaller ones"
fixture
touch "$S/guard_silent"
printf 'shut off\n' >"$S/states.running"
POLL=2 GUARD_SECS=300 run_interrupted session A
check "interrupted as it powers off, no report, no record: exit 5" "$RC" "5"
fixture
rm "${S:?}/defined"
run_driver status
check "status, the domain not defined: exit 0" "$RC" "0"
has "status, the domain not defined: no guard" "$OUT" "  Session guard   none (recovery-os-updater-system-recovery-A-2tb is not defined:"
touch "$S/list_fail"
run_driver status
check "status, the domain cannot be read: exit 6" "$RC" "6"
has "status, the domain cannot be read: unknown" "$OUT" "  Session guard   unknown"

echo "--- round 4: a reset the watch read late is still a reset (I-1)"
# The driver and its reset watch stopped -- as a Ctrl-Z to the session's
# terminal stops them; not the stub's virsh event, whose stopped bash would
# hang in its wait (a stub artifact) -- once the driver waits for the guest.
# libvirt's reboot event is emitted into the stopped watch's pipe, then
# DURING_STOP runs. The watch is let go first and given 3 s to record the
# reset (WATCH_FIRST, the default), then the driver -- or both at once
# (WATCH_FIRST=no). The driver then runs to its end.
run_watch_stopped() {
    local i dpid epid wpid
    RC=0
    set -m
    driver_env bash "$DRIVER" "$@" >"$T/driver.out" 2>&1 &
    dpid=$!
    set +m
    for ((i = 0; i < 200; i++)); do
        grep -q 'waiting for the recovery OS to be shut down in its VM' "$T/driver.out" && break
        sleep 0.05
    done
    sleep 0.3
    epid=$(head -n 1 "$S/event.pids")
    if ! wpid=$(reset_watch_of "$epid" "$dpid"); then
        echo "(the reset watch was not found: no child of the driver $dpid reads virsh event $epid)" >>"$T/driver.out"
        wpid=$dpid
    fi
    kill -STOP "$dpid" "$wpid"
    echo reset >>"$S/reboots.pending"
    sleep 0.3
    if [[ -n "${DURING_STOP:-}" ]]; then eval "$DURING_STOP"; fi
    if [[ "${WATCH_FIRST:-yes}" == yes ]]; then
        kill -CONT "$wpid"
        for ((i = 0; i < 60; i++)); do
            grep -q '^reset ' "$STATE"/*.resets 2>/dev/null && break
            sleep 0.05
        done
    fi
    kill -CONT "$wpid" "$dpid"
    for ((i = 0; i < 1200; i++)); do
        kill -0 "$dpid" 2>/dev/null || break
        sleep 0.05
    done
    if kill -0 "$dpid" 2>/dev/null; then
        kill -KILL "$dpid" 2>/dev/null || :
        echo "(the driver did not end within 60s)" >>"$T/driver.out"
    fi
    wait "$dpid" || RC=$?
    OUT="$(cat "$T/driver.out")"
}
# The guest's next boot (boot B) from the next look on: its line 1, unless silent.
# shellcheck disable=SC2016 # expanded by run_watch_stopped's eval
NEXT_BOOT_B='echo "$BOOT_B" >"$S/guest.boot"; echo 0 >"$S/guest.seq"; echo engaged >"$S/guest.mode"; : >"$S/guest.last"'

fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 100
DURING_STOP=$NEXT_BOOT_B GUARD_SECS=2 run_watch_stopped session A
check "watch stopped across a reset, then the new boot engaged: exit 0" "$RC" "0"
check "watch stopped across a reset, then the new boot engaged: the reset recorded whole" "$(grep -c '^reset ' "$S/resets.at_detach")" "1"
lacks "watch stopped across a reset, then the new boot engaged: no half of it filed apart" "$(file "$S/resets.at_detach")" "said"
has "watch stopped across a reset, then the new boot engaged: proof asked" "$OUT" "the recovery OS was reset (a reboot inside it, or virsh reset): a boot after that must report its guard engaged"
has "watch stopped across a reset, then the new boot engaged: proof given" "$OUT" "the boot after the reset reports its guard engaged (boot $BOOT_B)"
has "watch stopped across a reset, then the new boot engaged: in the summary" "$OUT" "Guard         engaged -- $ENG4 (2 boots; lifted 0 times; 1 reset)"

fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 100
DURING_STOP="$NEXT_BOOT_B; touch \"\$S/guest.silent\"" GUARD_SECS=2 run_watch_stopped session A
check "watch stopped across a reset, then silence, may: shut down (exit 6)" "$RC" "6"
has "watch stopped across a reset, then silence, may: said" "$OUT" "the session guard did not confirm: the recovery OS was reset, and no boot after that reported its guard engaged within 0h 00m 02s"
has "watch stopped across a reset, then silence, may: asked to shut down" "$(events)" "virsh shutdown"
lacks "watch stopped across a reset, then silence, may: no boot to explain (bd cc8h)" "$OUT" "came before the place this reset was recorded at"
check "watch stopped across a reset, then silence, may: never destroyed" "$(file "$S/forbidden")" ""

# The new boot's line 1 written while the watch was stopped: the reset is
# recorded where the report stood when the watch read it -- after that line
# -- so the line cannot answer it, and a proof is still asked for. The
# cautious side: a boot is never let off for want of knowing when the reset
# was.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 100
# shellcheck disable=SC2016 # expanded by run_watch_stopped's eval
DURING_STOP="$NEXT_BOOT_B"'; line "$ENG4" "$BOOT_B" 1 >>"$(cat "$S/guard_port")"; echo 1 >"$S/guest.seq"; echo engaged >"$S/guest.last"' \
    WATCH_FIRST=no GUARD_SECS=2 run_watch_stopped session A
check "watch stopped, the new boot's line 1 before the watch read the reset, may: proof still asked (exit 6)" "$RC" "6"
has "watch stopped, the new boot's line 1 before the watch read the reset: the reset recorded" "$OUT" "the recovery OS was reset (a reboot inside it, or virsh reset)"
has "watch stopped, the new boot's line 1 before the watch read the reset: said" "$OUT" "no boot after that reported its guard engaged within 0h 00m 02s"
# ... and the log above it shows that boot engaged: the failure says why
# that line does not answer the reset (bd cc8h).
has "watch stopped, the new boot's line 1 before the watch read the reset: the boot shown engaged" "$OUT" "the recovery OS booted again (boot $BOOT_B), and its guard is engaged"
has "watch stopped, the new boot's line 1 before the watch read the reset: why it does not count" "$OUT" "no boot after that reported its guard engaged within 0h 00m 02s (boot $BOOT_B reported engaged, but its first line came before the place this reset was recorded at: a reset read late -- the reset watch stopped or starved -- is recorded where the report stood when it was read, so that line cannot be shown to come after the reset)"

# Output of the event stream not recognised, that names a reboot: a reset.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 60
touch "$S/event_garbled"
printf '3 reset %s\n3 silence\n' "$BOOT_B" >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=1 run_driver session A
check "event output not recognised, naming a reboot, then silence, may: a reset (exit 6)" "$RC" "6"
has "event output not recognised, naming a reboot: kept, said" "$(file "$S/resets.at_detach")" "said event 'reboot' for domain: 'recovery-os-updater-system-recovery-A-2tb'"
has "event output not recognised, naming a reboot: proof asked" "$OUT" "the session guard did not confirm: the recovery OS was reset, and no boot after that reported its guard engaged"

echo "--- round 4: a reset the session saw is honoured at its end, by status and by session-end (I-2)"
for sig in INT HUP; do
    fixture
    write_state 3 "$(record_json system-recovery-A-2tb may)"
    for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
    printf '3 reset %s\n3 silence\n' "$BOOT_B" >"$S/guest.script"
    # shellcheck disable=SC2016 # expanded by run_interrupted's eval
    SIG=$sig BEFORE_SIG='for ((k = 0; k < 200; k++)); do grep -q "was reset" "$T/driver.out" && break; sleep 0.05; done' GUARD_SECS=300 run_interrupted session A
    check "SIG$sig after a reset, the boot after it silent: kept (exit 3)" "$RC" "3"
    has "SIG$sig after a reset, the boot after it silent: not judged, said" "$OUT" "THE BOOT AFTER THE RESET HAS NOT BEEN JUDGED: the recovery OS was reset, and no boot after that has reported its guard engaged yet"
    lacks "SIG$sig after a reset, the boot after it silent: never called engaged" "$OUT" "the session guard is engaged (das-vm-guard"
    lacks "SIG$sig after a reset, the boot after it silent: never told to let the update finish" "$OUT" "Let the update finish, then power the recovery OS off from inside it."
    has "SIG$sig after a reset, the boot after it silent: status first" "$OUT" "0. Judge the guard first:"
    GUARD_SECS=300 run_driver status
    check "SIG$sig, status within the deadline after the reset: pending (exit 0)" "$RC" "0"
    has "SIG$sig, status within the deadline after the reset: said" "$OUT" "  Session guard   in the definition; pending: the recovery OS was reset 0h 00m"
    lacks "SIG$sig, status within the deadline after the reset: never engaged" "$OUT" "in the definition; engaged"
    # The reset 20 minutes ago (as the watch recorded it): past the deadline.
    sed -i -E "s/^(reset [0-9-]+ [0-9]+) [0-9]+$/\\1 $(($(date +%s) - 1200))/" "$STATE/system-recovery-A-2tb.resets"
    GUARD_SECS=300 run_driver status
    check "SIG$sig, status past the deadline after the reset, may: exit 6" "$RC" "6"
    has "SIG$sig, status past the deadline after the reset: said" "$OUT" "NOT confirmed: the recovery OS was reset 0h 20m"
    printf 'paused\n' >"$S/states"
    GUARD_SECS=300 run_driver status
    check "SIG$sig, status after the reset, paused: pending (exit 0)" "$RC" "0"
    has "SIG$sig, status after the reset, paused: time paused does not count" "$OUT" "it is paused, and time paused does not count"
    printf 'shut off\n' >"$S/states"
    GUARD_SECS=300 run_driver session-end A
    check "SIG$sig, session-end after a reset no boot answered, may: exit 6" "$RC" "6"
    has "SIG$sig, session-end after a reset no boot answered: said" "$OUT" "session guard: NOT confirmed: the recovery OS was reset, and was shut off before a boot after that reported its guard engaged"
    check "SIG$sig, session-end after a reset no boot answered: the resets taken away with the guard" "$(ls "$STATE"/*.resets 2>/dev/null)" ""
done
# The same on a "no" record: 5.
fixture
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
printf '3 reset %s\n3 silence\n' "$BOOT_B" >"$S/guest.script"
# shellcheck disable=SC2016 # expanded by run_interrupted's eval
BEFORE_SIG='for ((k = 0; k < 200; k++)); do grep -q "was reset" "$T/driver.out" && break; sleep 0.05; done' GUARD_SECS=300 run_interrupted session A
printf 'shut off\n' >"$S/states"
GUARD_SECS=300 run_driver session-end A
check "session-end after a reset no boot answered, no record: exit 5" "$RC" "5"
# Answered: a boot after the reset reported engaged -- engaged, exit 0.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
printf '3 reset %s\n' "$BOOT_B" >"$S/guest.script"
# shellcheck disable=SC2016 # expanded by run_interrupted's eval
BEFORE_SIG='for ((k = 0; k < 200; k++)); do grep -q "the boot after the reset reports" "$T/driver.out" && break; sleep 0.05; done' GUARD_SECS=300 run_interrupted session A
check "interrupted after a reset the new boot answered: kept (exit 3)" "$RC" "3"
has "interrupted after a reset the new boot answered: engaged" "$OUT" "the session guard is engaged (das-vm-guard"
GUARD_SECS=300 run_driver status
check "status after a reset the new boot answered: exit 0" "$RC" "0"
has "status after a reset the new boot answered: said" "$OUT" "engaged (2 boots; lifted 0 times); each of its 1 reset answered by a boot reporting engaged"
printf 'shut off\n' >"$S/states"
GUARD_SECS=300 run_driver session-end A
check "session-end after a reset the new boot answered: exit 0" "$RC" "0"

# The deadline after a reset passed by the last look, at an interrupt: NOT
# confirmed, as a look while it ran would have found -- said, never acted on.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
printf '1 reset %s\n1 silence\n' "$BOOT_B" >"$S/guest.script"
# shellcheck disable=SC2016 # expanded by run_interrupted's eval
POLL=4 BEFORE_SIG='for ((k = 0; k < 200; k++)); do grep -q "was reset" "$T/driver.out" && break; sleep 0.05; done; sleep 2' GUARD_SECS=1 run_interrupted session A
check "interrupted after the deadline of a reset passed: kept (exit 3)" "$RC" "3"
has "interrupted after the deadline of a reset passed: NOT confirmed, said" "$OUT" "THE RECOVERY OS IS RUNNING WITHOUT A CONFIRMED SESSION GUARD (the recovery OS was reset, and no boot after that reported its guard engaged within 0h 00m 01s"
lacks "interrupted after the deadline of a reset passed: never asked to shut down by the last look" "$(events)" "virsh shutdown"
# A line of the watch's record that cannot be parsed is still a reset.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 60
printf '3 badreset\n3 silence\n' >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=1 run_driver session A
check "a reset line that cannot be parsed, then silence, may: a reset (exit 6)" "$RC" "6"
has "a reset line that cannot be parsed: said" "$OUT" "no boot after that reported its guard engaged within 0h 00m 01s"
# session-end of a saved report whose second boot's line 1 lies before the
# place the reset was recorded at (a reset read late): the boot is not let
# off, and the text says why its engaged line does not answer it (bd cc8h).
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent"
for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
GUARD_SECS=300 run_interrupted session A
{ line "$ENG4"; line "$ENG4" "$BOOT_B"; } >"$STATE/system-recovery-A-2tb.guard" 2>/dev/null || :
printf 'reset %s %s %s\n' "$(stat -c %i "$STATE/system-recovery-A-2tb.guard")" "$(stat -c %s "$STATE/system-recovery-A-2tb.guard")" "$(date +%s)" >>"$STATE/system-recovery-A-2tb.resets"
printf 'shut off\n' >"$S/states"
GUARD_SECS=300 run_driver session-end A
check "session-end, a reset recorded after the new boot's line 1, may: exit 6" "$RC" "6"
has "session-end, a reset recorded after the new boot's line 1: why that boot does not count" "$OUT" "session guard: NOT confirmed: the recovery OS was reset, and was shut off before a boot after that reported its guard engaged (boot $BOOT_B reported engaged, but its first line came before the place this reset was recorded at"

echo "--- round 4: a line left unfinished at power-off (M-1)"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
{ line "$ENG4"; printf 'das-vm-guard NOT engaged: btrbk.timer is not masked (loaded); seq 2 boot %s' "$BOOT_A"; } >"$S/guard_reply"
runs_for 3
GUARD_SECS=300 run_driver session A
check "off in the middle of a NOT engaged line, may: exit 6" "$RC" "6"
has "off in the middle of a NOT engaged line: said" "$OUT" "the recovery OS powered off in the middle of a line that reports it NOT engaged: 'das-vm-guard NOT engaged: btrbk.timer is not masked (loaded); seq 2 boot"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
{ line "$ENG4"; printf 'das-vm-guard N'; } >"$S/guard_reply"
runs_for 3
GUARD_SECS=300 run_driver session A
check "off in the middle of a line only a NOT engaged one begins so, may: exit 6" "$RC" "6"
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
{ line "$ENG4"; printf 'das-vm-guard engaged 4 ma'; } >"$S/guard_reply"
runs_for 3
GUARD_SECS=300 run_driver session A
check "off in the middle of another line: a warning (exit 5)" "$RC" "5"
has "off in the middle of another line: in the summary" "$OUT" "Warnings      the session guard's report: the recovery OS powered off in the middle of a line, never finished: 'das-vm-guard engaged 4 ma'"
# session-end judges a saved report the same way.
for part in "das-vm-guard NOT engaged: btrbk.timer is not mas" "das-vm-guard engaged 4 ma"; do
    fixture
    write_state 3 "$(record_json system-recovery-A-2tb may)"
    for ((i = 0; i < 4000; i++)); do echo running; done >"$S/states.running"
    GUARD_SECS=300 run_interrupted session A
    touch "$S/guest.silent"
    printf '%s' "$part" >>"$STATE/system-recovery-A-2tb.guard"
    printf 'shut off\n' >"$S/states"
    GUARD_SECS=300 run_driver session-end A
    if [[ "$part" == *NOT* ]]; then
        check "session-end, shut off in the middle of a NOT engaged line, may: exit 6" "$RC" "6"
        has "session-end, shut off in the middle of a NOT engaged line: said" "$OUT" "NOT engaged: the recovery OS was shut off in the middle of a line that reports it NOT engaged"
    else
        check "session-end, shut off in the middle of another line: exit 5" "$RC" "5"
        has "session-end, shut off in the middle of another line: said" "$OUT" "it was shut off in the middle of a line, never finished: 'das-vm-guard engaged 4 ma'"
    fi
done

echo "--- round 4: the destroy reads the vCPUs' time with the state (M-2, ir5c)"
# Resumed and paused again by something else before the check: paused, but
# its vCPUs ran -- never destroyed.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/live_drops_guard" "$S/vcpu_ran"
run_driver session A
check "paused, its vCPUs ran (resumed and paused by another), may: kept (exit 3)" "$RC" "3"
check "paused, its vCPUs ran: never destroyed" "$(file "$S/forbidden")" ""
lacks "paused, its vCPUs ran: no destroy" "$(file "$S/virsh.calls")" "destroy"
has "paused, its vCPUs ran: said" "$OUT" "not destroying recovery-os-updater-system-recovery-A-2tb: it is paused, but its vCPUs have run (1 of 4 with CPU time)"
lacks "paused, its vCPUs ran: never said it ran nothing" "$OUT" "it has not run a single instruction"
has "paused, its vCPUs ran: may have run" "$OUT" "It is paused, and its vCPUs have run: something other than this script resumed it: it may have run"
has "paused, its vCPUs ran: the read made once, with the state" "$(file "$S/virsh.calls")" "domstats --state --vcpu recovery-os-updater-system-recovery-A-2tb"
# Interrupted while paused, its vCPUs ran meanwhile: never destroyed.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/dumpxml_live_sleep" "$S/vcpu_ran"
WAIT_FILE="$S/in_live_dumpxml" run_interrupted session A
check "interrupted while paused, its vCPUs ran: kept (exit 3)" "$RC" "3"
check "interrupted while paused, its vCPUs ran: never destroyed" "$(file "$S/forbidden")" ""
# The read fails, or gives no vCPU time -- or four time lines that are not
# four vCPUs' (an id twice, a key under an id that is no vCPU time; bd cc8h):
# nothing is destroyed.
for how in domstats_fail domstats_no_vcpu domstats_dup_vcpu domstats_sub_vcpu; do
    fixture
    write_state 3 "$(record_json system-recovery-A-2tb may)"
    touch "$S/live_drops_guard" "$S/$how"
    run_driver session A
    check "guard missing, $how: kept (exit 3)" "$RC" "3"
    lacks "guard missing, $how: no destroy" "$(events)" "virsh destroy"
    has "guard missing, $how: said" "$OUT" "not destroying recovery-os-updater-system-recovery-A-2tb: whether it ever ran cannot be read"
    lacks "guard missing, $how: never resumed" "$(events)" "virsh resume"
done

echo "--- round 4: what three mutants of round 3 showed untested (M-3)"
# The domain's state cannot be read once it runs: the guard's clock counts on
# (it fails closed), never stopped as if paused.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
touch "$S/guard_silent" "$S/domstate_fail_after_resume"
DRIVER_TIMEOUT=20 GUARD_SECS=1 run_driver session A
check "state unreadable after the resume, no report, may: kept (exit 3)" "$RC" "3"
has "state unreadable after the resume, no report: the clock counted on" "$OUT" "the session guard did not confirm: no report from the recovery OS within 0h 00m 01s of its start"
has "state unreadable after the resume, no report: asked to shut down" "$(events)" "virsh shutdown"
check "state unreadable after the resume, no report: never destroyed" "$(file "$S/forbidden")" ""
# The file being read is gone (virtlogd past max_backups): the oldest file
# not read yet is read first -- a NOT engaged line there is seen.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 60
printf '3 rotate\n3 notengaged\n3 rotate\n3 drop\n' >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=300 run_driver session A
check "the file being read gone, a NOT engaged line in the oldest unread, may: exit 6" "$RC" "6"
has "the file being read gone: the loss said" "$OUT" "was gone before it could be read"
has "the file being read gone: the NOT engaged line seen" "$OUT" "the recovery OS reports it NOT engaged: btrbk.timer is not masked (loaded);"
# Two resets in one look, a new boot's line 1 between them: each reset is
# placed where it was, so the first is answered and the second is not.
fixture
write_state 3 "$(record_json system-recovery-A-2tb may)"
runs_for 60
printf '3 reset %s\n3 say\n3 reset %s\n3 silence\n' "$BOOT_B" "$BOOT_A" >"$S/guest.script"
DRIVER_TIMEOUT=40 GUARD_SECS=1 run_driver session A
check "two resets in one look, a boot between them, then silence, may: exit 6" "$RC" "6"
check "two resets in one look: both recorded" "$(grep -c '^reset ' "$S/resets.at_detach")" "2"
has "two resets in one look: the first answered" "$OUT" "the boot after the reset reports its guard engaged (boot $BOOT_B)"
has "two resets in one look: the second not" "$OUT" "no boot after that reported its guard engaged within 0h 00m 01s"

echo "--- the guard's scripts, run as the recovery OS runs them (stand-ins for mount, systemctl, findmnt, sleep)"
fixture
run_driver session A
G="$T/guest"
mkdir -p "$G/bin" "$G/usr/bin" "$G/usr/local/bin" "$G/usr/local/sbin" "$G/creds" "$G/run/das-vm-guard" \
    "$G/dev/virtio-ports" "$G/proc/sys/kernel/random"
# Where the recovery OS's paths land here: each under $G, as guestify puts them.
PORT="$G/dev/virtio-ports/org.dasbackup.guard"
KMSG="$G/dev/kmsg"
# The recovery OS's paths, here.
guestify() {
    local s=${1//\$\$/\$}
    printf '%s' "$s" | sed -E "s#(^|[ \"'=])(/dev/virtio-ports/org\.dasbackup\.guard|/proc/sys/kernel/random/boot_id|/run/das-vm-guard/report\.state|/run/das-vm-guard/btrbk|/run/das-vm-guard|/dev/kmsg|/usr/local/sbin/btrbk|/usr/local/bin/btrbk|/usr/sbin/btrbk|/usr/bin/btrbk|/usr/bin/mount|/sbin/btrbk|/bin/btrbk)#\1$G\2#g"
}
g="$(credential "$S/defined.at_start.xml" systemd.extra-unit.das-vm-guard.service)"
r="$(credential "$S/defined.at_start.xml" systemd.extra-unit.das-vm-guard-report.service)"
credential "$S/defined.at_start.xml" das-vm-guard.btrbk >"$G/creds/das-vm-guard.btrbk"
# One check for all of them: the suite's count must not depend on the driver.
n=0
notshell=""
while IFS= read -r l; do
    gs=$(sed -n "s|^ExecSt[a-z]*=-\{0,1\}\(/usr/bin/timeout [0-9]* \)\{0,1\}/usr/bin/sh -c '\(.*\)'$|\2|p" <<<"$l")
    [[ -n "$gs" ]] || continue
    n=$((n + 1))
    sh -n -c "${gs//\$\$/\$}" 2>/dev/null || notshell+="line $n: ${gs:0:60}; "
done <<<"$g"
check "guard unit: every line of shell is shell" "${notshell:-none}" "none"
check "guard unit: six lines of shell" "$n" "6"

install_line="$(guestify "$(sed -n "s|^ExecStart=/usr/bin/sh -c '\(install .*\)'$|\1|p" <<<"$g")")"
bind="$(guestify "$(sed -n "s|^ExecStart=/usr/bin/sh -c '\(for p in .*\)'$|\1|p" <<<"$g")")"
cat >"$G/usr/bin/mount" <<'STUB'
#!/bin/bash
printf '%s\n' "$*" >>"$GUEST/mount.calls"
rc=$(cat "$GUEST/mount.rc" 2>/dev/null || echo 0)
# A bind that works makes the path the source's own file, as a real one does:
# a hard link here -- the same inode, and the path still the path.
if ((rc == 0)); then ln -f "$2" "${!#}.bound" && mv -f "${!#}.bound" "${!#}"; fi
exit "$rc"
STUB
chmod +x "$G/usr/bin/mount"
# Never the real mount: the script runs only once it names none but the stand-in.
guest_bind() {
    if [[ -z "$bind" || "$bind" != *"$G/usr/bin/mount"* || "$bind" == *" /usr/bin/mount"* ]]; then
        echo "NOT RUN: the script names the real mount"
        return
    fi
    rm -f "${G:?}/mount.calls"
    env GUEST="$G" CREDENTIALS_DIRECTORY="$G/creds" sh -c "$install_line" >/dev/null 2>&1
    env GUEST="$G" sh -c "$bind" >/dev/null 2>&1
    echo "rc=$? $(tr '\n' '|' 2>/dev/null <"$G/mount.calls")"
}
: >"$G/usr/bin/btrbk"
check "guard unit, here: binds the refusing btrbk over the btrbk present" "$(guest_bind)" "rc=0 --bind $G/run/das-vm-guard/btrbk $G/usr/bin/btrbk|"
check "guard unit, here: the refusing btrbk installed, executable" "$(stat -c %a "$G/run/das-vm-guard/btrbk")" "755"
rm -f "${G:?}/usr/bin/btrbk"
: >"$G/usr/bin/btrbk"
: >"$G/usr/local/sbin/btrbk"
ln -sfn "$G/usr/bin/btrbk" "$G/usr/local/bin/btrbk"
check "guard unit, here: ...over each one present, once" "$(guest_bind)" "rc=0 --bind $G/run/das-vm-guard/btrbk $G/usr/bin/btrbk|--bind $G/run/das-vm-guard/btrbk $G/usr/local/sbin/btrbk|"
rm -f "${G:?}/usr/bin/btrbk" "${G:?}/usr/local/bin/btrbk" "${G:?}/usr/local/sbin/btrbk"
: >"$G/usr/bin/btrbk"
echo 32 >"$G/mount.rc"
check "guard unit, here: a bind that fails fails the guard" "$(guest_bind)" "rc=1 --bind $G/run/das-vm-guard/btrbk $G/usr/bin/btrbk|"
rm -f "${G:?}/mount.rc" "${G:?}/usr/bin/btrbk"
check "guard unit, here: no btrbk, nothing bound" "$(guest_bind)" "rc=0 "
rm -f "${G:?}/creds/das-vm-guard.btrbk"
: >"$G/usr/bin/btrbk"
check "guard unit, here: no refusing btrbk to bind, the guard fails" "$(rm -f "${G:?}/run/das-vm-guard/btrbk"; env GUEST="$G" CREDENTIALS_DIRECTORY="$G/creds" sh -c "$install_line" >/dev/null 2>&1; echo "rc=$?")" "rc=1"
rm -f "${G:?}/usr/bin/btrbk"
credential "$S/defined.at_start.xml" das-vm-guard.btrbk >"$G/creds/das-vm-guard.btrbk"

# The refusing btrbk itself: says so on the kernel log, exits nonzero.
refuser="$(guestify "$(credential "$S/defined.at_start.xml" das-vm-guard.btrbk)")"
: >"$KMSG"
check "the refusing btrbk: exits nonzero" "$(sh -c "$refuser" btrbk run --progress >/dev/null 2>&1; echo $?)" "1"
has "the refusing btrbk: logs the attempt on the kernel log" "$(file "$KMSG")" "das-vm-guard: refused: btrbk run --progress"
has "the refusing btrbk: tells whoever ran it" "$(sh -c "$refuser" btrbk run 2>&1 >/dev/null || :)" "das-vm-guard: btrbk cannot run in this VM session"
# A caller who cannot write the kernel log (any non-root user, in the real VM)
# is told the refusal and nothing else -- not the failed redirect's own error
# (bd DAS-Backup-Manager-uo39). A path in a missing directory fails for root
# too, so this holds however the suite is run.
unwritable="${refuser//"$KMSG"/"$G/no-such-dir/kmsg"}"
check "the refusing btrbk: an unwritable kernel log is not the caller's error" "$(sh -c "$unwritable" btrbk run 2>&1 >/dev/null || :)" "das-vm-guard: btrbk cannot run in this VM session -- lift the guard first: systemctl stop das-vm-guard"
check "the refusing btrbk: ...and still refuses" "$(sh -c "$unwritable" btrbk run >/dev/null 2>&1; echo $?)" "1"

script="$(guestify "$(sed -n "s|^ExecStart=/usr/bin/sh -c '\(.*\)'$|\1|p" <<<"$r")")"
check "reporter: its script is shell" "$(sh -n -c "$script" 2>&1 && echo ok)" "ok"
# Properties from files where one is given, else a guard that holds.
cat >"$G/bin/systemctl" <<'STUB'
#!/bin/bash
[[ ! -f "$GUEST/systemctl.fail" ]] || exit 1
prop=$3 unit=${!#}
[[ ! -f "$GUEST/systemctl.fail.$prop" ]] || exit 1
if [[ -f "$GUEST/$prop.$unit" ]]; then cat "$GUEST/$prop.$unit"; exit 0; fi
case "$prop" in
    ActiveState) echo active ;;
    LoadState) echo bad-setting ;;
    FragmentPath) echo "/run/systemd/generator.early/$unit" ;;
    DropInPaths) echo "/etc/systemd/system/$unit.d/override.conf /run/systemd/generator.early/$unit.d/zzzzzzzz-das-vm-guard.conf" ;;
esac
STUB
# Every mount point, one a line (findmnt -rn -o TARGET): those in $GUEST/mounts.
cat >"$G/bin/findmnt" <<'STUB'
#!/bin/bash
[[ "$*" == "-rn -o TARGET" ]] || { echo "stub findmnt: unexpected $*" >&2; exit 99; }
[[ ! -f "$GUEST/findmnt.fail" ]] || exit 1
echo /
cat "$GUEST/mounts" 2>/dev/null || :
STUB
# readlink, failing when told to.
cat >"$G/bin/readlink" <<'STUB'
#!/bin/bash
[[ ! -f "$GUEST/readlink.fail" ]] || exit 1
exec /usr/bin/readlink "$@"
STUB
# 1 s (the wait for the port): nothing. Longer (a heartbeat, a retry): end
# the reporter after this round -- or, while $GUEST/more counts down, let it
# go round again.
cat >"$G/bin/sleep" <<'STUB'
#!/bin/sh
echo "$1" >>"$GUEST/sleeps"
[ "$1" = 1 ] && exit 0
if [ -f "$GUEST/more" ] && [ "$(cat "$GUEST/more")" -gt 0 ]; then
    echo $(($(cat "$GUEST/more") - 1)) >"$GUEST/more"
    exit 0
fi
kill -TERM "$PPID"
STUB
chmod +x "$G/bin/systemctl" "$G/bin/findmnt" "$G/bin/readlink" "$G/bin/sleep"
echo "$BOOT_A" >"$G/proc/sys/kernel/random/boot_id"
# The refusing btrbk as the guard installs it, and a bind of it over $1.
install -D -m 0755 "$G/creds/das-vm-guard.btrbk" "$G/run/das-vm-guard/btrbk"
bindit() {
    rm -f "${1:?}"
    ln "$G/run/das-vm-guard/btrbk" "$1"
    echo "$1" >>"$G/mounts"
}
unmount() { grep -vxF -- "$1" "$G/mounts" >"$G/mounts.new" || :; mv "$G/mounts.new" "$G/mounts"; }
# One run of the reporter, its state in /run gone first (a new boot), unless
# KEEP_STATE says the boot goes on (the reporter restarted).
guest_report() {
    rm -f "${PORT:?}" "${G:?}/sleeps"
    [[ -n "${KEEP_STATE:-}" ]] || rm -f "${G:?}/run/das-vm-guard/report.state"
    : >"$PORT"
    env GUEST="$G" PATH="$G/bin:$PATH" timeout 10 sh -c "$script" >"$G/stdout" 2>&1
    cat "$PORT"
}
# The refusing btrbk bound over btrbk: the path is its file, and mounted.
rm -f "${G:?}/usr/local/bin/btrbk" "${G:?}/usr/local/sbin/btrbk"
bindit "$G/usr/bin/btrbk"
check "reporter: the btrbk it covers is there (no vacuous engaged)" "$( [ -e "$G/usr/bin/btrbk" ] && [ "$G/usr/bin/btrbk" -ef "$G/run/das-vm-guard/btrbk" ] && echo bound)" "bound"
check "reporter: engaged, with every mask" "$(guest_report)" "$(line "$ENG4")"
check "reporter: ...and into its journal" "$(file "$G/stdout")" "$(line "$ENG4")"
check "reporter: then a heartbeat a minute later" "$(file "$G/sleeps")" "60"
echo inactive >"$G/ActiveState.das-vm-guard.service"
check "reporter: inactive at the start of a boot is not lifted" "$(guest_report)" "$(line "das-vm-guard NOT engaged: das-vm-guard.service is inactive;")"
for st in failed deactivating; do
    echo "$st" >"$G/ActiveState.das-vm-guard.service"
    case $st in
        failed) check "reporter: a guard that failed is said" "$(guest_report)" "$(line "das-vm-guard NOT engaged: das-vm-guard.service is failed;")" ;;
        *) check "reporter: a guard in between says nothing, and looks again" "$(guest_report)$(file "$G/sleeps")" "5" ;;
    esac
done
rm -f "${G:?}/ActiveState.das-vm-guard.service"
echo masked >"$G/LoadState.btrbk.timer"
check "reporter: a unit masked outright counts" "$(guest_report)" "$(line "$ENG4")"
echo loaded >"$G/LoadState.btrbk.timer"
check "reporter: a unit made whole by a drop-in, the condition still last, counts" "$(guest_report)" "$(line "$ENG4")"
echo "/run/systemd/generator.early/btrbk.timer.d/zzzzzzzz-das-vm-guard.conf /etc/systemd/system/btrbk.timer.d/zzzzzzzzz-later.conf" >"$G/DropInPaths.btrbk.timer"
check "reporter: ...but not with a drop-in after the condition" "$(guest_report)" "$(line "das-vm-guard NOT engaged: btrbk.timer is not masked (loaded);")"
echo "/etc/systemd/system/btrbk.timer.d/override.conf" >"$G/DropInPaths.btrbk.timer"
check "reporter: ...nor without the condition" "$(guest_report)" "$(line "das-vm-guard NOT engaged: btrbk.timer is not masked (loaded);")"
rm -f "${G:?}/DropInPaths.btrbk.timer"
echo /usr/lib/systemd/system/btrbk.timer >"$G/FragmentPath.btrbk.timer"
check "reporter: ...nor when the empty unit did not apply" "$(guest_report)" "$(line "das-vm-guard NOT engaged: btrbk.timer is not masked (loaded);")"
rm -f "${G:?}/FragmentPath.btrbk.timer"
echo not-found >"$G/LoadState.crond.service"
check "reporter: a unit not found is not masked (the credential never applied)" "$(guest_report)" "$(line "das-vm-guard NOT engaged: crond.service is not masked (not-found);")"
rm -f "${G:?}"/LoadState.*
echo not-found >"$G/LoadState.btrbk.service"
check "reporter: ...the first one too" "$(guest_report)" "$(line "das-vm-guard NOT engaged: btrbk.service is not masked (not-found);")"
rm -f "${G:?}"/LoadState.*
touch "$G/systemctl.fail"
check "reporter: systemd cannot be asked (a re-exec), says nothing, looks again" "$(guest_report)$(file "$G/sleeps")" "5"
rm -f "${G:?}/systemctl.fail"
for prop in ActiveState LoadState FragmentPath DropInPaths; do
    touch "$G/systemctl.fail.$prop"
    check "reporter: $prop cannot be asked for, says nothing, looks again" "$(guest_report)$(file "$G/sleeps")" "5"
    rm -f "${G:?}/systemctl.fail.${prop:?}"
done
: >"$G/usr/local/bin/btrbk"
check "reporter: a btrbk nothing is bound over is said" "$(guest_report)" "$(line "das-vm-guard NOT engaged: $G/usr/local/bin/btrbk is not covered;")"
echo "$G/usr/local/bin/btrbk" >>"$G/mounts"
check "reporter: a btrbk something else is bound over is said" "$(guest_report)" "$(line "das-vm-guard NOT engaged: $G/usr/local/bin/btrbk is not covered;")"
rm -f "${G:?}/usr/local/bin/btrbk"
unmount "$G/usr/local/bin/btrbk"
ln "$G/run/das-vm-guard/btrbk" "$G/usr/local/bin/btrbk"
check "reporter: the refusing btrbk there without a mount is said" "$(guest_report)" "$(line "das-vm-guard NOT engaged: $G/usr/local/bin/btrbk is not covered;")"
bindit "$G/usr/local/bin/btrbk"
check "reporter: both covered, engaged" "$(guest_report)" "$(line "$ENG4")"
rm -f "${G:?}/usr/local/bin/btrbk"
unmount "$G/usr/local/bin/btrbk"
ln -sfn "$G/usr/bin/btrbk" "$G/usr/local/bin/btrbk"
check "reporter: a btrbk that leads to a covered one is covered" "$(guest_report)" "$(line "$ENG4")"
rm -f "${G:?}/usr/local/bin/btrbk"
check "reporter: no port, nothing written, and no hang" "$(rm -f "${PORT:?}" "${G:?}/sleeps"; env GUEST="$G" PATH="$G/bin:$PATH" timeout 10 sh -c "$script" >/dev/null 2>&1; echo "rc=$? $(ls "$PORT" 2>/dev/null)")" "rc=0 "
check "reporter: waits for the port two minutes, a second at a time" "$(grep -c '^1$' "$G/sleeps")" "120"
# Round 3: the reporter goes on from its state in /run, and names the masks by
# their digest once it has said them in full.
echo 1 >"$G/more"
check "reporter: a heartbeat names the masks by their digest" "$(guest_report)" "$(line "$ENG4")
$(line "$ENG4C" "$BOOT_A" 2)"
check "reporter: ...the first 16 hex digits of the SHA-256 of their list, computed on the host" "${ENG4C##* sha256:}" "$(printf '%s' btrbk.service,btrbk.timer,cronie.service,crond.service | sha256sum | cut -c1-16)"
check "reporter: its state in /run after each line sent: boot, number, engaged seen" "$(file "$G/run/das-vm-guard/report.state")" "$BOOT_A 2 1"
rm -f "${G:?}/more"
# Restarted while lifted: goes on with "lifted" and the boot's numbers, never
# a first-line NOT engaged.
echo inactive >"$G/ActiveState.das-vm-guard.service"
echo "$BOOT_A 3 1" >"$G/run/das-vm-guard/report.state"
check "reporter: restarted while the guard is lifted: lifted, its numbers going on" "$(KEEP_STATE=1 guest_report)" "$(line "$LIFT4" "$BOOT_A" 4)"
echo "$BOOT_B 3 1" >"$G/run/das-vm-guard/report.state"
check "reporter: ...but a state of another boot is not this boot's" "$(KEEP_STATE=1 guest_report)" "$(line "das-vm-guard NOT engaged: das-vm-guard.service is inactive;")"
echo "$BOOT_A 3 0" >"$G/run/das-vm-guard/report.state"
check "reporter: ...nor one that never saw the guard engaged" "$(KEEP_STATE=1 guest_report)" "$(line "das-vm-guard NOT engaged: das-vm-guard.service is inactive;" "$BOOT_A" 4)"
rm -f "${G:?}/ActiveState.das-vm-guard.service"
# What cannot be checked this round is skipped, never "not covered".
touch "$G/findmnt.fail"
check "reporter: findmnt fails, says nothing, looks again" "$(guest_report)$(file "$G/sleeps")" "5"
rm -f "${G:?}/findmnt.fail"
touch "$G/readlink.fail"
check "reporter: readlink fails, says nothing, looks again" "$(guest_report)$(file "$G/sleeps")" "5"
rm -f "${G:?}/readlink.fail"
check "reporter: and with both answering, engaged again" "$(guest_report)" "$(line "$ENG4")"

# Lifted (stopped after the boot's first report): masks still checked, the
# binds not, and said as such. The second round of one run.
cat >"$G/bin/sleep" <<'STUB'
#!/bin/sh
echo "$1" >>"$GUEST/sleeps"
[ "$1" = 1 ] && exit 0
if [ -f "$GUEST/lift_next" ]; then
    rm -f "$GUEST/lift_next" "$GUEST/usr/bin/btrbk" "$GUEST/mounts"
    : >"$GUEST/usr/bin/btrbk"
    echo inactive >"$GUEST/ActiveState.das-vm-guard.service"
    exit 0
fi
kill -TERM "$PPID"
STUB
touch "$G/lift_next"
check "reporter: engaged, then lifted and unbound: both lines, the binds not looked at once lifted" "$(guest_report)" "$(line "$ENG4")
$(line "$LIFT4" "$BOOT_A" 2)"
rm -f "${G:?}/ActiveState.das-vm-guard.service"

echo "--- the test hatch (DAS_RECOVERY_VM_TEST_LOOP)"
fixture
: >"$T/dev/sdz"
echo "block special file:8" >"$S/stat.sdz"
LOOP="$T/dev/sdz"
hatch_state no
run_driver session system-recovery-A-2tb --dry-run
check "hatch: a non-loop device refused" "$RC" "1"
has "hatch: says why" "$OUT" "is not a loop device"
check "hatch: non-loop never held" "$(file "$S/holder.calls")" ""

fixture
: >"$T/dev/loop7"
: >"$T/dev/loop7p2"
echo "block special file:7" >"$S/stat.loop7"
echo loop >"$S/lsblk.type.loop7"
mkdir -p "$T/sys/block/loop7/loop"
: >"$T/rv.img"
LOOP="$T/dev/loop7"
hatch_state no
echo /dev/null >"$T/sys/block/loop7/loop/backing_file"
run_driver session system-recovery-A-2tb --dry-run
check "hatch: a loop backed by a device refused" "$RC" "1"
has "hatch: says what backs it" "$OUT" "backed by /dev/null, not a regular file"
rm "${T:?}/sys/block/loop7/loop/backing_file"
run_driver session system-recovery-A-2tb --dry-run
check "hatch: a loop with no backing file refused" "$RC" "1"
has "hatch: says it has none" "$OUT" "has no backing file"
echo "$T/rv.img" >"$T/sys/block/loop7/loop/backing_file"
run_driver session A --dry-run
check "hatch: a shorthand refused" "$RC" "1"
has "hatch: wants the full label" "$OUT" "needs the target's full label"
hatch_state no primary-22tb
run_driver session primary-22tb --dry-run
check "hatch: still never a primary target" "$RC" "1"
hatch_state no
echo active >"$S/unit.das-backup.service"
run_driver session system-recovery-A-2tb --dry-run
check "hatch: the other checks still apply" "$RC" "1"
rm "${S:?}/unit.das-backup.service"
# The hatch reads its own record, and nothing else: the usual one is of
# another filesystem, refused whatever the options.
write_state 3 "$(record_json system-recovery-A-2tb no 3600 '"eeeeeeee-0000-4000-8000-000000000000"')"
hatch_state no
run_driver session system-recovery-A-2tb --dry-run
check "hatch: DAS_RECOVERY_OS_STATE honoured" "$RC" "0"
has "hatch: says which record it read" "$OUT" "schema 3, from $T/hatch/recovery-os.json"
printf '{"schema_version":3,"drives":{%s}}\n' "$(record_json system-recovery-A-2tb no 3600 '"ffffffff-0000-4000-8000-000000000000"')" >"$T/hatch/recovery-os.json"
run_driver session system-recovery-A-2tb --dry-run
check "hatch, df0: a record of another filesystem refused" "$RC" "1"
has "hatch, df0: says which" "$OUT" "was read from filesystem ffffffff-0000-4000-8000-000000000000, not $UUID_A"
OS_STATE=""
run_driver session system-recovery-A-2tb --dry-run
check "hatch: without its own record, refused" "$RC" "1"
has "hatch: without its own record, says why" "$OUT" "the test hatch needs DAS_RECOVERY_OS_STATE"
hatch_state no
run_driver session system-recovery-A-2tb
check "hatch: a loop device lent" "$RC" "0"
check "hatch: its session time kept beside its own record" "$(grep -c '^system-recovery-A-2tb ' "$T/hatch/recovery-os-vm-sessions")" "1"
check "hatch: the usual session times untouched" "$(file "$SESSIONS")" ""
has "hatch: announced" "$OUT" "TEST HATCH"
has "hatch: the loop device attached" "$(file "$S/attach.log")" "<source dev='$LOOP'/>"
check "hatch: loop partition 2 rescanned" "$(file "$S/btrfs.calls")" "device scan ${LOOP}p2"
LOOP=""
OS_STATE=""

echo "--- define"
fixture
rm "${S:?}/defined"
run_driver define
check "define new: exit 0" "$RC" "0"
has "define new: validated against the schema" "$(file "$S/virsh.calls")" "define --validate $STATE/system-recovery-A-2tb.plain.xml"
nv="$T/var/lib/libvirt/qemu/nvram/recovery-os-updater_VARS.fd"
check "define new: the NVRAM is libvirt's to create" "$(ls -A "$T/var/lib/libvirt/qemu/nvram" 2>/dev/null)" ""
mkdir -p "$(dirname "$nv")"
printf 'BOOT-ENTRIES' >"$nv"
run_driver define
check "define again: exit 0" "$RC" "0"
check "define again: NVRAM untouched" "$(file "$nv")" "BOOT-ENTRIES"

# The domain on a host that defined it from a template without per-device
# boot: libvirt stored an os-level boot device in it.
fixture
printf "  <os>\n    <type arch='x86_64' machine='q35'>hvm</type>\n    <boot dev='hd'/>\n  </os>\n" >"$S/stored-os.xml"
run_driver define
check "define over a stored os-level boot: exit 0" "$RC" "0"
has "define over a stored os-level boot: says it updates" "$OUT" "updating recovery-os-updater-system-recovery-A-2tb (for system-recovery-A-2tb) from $T/usr/lib/das-backup/libvirt/recovery-os-updater.xml"
has "define over a stored os-level boot: redefined from the template" "$(file "$S/virsh.calls")" \
    "define --validate $STATE/system-recovery-A-2tb.plain.xml"
lacks "define over a stored os-level boot: what libvirt is handed has none" "$(file "$S/defined.xml")" "<boot dev="
has "define over a stored os-level boot: what libvirt is handed boots per device" "$(file "$S/defined.xml")" "<boot order='9'/>"

fixture
printf 'running\n' >"$S/states"
run_driver define
check "define while running: refused" "$RC" "1"
lacks "define while running: not redefined" "$(file "$S/virsh.calls")" "define --validate"

fixture
printf "<disk type='block' device='disk'>\n  <source dev='%s'/>\n</disk>\n" "$DISK_A" >"$S/attached.xml"
run_driver define
check "define with a disk attached: refused" "$RC" "1"
lacks "define with a disk attached: not redefined" "$(file "$S/virsh.calls")" "define --validate"

fixture
rm "${T:?}/usr/share/edk2/x64/OVMF_CODE.4m.fd"
run_driver define
check "define without the firmware: refused" "$RC" "1"
has "define without the firmware: names it" "$OUT" "/usr/share/edk2/x64/OVMF_CODE.4m.fd is not installed"

# Another distribution's firmware (bd DAS-Backup-Manager-vv0): found through
# QEMU's firmware descriptors when the template's own paths are not there. The
# descriptors below are those of Debian's ovmf 2025.02 and Fedora's edk2-ovmf
# 20261117, cut to the keys that matter.
fw_descriptor() { # <file> <code> <vars> <format> <features, JSON>
    mkdir -p "$(dirname "$T$1")"
    printf '{"interface-types":["uefi"],"mapping":{"device":"flash","executable":{"filename":"%s","format":"%s"},"nvram-template":{"filename":"%s","format":"%s"}},"targets":[{"architecture":"x86_64","machines":["pc-i440fx-*","pc-q35-*"]}],"features":%s}\n' \
        "$2" "$4" "$3" "$4" "$5" >"$T$1"
}
fw_file() {
    mkdir -p "$(dirname "$T$1")"
    printf 'FW' >"$T$1"
}
fw_debian() {
    rm "${T:?}/usr/share/edk2/x64/OVMF_CODE.4m.fd" "${T:?}/usr/share/edk2/x64/OVMF_VARS.4m.fd"
    fw_file /usr/share/OVMF/OVMF_CODE_4M.secboot.fd
    fw_file /usr/share/OVMF/OVMF_CODE_4M.fd
    fw_file /usr/share/OVMF/OVMF_VARS_4M.fd
    fw_descriptor /usr/share/qemu/firmware/50-edk2-x86_64-secure.json /usr/share/OVMF/OVMF_CODE_4M.secboot.fd \
        /usr/share/OVMF/OVMF_VARS_4M.fd raw '["requires-smm","secure-boot"]'
    fw_descriptor /usr/share/qemu/firmware/60-edk2-x86_64.json /usr/share/OVMF/OVMF_CODE_4M.fd \
        /usr/share/OVMF/OVMF_VARS_4M.fd raw '["acpi-s3","amd-sev","verbose-dynamic"]'
}

fixture
fw_debian
run_driver define
check "define with Debian's firmware: exit 0" "$RC" "0"
has "define with Debian's firmware: its code, never the Secure Boot one" "$(file "$S/defined.xml")" \
    "<loader readonly='yes' secure='no' type='pflash'>/usr/share/OVMF/OVMF_CODE_4M.fd</loader>"
has "define with Debian's firmware: its variable template, this drive's own store" "$(file "$S/defined.xml")" \
    "<nvram template='/usr/share/OVMF/OVMF_VARS_4M.fd'>/var/lib/libvirt/qemu/nvram/recovery-os-updater-"
lacks "define with Debian's firmware: no path of the template's left" "$(file "$S/defined.xml")" "/usr/share/edk2/x64/"

fixture
rm "${T:?}/usr/share/edk2/x64/OVMF_CODE.4m.fd" "${T:?}/usr/share/edk2/x64/OVMF_VARS.4m.fd"
for f in OVMF_CODE_4M.qcow2 OVMF_VARS_4M.qcow2 OVMF_CODE.fd OVMF_VARS.fd; do fw_file "/usr/share/edk2/ovmf/$f"; done
fw_descriptor /usr/share/qemu/firmware/50-edk2-ovmf-4m-qcow2-x64-nosb.json /usr/share/edk2/ovmf/OVMF_CODE_4M.qcow2 \
    /usr/share/edk2/ovmf/OVMF_VARS_4M.qcow2 qcow2 '["acpi-s3"]'
fw_descriptor /usr/share/qemu/firmware/51-edk2-ovmf-2m-raw-x64-nosb.json /usr/share/edk2/ovmf/OVMF_CODE.fd \
    /usr/share/edk2/ovmf/OVMF_VARS.fd raw '["acpi-s3"]'
printf '{"interface-types":["uefi"],"mapping":{"device":"memory","filename":"/x"},"targets":[{"architecture":"x86_64","machines":["pc-q35-*"]}],"features":[]}\n' \
    >"$T/usr/share/qemu/firmware/45-stateless.json"
run_driver define
check "define with Fedora's firmware: exit 0" "$RC" "0"
has "define with Fedora's firmware: the raw pair, not the qcow2 one" "$(file "$S/defined.xml")" \
    "type='pflash'>/usr/share/edk2/ovmf/OVMF_CODE.fd</loader>"

fixture
fw_debian
rm "${T:?}/usr/share/OVMF/OVMF_VARS_4M.fd"
run_driver define
check "define with a descriptor whose files are missing: refused" "$RC" "1"
has "define with a descriptor whose files are missing: says where it looked" "$OUT" "/usr/share/qemu/firmware"
lacks "define with a descriptor whose files are missing: nothing defined" "$(file "$S/virsh.calls")" "define --validate"

fixture
fw_debian
fw_file /opt/fw/CODE.fd
fw_file /opt/fw/VARS.fd
fw_descriptor /etc/qemu/firmware/60-edk2-x86_64.json /opt/fw/CODE.fd /opt/fw/VARS.fd raw '[]'
run_driver define
has "define: a descriptor in /etc replaces the packaged one of its name" "$(file "$S/defined.xml")" ">/opt/fw/CODE.fd</loader>"

fixture
fw_descriptor /usr/share/qemu/firmware/10-other.json /opt/fw/CODE.fd /opt/fw/VARS.fd raw '[]'
fw_file /opt/fw/CODE.fd
fw_file /opt/fw/VARS.fd
run_driver define
has "define: the template's own firmware, when installed, is kept" "$(file "$S/defined.xml")" \
    ">/usr/share/edk2/x64/OVMF_CODE.4m.fd</loader>"

echo "--- screenshot"
fixture
run_driver screenshot A "$T/shot.png"
check "screenshot while shut off: refused" "$RC" "1"
printf 'running\n' >"$S/states"
run_driver screenshot A "$T/shot.png"
check "screenshot while running: exit 0" "$RC" "0"
has "screenshot: converted to PNG" "$(file "$S/magick.calls")" "png:$T/shot.png"
check "screenshot: written" "$(file "$T/shot.png")" "PNG"

echo "--- define: one domain per recovery drive (7wb, 2026-10-04), the shared one retired"
fixture
rm -f "${S:?}/defined" "${S:?}/domB/defined"
run_driver define
check "define per drive: exit 0" "$RC" "0"
has "define per drive: A's from its rendering" "$(file "$S/virsh.calls")" "define --validate $STATE/system-recovery-A-2tb.plain.xml"
has "define per drive: B's from its rendering" "$(file "$S/virsh.calls")" "define --validate $STATE/system-recovery-B-2tb.plain.xml"
check "define per drive: A's is the template with A's identity" "$(file "$S/defined.xml")" "$(rendered A)"
check "define per drive: B's is the template with B's identity" "$(file "$S/domB/defined.xml")" "$(rendered B)"
lacks "define per drive: their MACs differ (two NICs on one network)" "$(grep -h '<mac ' "$S/defined.xml" "$S/domB/defined.xml" | sort | uniq -d)" "mac"
check "define per drive: no rendering left behind" "$(find "$STATE" -mindepth 1 -maxdepth 1 -name '*plain.xml*' | wc -l)" "0"
lacks "define per drive: no shared domain touched" "$(file "$S/virsh.calls")" "undefine"
check "define per drive: nothing unexpected" "$(file "$S/forbidden")" ""

legacy() {
    mkdir -p "$S/legacy"
    touch "$S/legacy/defined"
    printf 'shut off\n' >"$S/legacy/states"
}
fixture
legacy
run_driver define
check "legacy retired: exit 0" "$RC" "0"
has "legacy retired: undefined with its NVRAM" "$(file "$S/virsh.calls")" "undefine --nvram recovery-os-updater"
check "legacy retired: gone" "$([[ -f "$S/legacy/defined" ]] && echo defined || echo gone)" "gone"
has "legacy retired: said" "$OUT" "retired the shared domain recovery-os-updater"
check "legacy retired: after both drives' domains were defined" "$(calls_in_order "define --validate $STATE/system-recovery-A-2tb.plain.xml" "define --validate $STATE/system-recovery-B-2tb.plain.xml" "undefine --nvram recovery-os-updater")" "yes"
for how in running disk guard snapshots managedsave; do
    fixture
    legacy
    case "$how" in
        running) printf 'running\n' >"$S/legacy/states" ;;
        disk) printf "<disk type='block' device='disk'>\n  <source dev='%s'/>\n</disk>\n" "$DISK_A" >"$S/legacy/attached.xml" ;;
        guard) printf "<domain>\n  <name>recovery-os-updater</name>\n  <devices>\n    <channel type='file'><target type='virtio' name='org.dasbackup.guard'/></channel>\n  </devices>\n</domain>\n" >"$S/legacy/defined.xml" ;;
        snapshots) printf 'pristine\n' >"$S/legacy/snapshots" ;;
        managedsave) echo yes >"$S/legacy/managed_save" ;;
    esac
    run_driver define
    check "legacy $how: define refused" "$RC" "1"
    lacks "legacy $how: nothing defined" "$(file "$S/virsh.calls")" "define --validate"
    lacks "legacy $how: not undefined" "$(file "$S/virsh.calls")" "undefine"
    check "legacy $how: still there" "$([[ -f "$S/legacy/defined" ]] && echo defined || echo gone)" "defined"
done
fixture
legacy
printf 'pristine\n' >"$S/legacy/snapshots"
run_driver define
has "legacy with snapshots: says so" "$OUT" "has libvirt snapshots (pristine) -- define never retires a domain that has them"
fixture
legacy
touch "$S/legacy/undefine_fail"
run_driver define
check "legacy undefine fails: refused" "$RC" "1"
has "legacy undefine fails: the per-drive domains are defined, run again" "$OUT" "the per-drive domains are defined; run define again"
fixture
printf 'running\n' >"$S/domB/states"
run_driver define
check "a drive's domain running: define refused" "$RC" "1"
lacks "a drive's domain running: not even A's redefined" "$(file "$S/virsh.calls")" "define --validate"
fixture
sed -i 's|^  <uuid>.*</uuid>$||' "$T/usr/lib/das-backup/libvirt/recovery-os-updater.xml"
run_driver define
check "a template without a uuid line: refused" "$RC" "1"
has "a template without a uuid line: says which line" "$OUT" "is not of the shape this script renders each drive's domain from"

echo "--- define takes the backup singleton, then the maintenance lock (bd o1re)"
SLOCK_NAME=das-backup.lock
fixture
SLOCK="$T/run/$SLOCK_NAME"
rm -f "${S:?}/defined" "${S:?}/domB/defined"
run_driver define
check "define, both locks free: exit 0" "$RC" "0"
has "define, both locks free: defined" "$(file "$S/virsh.calls")" "define --validate $STATE/system-recovery-A-2tb.plain.xml"
matches "define, both locks free: the singleton named define while it defined" "$(head -n 1 "$S/singleton.at_define")" '^recovery-os VM define pid [0-9]+$'
matches "define, both locks free: the maintenance lock named define while it defined" "$(head -n 1 "$S/lock.at_define")" '^recovery-os VM define pid [0-9]+$'
check "define, both locks free: the singleton free afterwards" "$(lock_at "$SLOCK")" "free"
check "define, both locks free: the maintenance lock free afterwards" "$(lock_at "$LOCK")" "free"
check "define, both locks free: the singleton's record emptied, not removed" "$([[ -f "$SLOCK" ]] && wc -c <"$SLOCK")" "0"
check "define, both locks free: the maintenance record emptied, not removed" "$([[ -f "$LOCK" ]] && wc -c <"$LOCK")" "0"
run_driver define
check "define, run again after it: exit 0 (the locks were let go)" "$RC" "0"

fixture
SLOCK="$T/run/$SLOCK_NAME"
printf 'backup-run.sh pid 4242\n' >"$SLOCK"
start_blocker_at "$SLOCK"
check "define, singleton held: precondition" "$(lock_at "$SLOCK")" "held"
run_driver define
check "define, singleton held: refused" "$RC" "1"
has "define, singleton held: names the holder" "$OUT" "held by: backup-run.sh pid 4242"
lacks "define, singleton held: nothing defined" "$(file "$S/virsh.calls")" "define --validate"
check "define, singleton held: no domain file written" "$(find "$STATE" -mindepth 1 -maxdepth 1 -name '*.xml*' 2>/dev/null | wc -l)" "0"
check "define, singleton held: the holder's record left alone" "$(head -n 1 "$SLOCK")" "backup-run.sh pid 4242"
check "define, singleton held: the maintenance lock not taken" "$(lock_at "$LOCK")" "free"
stop_blocker

fixture
SLOCK="$T/run/$SLOCK_NAME"
printf 'backup-run.sh pid 4243\n' >"$LOCK"
start_blocker_at "$LOCK"
check "define, maintenance lock held: precondition" "$(lock_at "$LOCK")" "held"
run_driver define
check "define, maintenance lock held: refused" "$RC" "1"
has "define, maintenance lock held: names the holder" "$OUT" "held by: backup-run.sh pid 4243"
lacks "define, maintenance lock held: nothing defined" "$(file "$S/virsh.calls")" "define --validate"
check "define, maintenance lock held: the holder's record left alone" "$(head -n 1 "$LOCK")" "backup-run.sh pid 4243"
check "define, maintenance lock held: the singleton given back" "$(lock_at "$SLOCK")" "free"
check "define, maintenance lock held: the singleton's record emptied" "$([[ -f "$SLOCK" ]] && wc -c <"$SLOCK")" "0"
stop_blocker

fixture
SLOCK="$T/run/$SLOCK_NAME"
printf 'running\n' >"$S/states"
run_driver define
check "define refused after the locks: exit 1" "$RC" "1"
check "define refused after the locks: both let go" "$(lock_at "$SLOCK") $(lock_at "$LOCK")" "free free"
check "define refused after the locks: the records emptied" "$(wc -c <"$SLOCK") $(wc -c <"$LOCK")" "0 0"

echo "--- each drive's session uses its own domain"
fixture
run_driver session B
check "session B: exit 0" "$RC" "0"
has "session B: B's domain started" "$(file "$S/virsh.calls")" "start --paused --force-boot recovery-os-updater-system-recovery-B-2tb"
lacks "session B: A's domain never started" "$(file "$S/virsh.calls")" "start --paused --force-boot recovery-os-updater-system-recovery-A-2tb"
has "session B: its events on B's domain" "$(tr '\n' '|' <"$S/domB/events")" "virsh start|"
lacks "session B: none on A's" "$(events)" "virsh start"
has "session B: watched for resets on its own domain" "$(file "$S/virsh.calls")" "event --domain recovery-os-updater-system-recovery-B-2tb --event reboot --loop"
check "session B: nothing unexpected" "$(file "$S/forbidden")" ""

echo "--- dmxt: a session that never resumed records no session time"
fixture
mkdir -p "$STATE"
touch "$S/start_error_but_started"
run_driver session A
check "never resumed (start said it failed, paused): exit 1" "$RC" "1"
check "never resumed: no session time" "$(file "$SESSIONS")" ""
rm -f "${S:?}/start_error_but_started"
run_driver session A
check "never resumed: the retry runs to its end" "$RC" "0"
matches "never resumed: the retry's session recorded" "$(file "$SESSIONS")" "^system-recovery-A-2tb [0-9]+$"
# session-end of a session whose state says it started, never resumed: no time.
fixture
mkdir -p "$STATE"
printf 'verdict=no\nengaged=das-vm-guard engaged 4 masks x\nlifted=das-vm-guard lifted 4 masks x\nengaged_short=das-vm-guard engaged 4 masks sha256:0\nlifted_short=das-vm-guard lifted 4 masks sha256:0\nstarted=%s\n' "$(date +%s)" >"$STATE/system-recovery-A-2tb.guard.state"
printf "<disk type='block' device='disk'>\n  <source dev='%s'/>\n</disk>\n" "$DISK_A" >"$S/attached.xml"
run_driver session-end A
check "session-end, never resumed: exit 0" "$RC" "0"
check "session-end, never resumed: no session time" "$(file "$SESSIONS")" ""
fixture
mkdir -p "$STATE"
printf "<disk type='block' device='disk'>\n  <source dev='%s'/>\n</disk>\n" "$DISK_A" >"$S/attached.xml"
run_driver session-end A
check "session-end, nothing says it never ran: exit 0" "$RC" "0"
matches "session-end, nothing says it never ran: the time recorded (the cautious side)" "$(file "$SESSIONS")" "^system-recovery-A-2tb [0-9]+$"

echo "--- the egress rule (decision 5): the VM's subnet direct, for the session only"
fixture
run_driver session A
check "egress: exit 0" "$RC" "0"
has "egress: the subnet from libvirt's network" "$(file "$S/ip.calls")" "rule add from 192.168.122.0/24 lookup main priority 5100"
check "egress: taken out at the end" "$(file "$S/ip.rules")" ""
has "egress: deleted by the same selector" "$(file "$S/ip.calls")" "rule del from 192.168.122.0/24 lookup main priority 5100"
check "egress: before the start" "$(calls_in_order "net-dumpxml default" "start --paused")" "yes"
has "egress: in the summary" "$OUT" "Egress rule   taken out"
check "egress: no note left" "$([[ -e "$STATE/egress.rule" ]] && echo left || echo gone)" "gone"
fixture
run_driver session A --dry-run
check "egress, dry run: no rule touched" "$(file "$S/ip.calls")" ""
for how in net_fail ip_add_fail ip_add_noop ip_show_fail; do
    fixture
    touch "$S/$how"
    run_driver session A
    check "egress $how: refused" "$RC" "1"
    lacks "egress $how: nothing booted" "$(events)" "virsh start"
    check "egress $how: lock free" "$(lock_state)" "free"
    check "egress $how: disk not left in the definition" "$([[ -f "$S/attached.xml" ]] && echo attached || echo detached)" "detached"
done
fixture
touch "$S/ip_add_noop"
run_driver session A
has "egress, an add that put nothing in place: says so" "$OUT" "no rule from 192.168.122.0/24 is at priority 5100"
fixture
printf "<network>\n  <name>default</name>\n  <ip address='10.1.2.3' prefix='16'>\n  </ip>\n</network>\n" >"$S/net.xml"
run_driver session A
has "egress, a /16 by prefix: its network address" "$(file "$S/ip.calls")" "rule add from 10.1.0.0/16 lookup main priority 5100"
fixture
printf "<network>\n  <ip address='192.168.122.1' netmask='255.255.255.0'/>\n  <ip address='192.168.123.1' netmask='255.255.255.0'/>\n</network>\n" >"$S/net.xml"
run_driver session A
check "egress, two IPv4 addresses: refused" "$RC" "1"
has "egress, two IPv4 addresses: says so" "$OUT" "does not have exactly one IPv4 address"
fixture
printf '192.168.122.0/24\n' >"$S/ip.rules"
run_driver session A
check "egress, one left in place: exit 0" "$RC" "0"
has "egress, one left in place: taken over, said" "$OUT" "already in place, left by a session that did not finish"
lacks "egress, one left in place: not added twice" "$(file "$S/ip.calls")" "rule add"
check "egress, one left in place: taken out at the end" "$(file "$S/ip.rules")" ""
# The add worked and the proof after it could not be read: refused, and the
# rule, owned and noted before the add, is taken out on the way out.
fixture
touch "$S/ip_show_fail_after_add"
run_driver session A
check "egress, unreadable after the add: refused" "$RC" "1"
lacks "egress, unreadable after the add: nothing booted" "$(events)" "virsh start"
check "egress, unreadable after the add: the rule taken out, not left ownerless" "$(file "$S/ip.rules")" ""
has "egress, unreadable after the add: deleted" "$(file "$S/ip.calls")" "rule del from 192.168.122.0/24 lookup main priority 5100"
check "egress, unreadable after the add: no note left" "$([[ -e "$STATE/egress.rule" ]] && echo left || echo gone)" "gone"
# status: a count ip could not read is unknown, never 0.
fixture
mkdir -p "$STATE"
printf '192.168.122.0/24\n' >"$STATE/egress.rule"
printf '192.168.122.0/24\n' >"$S/ip.rules"
run_driver status
has "egress status: the count read" "$OUT" "noted for 192.168.122.0/24 (priority 5100); in place now: 1"
touch "$S/ip_show_fail"
run_driver status
has "egress status, ip fails: unknown" "$OUT" "in place now: unknown (ip rule show failed: RTNETLINK answers: Operation not permitted)"
lacks "egress status, ip fails: never 0" "$OUT" "in place now: 0"
fixture
touch "$S/ip_del_fail"
run_driver session A
check "egress cannot be taken out: exit 5" "$RC" "5"
has "egress cannot be taken out: in the summary" "$OUT" "Warnings      the egress rule was NOT taken out"
check "egress cannot be taken out: still there" "$(file "$S/ip.rules")" "192.168.122.0/24"
check "egress cannot be taken out: the note stays, for session-end" "$(file "$STATE/egress.rule")" "192.168.122.0/24"
# A session left running keeps the rule; session-end takes it out once the
# recovery OS is off.
fixture
printf 'running\n' >"$S/states.running"
run_interrupted session A
check "egress, interrupted: exit 3" "$RC" "3"
check "egress, interrupted: the rule stays while the OS runs" "$(file "$S/ip.rules")" "192.168.122.0/24"
has "egress, interrupted: says session-end takes it out" "$OUT" "The egress rule (if one is in place) and a console bridge stay too"
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "egress, session-end: exit 0" "$RC" "0"
check "egress, session-end: taken out" "$(file "$S/ip.rules")" ""
check "egress, session-end: the note gone" "$([[ -e "$STATE/egress.rule" ]] && echo left || echo gone)" "gone"
fixture
mkdir -p "$STATE"
printf '192.168.122.0/24\n' >"$STATE/egress.rule"
printf '192.168.122.0/24\n' >"$S/ip.rules"
printf 'running\n' >"$S/domB/states"
run_driver session-end A
check "egress, session-end while B's OS runs: left in place for it" "$(file "$S/ip.rules")" "192.168.122.0/24"

echo "--- unattended sessions (8249): only through an agent the record says runs"
# A drive's entry with the guest agent the nightly read records: $1 label, $2
# verdict, $3 the guest_agent JSON.
record_agent() {
    record_json "$1" "$2" | sed "s|\"os\":{|\"os\":{\"guest_agent\":$3,|"
}
AGENT_ON='{"state":"read","installed":true,"enabled":true,"why":"started by usr/lib/udev/rules.d/99-qemu-guest-agent.rules when the agent'"'"'s virtio port appears"}'
unattended_fixture() {
    fixture
    write_state 4 "$(record_agent system-recovery-A-2tb "${1:-no}" "$AGENT_ON")" "$(record_agent system-recovery-B-2tb no "$AGENT_ON")"
    printf 'running\n' >"$S/states.running"
    printf 'running\n' >"$S/domB/states.running"
}
STEPS="egress repos snapshot slot repo-level guard-lift keyrings upgrade packages initramfs verify-btrbk verify-boot guard-engage"
for how in schema3 not-installed not-enabled unreadable; do
    fixture
    case "$how" in
        schema3) ;;
        not-installed) write_state 4 "$(record_agent system-recovery-A-2tb no '{"state":"read","installed":false,"enabled":false,"why":"qemu-guest-agent is not installed"}')" ;;
        not-enabled) write_state 4 "$(record_agent system-recovery-A-2tb no '{"state":"read","installed":true,"enabled":false,"why":"etc/systemd/system/qemu-guest-agent.service masks or replaces the package'"'"'s unit"}')" ;;
        unreadable) write_state 4 "$(record_agent system-recovery-A-2tb no '{"state":"unreadable","reason":"not read"}')" ;;
    esac
    run_driver session A --unattended --accept-boot-record-risk
    check "unattended, agent $how: refused" "$RC" "1"
    has "unattended, agent $how: says what it needs" "$OUT" "an unattended session needs the recovery OS's QEMU guest agent installed and started at boot"
    check "unattended, agent $how: nothing taken" "$(file "$S/flock.calls")" ""
done
has "unattended, agent unreadable: says what the record says" "$OUT" "unreadable (not read)"
unattended_fixture will
run_driver session A --unattended --accept-boot-record-risk
check "unattended on a will record: refused, whatever the options (decision 3)" "$RC" "1"
has "unattended on a will record: says so" "$OUT" "a \"will\" drive is updated attended only"
check "unattended on a will record: nothing taken" "$(file "$S/flock.calls")" ""

unattended_fixture
run_driver session A --unattended
check "unattended: exit 0" "$RC" "0"
check "unattended: every step, in order" "$(tr '\n' ' ' <"$S/stages.log")" "$STEPS "
has "unattended: the guest rebooted" "$(events)" "guest reboot"
has "unattended: then powered off through its agent" "$(events)" "guest shutdown"
has "unattended: the kernel after the reboot" "$OUT" "PROGRESS system-recovery-A-2tb kernel ok 7.2.9-1-cachyos"
has "unattended: a step's output, a line of its own" "$OUT" "OUTPUT system-recovery-A-2tb upgrade did upgrade"
has "unattended: a step's end" "$OUT" "PROGRESS system-recovery-A-2tb verify-boot ok"
has "unattended: the reboot answered by an engaged boot" "$OUT" "PROGRESS system-recovery-A-2tb reboot ok boot bbbbbbbb-1111-4222-8333-444444444444, its guard engaged"
has "unattended: summary" "$OUT" "Unattended    every step done; rebooted into kernel 7.2.9-1-cachyos"
has "unattended: its result" "$OUT" "RESULT system-recovery-A-2tb 0 clean"
has "unattended: the desktop proven after the reboot" "$OUT" "PROGRESS system-recovery-A-2tb desktop ok kwin_wayland and plasmashell running"
has "unattended: the history says so" "$(tail -n 1 "$H")" '"desktop":"proven"'
has "unattended: given back" "$(events)" "virsh detach"
check "unattended: no egress rule left" "$(file "$S/ip.rules")" ""
has "unattended: the egress step checks for the org it was given" "$(file "$S/stage.egress.sh")" "want=AS64500"
# shellcheck disable=SC2016 # the step's script, matched as written
has "unattended: the snapshot is the guest's own, of its @" "$(file "$S/stage.snapshot.sh")" 'btrfs subvolume snapshot -r "$top/@" "$top/$name"'
has "unattended: keeps the newest two" "$(file "$S/stage.snapshot.sh")" "head -n -2"
has "unattended: the full upgrade" "$(file "$S/stage.upgrade.sh")" "pacman -Syu --noconfirm"
has "unattended: the agent, the rescue tools and the microcode" "$(file "$S/stage.packages.sh")" "pacman -S --needed --noconfirm qemu-guest-agent git partclone zip gvfs gvfs-smb gvfs-mtp && pacman -S --noconfirm amd-ucode intel-ucode"
has "unattended: the fallback preset, then every image" "$(file "$S/stage.initramfs.sh")" "mkinitcpio -P"
has "unattended: btrbk as packaged" "$(file "$S/stage.verify-btrbk.sh")" "0 altered files"
# shellcheck disable=SC2016 # the step's script, matched as written
has "unattended: the loader's files and fstab's devices" "$(file "$S/stage.verify-boot.sh")" 'findfs "$spec"'
# shellcheck disable=SC2016 # the step's script, matched as written
has "unattended: the guard engaged again, every btrbk bound" "$(file "$S/stage.guard-engage.sh")" 'findmnt -rn --mountpoint "$p"'
check "unattended: nothing unexpected" "$(file "$S/forbidden")" ""
line=$(file "$T/var/lib/das-backup/recovery-os-vm-history.jsonl")
check "unattended: one history line" "$(grep -c . <<<"$line")" "1"
check "unattended: its fields" "$(jq -c '[.label, .mode, .unattended, .outcome, .exit, .overridden, .kernel, .stopped_at]' <<<"$line")" \
    '["system-recovery-A-2tb","single",true,"clean",0,false,"7.2.9-1-cachyos",null]'
check "unattended: start before end" "$(jq '.start <= .end' <<<"$line")" "true"

for step in egress snapshot keyrings upgrade slot verify-btrbk verify-boot guard-engage; do
    unattended_fixture
    echo 3 >"$S/stage.$step.rc"
    printf '%s refused\n' "$step" >"$S/stage.$step.out"
    run_driver session A --unattended
    check "unattended, $step fails: exit 7" "$RC" "7"
    check "unattended, $step fails: nothing after it ran" "$(tail -n 1 "$S/stages.log")" "$step"
    has "unattended, $step fails: powered off through the agent" "$(events)" "guest shutdown"
    lacks "unattended, $step fails: no reboot" "$(events)" "guest reboot"
    has "unattended, $step fails: given back" "$(events)" "virsh detach"
    has "unattended, $step fails: the step and why" "$OUT" "PROGRESS system-recovery-A-2tb $step fail exit status 3 -- $step refused"
    has "unattended, $step fails: summary" "$OUT" "Unattended    STOPPED at $step: exit status 3"
    check "unattended, $step fails: history" "$(jq -c '[.outcome, .exit, .stopped_at]' "$T/var/lib/das-backup/recovery-os-vm-history.jsonl")" "[\"failed\",7,\"$step\"]"
    check "unattended, $step fails: lock free" "$(lock_state)" "free"
    check "unattended, $step fails: no egress rule left" "$(file "$S/ip.rules")" ""
done
# The egress check's own refusal, as the exit node gives it.
unattended_fixture
echo 3 >"$S/stage.egress.rc"
printf 'egress: 185.0.0.1, AS64501 Example VPN\negress is AS64501 Example VPN, not AS64500: the update would go through another path (a VPN exit node) -- refused\n' >"$S/stage.egress.out"
run_driver session A --unattended
check "unattended, egress via the exit node: exit 7" "$RC" "7"
has "unattended, egress via the exit node: said" "$OUT" "OUTPUT system-recovery-A-2tb egress egress: 185.0.0.1, AS64501 Example VPN"
check "unattended, egress via the exit node: pacman never ran" "$(grep -c 'keyrings\|upgrade' "$S/stages.log" || :)" "0"

unattended_fixture
touch "$S/stage.keyrings.launch_fails"
run_driver session A --unattended
check "unattended, a step that cannot start: exit 7" "$RC" "7"
has "unattended, a step that cannot start: said" "$OUT" "it could not be started in the recovery OS (exit status 1"
unattended_fixture
touch "$S/stage.upgrade.hangs"
DAS_RECOVERY_VM_UPDATE_SECS=1 run_driver session A --unattended
check "unattended, a step past its limit: exit 7" "$RC" "7"
has "unattended, a step past its limit: said" "$OUT" "PROGRESS system-recovery-A-2tb upgrade fail not done within 0h 00m 01s"
unattended_fixture
touch "$S/agent_down"
printf 'shut off\n' >"$S/states.after_shutdown"
DAS_RECOVERY_VM_AGENT_SECS=1 run_driver session A --unattended
check "unattended, no agent: exit 7" "$RC" "7"
has "unattended, no agent: stopped at boot" "$OUT" "PROGRESS system-recovery-A-2tb boot fail the guest agent did not answer within"
check "unattended, no agent: no step ran" "$(file "$S/stages.log")" ""
has "unattended, no agent: ACPI asks it off" "$(events)" "virsh shutdown"
unattended_fixture may
touch "$S/reboot_unguarded"
printf 'shut off\n' >"$S/states.after_shutdown"
run_driver session A --unattended
check "unattended, a reboot without the guard on a may record: exit 6" "$RC" "6"
has "unattended, a reboot without the guard: stopped at the reboot" "$OUT" "PROGRESS system-recovery-A-2tb reboot fail the session guard did not confirm"
unattended_fixture
touch "$S/stage.upgrade.hangs"
run_driver session A --unattended --timeout 1
check "unattended, --timeout: exit 7" "$RC" "7"
has "unattended, --timeout: said" "$OUT" "the --timeout of 1 minute(s) has passed"
# A step that changes the OS, stopped: the power-off may end pacman
# mid-transaction, so the summary says so and names the way back.
for step in keyrings upgrade packages initramfs; do
    unattended_fixture
    printf 'snapshot: @.pre-update.20261007-1200 (read-only)\n' >"$S/stage.snapshot.out"
    echo 1 >"$S/stage.$step.rc"
    run_driver session A --unattended
    check "unattended, $step stopped: exit 7" "$RC" "7"
    has "unattended, $step stopped: at that step" "$OUT" "PROGRESS system-recovery-A-2tb $step fail exit status 1"
    has "unattended, $step stopped: half-upgraded, said in the summary" "$OUT" "  Unattended    WARNING: the recovery OS may be half-upgraded ('$step' may have been ended by the power-off"
    has "unattended, $step stopped: the snapshot to roll back to, named" "$OUT" "roll back to @.pre-update.20261007-1200 (read-only"
done
# The case it is for: pacman past its limit, still running at the power-off.
unattended_fixture
printf 'snapshot: @.pre-update.20261007-1200 (read-only)\n' >"$S/stage.snapshot.out"
touch "$S/stage.upgrade.hangs"
DAS_RECOVERY_VM_UPDATE_SECS=1 run_driver session A --unattended
has "unattended, upgrade past its limit: half-upgraded, the snapshot named" "$OUT" "  Unattended    WARNING: the recovery OS may be half-upgraded ('upgrade' may have been ended by the power-off in the middle of its work): roll back to @.pre-update.20261007-1200"
unattended_fixture
touch "$S/stage.upgrade.hangs"
DAS_RECOVERY_VM_UPDATE_SECS=1 run_driver session A --unattended
has "unattended, upgrade stopped, no snapshot name read: still said" "$OUT" "roll back to the @.pre-update.<YYYYMMDD-HHMM> snapshot this run took"
for step in snapshot verify-boot; do
    unattended_fixture
    echo 3 >"$S/stage.$step.rc"
    run_driver session A --unattended
    lacks "unattended, $step fails: nothing changed the OS, no half-upgrade said" "$OUT" "half-upgraded"
done

echo "--- the session history and the clean-run count (decision 7)"
fixture
run_driver clean-runs A
check "clean-runs, no history: 0" "$(tail -n 1 <<<"$OUT")" "0"
check "clean-runs, no history: exit 0" "$RC" "0"
hl() { printf '{"label":"%s","start":1,"end":2,"mode":"single","unattended":%s,"outcome":"%s","exit":0,"overridden":%s,"kernel":null,"stopped_at":null}\n' "$1" "$2" "$3" "$4"; }
{
    hl system-recovery-A-2tb true clean false
    hl system-recovery-A-2tb true failed false
    hl system-recovery-A-2tb true clean false
    hl system-recovery-B-2tb true failed false
    hl system-recovery-A-2tb false clean false
    hl system-recovery-A-2tb true clean false
} >"$H"
run_driver clean-runs A
check "clean-runs: counted since the last failure, an attended clean one neither counted nor resetting" "$(tail -n 1 <<<"$OUT")" "2"
run_driver clean-runs system-recovery-B-2tb
check "clean-runs: another drive's failure is its own" "$(tail -n 1 <<<"$OUT")" "0"
hl system-recovery-A-2tb true clean true >>"$H"
run_driver clean-runs A
check "clean-runs: an overridden session resets it" "$(tail -n 1 <<<"$OUT")" "0"
hl system-recovery-A-2tb true warnings false >>"$H"
hl system-recovery-A-2tb true clean false >>"$H"
run_driver clean-runs A
check "clean-runs: one with warnings resets it too" "$(tail -n 1 <<<"$OUT")" "1"
run_driver history A
check "history A: A's lines only" "$(grep -c '"system-recovery-A-2tb"' <<<"$OUT")" "8"
lacks "history A: not B's" "$OUT" "system-recovery-B-2tb"
printf 'not json\n' >>"$H"
run_driver clean-runs A
check "clean-runs, a damaged line: refused, never a guess" "$RC" "1"
has "clean-runs, a damaged line: says so" "$OUT" "cannot be read as the session history"
fixture
run_driver session A
check "history, an attended session: exit 0" "$RC" "0"
check "history, an attended session: written" "$(jq -c '[.unattended, .outcome, .mode]' "$H")" '[false,"clean","single"]'
run_driver session A --dry-run --accept-boot-record-risk
check "history, a dry run: nothing written" "$(grep -c . "$H")" "1"
fixture
touch "$S/start_fail"
run_driver session A
check "history, a failed session: failed" "$(jq -c '[.outcome, .exit]' "$H")" '["failed",1]'
fixture
start_blocker
run_driver session A
stop_blocker
check "history, refused before the lock: nothing written" "$(file "$H")" ""

echo "--- both drives in one run: one lock, sequential or parallel"
unattended_fixture
run_driver session A B --unattended
check "both, sequential (the default): exit 0" "$RC" "0"
has "both: A's result" "$OUT" "DRIVE system-recovery-A-2tb 0"
has "both: B's result" "$OUT" "DRIVE system-recovery-B-2tb 0"
check "both, sequential: A's steps, then B's" "$(tr '\n' ' ' <"$S/stages.log")" "$STEPS $STEPS "
has "both: A's lines carry its label" "$OUT" "[system-recovery-A-2tb] took the session guard out"
has "both: B's too" "$OUT" "[system-recovery-B-2tb] took the session guard out"
has "both: each drive holds the run's lock" "$OUT" "lock           held through the two-drive run that took it ($LOCK)"
lacks "both: no drive took the lock itself" "$OUT" "] lock           held: "
check "both: the run took it, once" "$(grep -c '^lock           held: ' <<<"$OUT")" "1"
check "both: the lock's record names the run while it runs" "$(sort -u "$S/lock.records" | grep -c 'recovery-os VM session system-recovery-A-2tb+system-recovery-B-2tb pid ')" "1"
check "both: lock free at the end" "$(lock_state)" "free"
check "both: the egress rule put in place once" "$(grep -c 'rule add' "$S/ip.calls")" "1"
check "both: and taken out" "$(file "$S/ip.rules")" ""
check "both: two history lines, sequential" "$(jq -r '.mode' "$H" | sort | uniq -c | tr -s ' ')" " 2 sequential"
check "both: nothing unexpected" "$(file "$S/forbidden")" ""

# bd eg4j.19: the run's RESULT block, one row per drive.
unattended_fixture
run_driver session A B --unattended
has "both, layout: the run's header" "$OUT" "━━ recovery-OS update: both drives, sequential: system-recovery-A-2tb, then system-recovery-B-2tb"
has "both, layout: each drive's section" "$OUT" "[system-recovery-B-2tb] ── system-recovery-B-2tb ──"
check "both, layout: one RESULT block, the run's" "$(grep -c '━━ RESULT ━━' <<<"$OUT")" "1"
matches "both, layout: A's row" "$OUT" "
  system-recovery-A-2tb +OK +"
matches "both, layout: B's row" "$OUT" "
  system-recovery-B-2tb +OK +"

unattended_fixture
echo 3 >"$S/stage.upgrade.rc"
run_driver session A B --unattended --mode sequential
matches "both, A fails: A's row says FAILED" "$OUT" "
  system-recovery-A-2tb +FAILED +"
matches "both, A fails: B's row says it was not started, and why" "$OUT" "
  system-recovery-B-2tb +not started +\\(system-recovery-A-2tb exited 7"

# bd eg4j.19: a drive's session of a two-drive run clears a host mount of its
# own drive under the run's lock, which it holds through the inherited descriptor.
unattended_fixture
host_mount 0 "$CLEARED_OUT" unmount
run_driver session A B --unattended
check "both, a host mount on A: exit 0" "$RC" "0"
has "both, a host mount on A: A's session cleared it" "$OUT" "[system-recovery-A-2tb] drive clear -- continuing"
check "both, a host mount on A: cleared once, for A only" "$(grep -c 'clear-drive --label system-recovery-A-2tb' "$S/cleardrive.calls")/$(grep -c . "$S/cleardrive.calls")" "1/1"
check "both, a host mount on A: under the run's lock" "$(file "$S/cleardrive.lock")" "held"
matches "both, a host mount on A: with the lock's descriptor handed down" "$(file "$S/cleardrive.calls")" "fd=[0-9]+"

unattended_fixture
echo 3 >"$S/stage.upgrade.rc"
run_driver session A B --unattended --mode sequential
check "both, A fails: exit 7" "$RC" "7"
has "both, A fails: B not started" "$OUT" "DRIVE system-recovery-B-2tb skipped"
lacks "both, A fails: B's domain never started" "$(file "$S/domB/events")" "virsh start"
has "both, A fails: said why" "$OUT" "is not started: system-recovery-A-2tb exited 7"
check "both, A fails: lock free" "$(lock_state)" "free"

unattended_fixture
run_driver session A B --unattended --mode parallel
check "both, parallel: exit 0" "$RC" "0"
check "both, parallel: both drives' steps ran" "$(sort "$S/stages.log" | uniq -c | awk '{print $1}' | sort -u)" "2"
has "both, parallel: A started" "$(events)" "virsh start"
has "both, parallel: B started" "$(file "$S/domB/events")" "virsh start"
check "both, parallel: two history lines" "$(jq -r '.mode' "$H" | sort | uniq -c | tr -s ' ')" " 2 parallel"
check "both, parallel: lock free" "$(lock_state)" "free"
check "both, parallel: no egress rule left" "$(file "$S/ip.rules")" ""

# bd c8lf: a child started with `&` begins with SIGINT ignored, and nothing
# in the child can undo that; the parent must start it with the default
# disposition. Before the fix a Ctrl-C (or the helper's JobCancel) stopped
# nothing in parallel mode: both drives ran to the end. Each drive's first
# step hangs, so the signal lands after both sessions started their domain
# and launched a step, and before either reaches its upgrade. A drive whose
# egress hangs writes one line to stages.log, so two lines are two drives; and
# it can reach no upgrade, so the upgrade check below only watches the fixture:
# that the signal stopped the drives is shown by their exit 3.
unattended_fixture
touch "$S/stage.egress.hangs"
# shellcheck disable=SC2016 # expanded by run_interrupted's eval, at the signal
BEFORE_SIG='for ((k = 0; k < 400; k++)); do [[ "$(grep -c . "$S/stages.log" 2>/dev/null)" -ge 2 ]] && break; sleep 0.05; done' \
    run_interrupted session A B --unattended --mode parallel
check "both, parallel, SIGINT: the run exits 3" "$RC" "3"
has "both, parallel, SIGINT: A stopped" "$OUT" "DRIVE system-recovery-A-2tb 3"
has "both, parallel, SIGINT: B stopped" "$OUT" "DRIVE system-recovery-B-2tb 3"
has "both, parallel, SIGINT: drive A had started" "$(events)" "virsh start"
has "both, parallel, SIGINT: drive B had started" "$(file "$S/domB/events")" "virsh start"
check "both, parallel, SIGINT: no drive ran its upgrade step" "$(grep -c upgrade "$S/stages.log" || :)" "0"
check "both, parallel, SIGINT: never destroyed" "$(file "$S/forbidden")" ""

# bd qld5: both sessions were kept, and both holders hold the lock. Ending
# one must leave the lock's record naming the other's holder, never empty:
# an empty record on a held lock names nobody to end (2026-10-21, real drives).
pid_a="$(holder_pid A)"
pid_b="$(holder_pid B)"
check "kept pair: A's holder runs" "$(alive "$pid_a")" "alive"
check "kept pair: B's holder runs" "$(alive "$pid_b")" "alive"
check "kept pair: the record names A's holder" "$(head -n 1 "$LOCK")" \
    "recovery-os VM session system-recovery-A-2tb pid $pid_a"
# As the operator does: each OS shut down from its desktop, then ended.
printf 'shut off\n' >"$S/states"
printf 'shut off\n' >"$S/domB/states"
run_driver session-end A
check "kept pair, A ended: exit 0" "$RC" "0"
check "kept pair, A ended: B's holder still holds the lock" "$(lock_state)" "held"
check "kept pair, A ended: the record names B's holder" "$(head -n 1 "$LOCK")" \
    "recovery-os VM session system-recovery-B-2tb pid $pid_b"
run_driver session-end B
check "kept pair, B ended too: exit 0" "$RC" "0"
check "kept pair, B ended too: lock free" "$(lock_state)" "free"
check "kept pair, B ended too: the record is empty" "$(file "$LOCK")" ""

# The real drives' order (2026-10-21): the drive the record does NOT name
# ended first. The record must still name the other's live holder after.
unattended_fixture
touch "$S/stage.egress.hangs"
# shellcheck disable=SC2016 # expanded by run_interrupted's eval, at the signal
BEFORE_SIG='for ((k = 0; k < 400; k++)); do [[ "$(grep -c . "$S/stages.log" 2>/dev/null)" -ge 2 ]] && break; sleep 0.05; done' \
    run_interrupted session A B --unattended --mode parallel
check "kept pair, B first: the run exits 3" "$RC" "3"
pid_a="$(holder_pid A)"
check "kept pair, B first: the record names A's holder" "$(head -n 1 "$LOCK")" \
    "recovery-os VM session system-recovery-A-2tb pid $pid_a"
printf 'shut off\n' >"$S/states"
printf 'shut off\n' >"$S/domB/states"
run_driver session-end B
check "kept pair, B first: exit 0" "$RC" "0"
check "kept pair, B first: A's holder still holds the lock" "$(lock_state)" "held"
check "kept pair, B first: the record still names A's holder" "$(head -n 1 "$LOCK")" \
    "recovery-os VM session system-recovery-A-2tb pid $pid_a"
run_driver session-end A
check "kept pair, B first, then A: exit 0" "$RC" "0"
check "kept pair, B first, then A: lock free" "$(lock_state)" "free"
check "kept pair, B first, then A: the record is empty" "$(file "$LOCK")" ""

# bd 56lh: both kept, and the holder the record names is killed (out of
# memory, say). The other drive's holder keeps the lock, so ending the first
# must refuse -- naming the session to end, not the process that is gone.
unattended_fixture
touch "$S/stage.egress.hangs"
# shellcheck disable=SC2016 # expanded by run_interrupted's eval, at the signal
BEFORE_SIG='for ((k = 0; k < 400; k++)); do [[ "$(grep -c . "$S/stages.log" 2>/dev/null)" -ge 2 ]] && break; sleep 0.05; done' \
    run_interrupted session A B --unattended --mode parallel
check "kept pair, A's holder killed: precondition, the run exits 3" "$RC" "3"
pid_a="$(holder_pid A)"
pid_b="$(holder_pid B)"
run_driver status
has "kept pair, both holders live: status gives the record as it is" "$OUT" \
    "Maintenance lock  held by: recovery-os VM session system-recovery-A-2tb pid $pid_a"$'\n'
kill -KILL "$pid_a"
for ((i = 0; i < 200; i++)); do [[ "$(alive "$pid_a")" == gone ]] && break; sleep 0.05; done
printf 'shut off\n' >"$S/states"
printf 'shut off\n' >"$S/domB/states"
run_driver status
has "kept pair, A's holder killed: status names the session that holds the lock" "$OUT" \
    "Maintenance lock  held by: recovery-os VM session system-recovery-B-2tb pid $pid_b (its record names 'recovery-os VM session system-recovery-A-2tb pid $pid_a', which does not hold it)"
run_driver session-end A
check "kept pair, A's holder killed, A ended first: refused" "$RC" "1"
has "kept pair, A's holder killed, A ended first: names the session to end" "$OUT" \
    "is held by: recovery-os VM session system-recovery-B-2tb pid $pid_b"
has "kept pair, A's holder killed, A ended first: and how" "$OUT" "recovery-os-vm.sh session-end system-recovery-B-2tb"
check "kept pair, A's holder killed, A ended first: B's holder untouched" "$(alive "$pid_b")" "alive"
check "kept pair, A's holder killed, A ended first: the lock still held" "$(lock_state)" "held"
lacks "kept pair, A's holder killed, A ended first: nothing detached" "$(events)" "virsh detach"
run_driver session-end B
check "kept pair, A's holder killed, B ended: exit 0" "$RC" "0"
check "kept pair, A's holder killed, B ended: lock free" "$(lock_state)" "free"
run_driver session-end A
check "kept pair, A's holder killed, then A: ended" "$((RC == 0 || RC == 5))" "1"
has "kept pair, A's holder killed, then A: given back" "$(events)" "virsh detach"

# bd 56lh: the first drive's holder will not stop once the record was handed to
# the other's: it keeps the lock too, so the record names it again.
unattended_fixture
touch "$S/stage.egress.hangs" "$S/holder_ignores_term"
# shellcheck disable=SC2016 # expanded by run_interrupted's eval, at the signal
BEFORE_SIG='for ((k = 0; k < 400; k++)); do [[ "$(grep -c . "$S/stages.log" 2>/dev/null)" -ge 2 ]] && break; sleep 0.05; done' \
    run_interrupted session A B --unattended --mode parallel
check "kept pair, A's holder will not stop: precondition, the run exits 3" "$RC" "3"
pid_a="$(holder_pid A)"
pid_b="$(holder_pid B)"
printf 'shut off\n' >"$S/states"
printf 'shut off\n' >"$S/domB/states"
run_driver session-end A
check "kept pair, A's holder will not stop: exit 4" "$RC" "4"
check "kept pair, A's holder will not stop: it still runs" "$(alive "$pid_a")" "alive"
check "kept pair, A's holder will not stop: the record names it again" "$(head -n 1 "$LOCK")" \
    "recovery-os VM session system-recovery-A-2tb pid $pid_a"
kill -KILL "$pid_a" "$pid_b" 2>/dev/null || :

# bd 56lh: a two-drive run's epilogue passes over a kept drive whose recorded
# holder is gone and names the one that lives. The epilogue on its own: in a
# whole run the first holder would have to die between two of its last steps.
fixture
setsid env STUB="$S" REAL_FLOCK="$REAL_FLOCK" DAS_RECOVERY_VM_TEST_ROOT="$T" \
    "$T/bin/btrdasd" recovery-os hold-disk --device "$DISK_B" </dev/null >"$S/stray.out" 2>&1 &
stray=$!
for ((i = 0; i < 200; i++)); do grep -q '^held ' "$S/stray.out" 2>/dev/null && break; sleep 0.05; done
mkdir -p "$STATE"
printf '999999999\n%s\n' "$DISK_A" >"$STATE/system-recovery-A-2tb.holder"
printf '%s\n%s\n' "$stray" "$DISK_B" >"$STATE/system-recovery-B-2tb.holder"
RC=0
# shellcheck disable=SC2016 # expanded by the inner shell
OUT="$(DAS_RECOVERY_VM_TEST_ROOT="$T" bash -c 'source "$1"
    PAIR_DONE=true PAIR_KEPT=true PAIR_RCS=(3 3) PAIR_LABELS=(system-recovery-A-2tb system-recovery-B-2tb)
    (exit 3) || pair_on_exit' _ "$DRIVER" 2>&1)" || RC=$?
check "epilogue, the first holder gone: the run's status kept" "$RC" "3"
check "epilogue, the first holder gone: the record names the one that lives" "$(head -n 1 "$LOCK")" \
    "recovery-os VM session system-recovery-B-2tb pid $stray"
kill -TERM "$stray" 2>/dev/null || :
wait "$stray" 2>/dev/null || :

# A live holder WITHOUT the lock open is never named for it: another job
# holds the lock, its record says who, dead pid or not.
fixture
setsid env STUB="$S" REAL_FLOCK="$REAL_FLOCK" DAS_RECOVERY_VM_TEST_ROOT="$T" \
    "$T/bin/btrdasd" recovery-os hold-disk --device "$DISK_B" </dev/null >"$S/stray.out" 2>&1 &
stray=$!
for ((i = 0; i < 200; i++)); do grep -q '^held ' "$S/stray.out" 2>/dev/null && break; sleep 0.05; done
mkdir -p "$STATE"
printf '%s\n%s\n' "$stray" "$DISK_B" >"$STATE/system-recovery-B-2tb.holder"
start_blocker
printf 'backup-run.sh pid 999999999\n' >"$LOCK"
run_driver status
has "a holder without the lock: status gives the record as it is" "$OUT" "Maintenance lock  held by: backup-run.sh pid 999999999"$'\n'
stop_blocker
kill -TERM "$stray" 2>/dev/null || :
wait "$stray" 2>/dev/null || :
rm -f "${STATE:?}/system-recovery-B-2tb.holder"

# ...but only a holder that has the lock open is handed the record: a live
# holder without it (started by hand, or left behind by a run whose lock went
# with it) holds nothing, and naming it would name the wrong process.
fixture
printf 'running\n' >"$S/states.running"
run_interrupted session A
check "kept, beside a holder without the lock: exit 3" "$RC" "3"
setsid env STUB="$S" REAL_FLOCK="$REAL_FLOCK" DAS_RECOVERY_VM_TEST_ROOT="$T" \
    "$T/bin/btrdasd" recovery-os hold-disk --device "$DISK_B" </dev/null >"$S/stray.out" 2>&1 &
stray=$!
for ((i = 0; i < 200; i++)); do grep -q '^held ' "$S/stray.out" 2>/dev/null && break; sleep 0.05; done
check "holder without the lock: precondition, it holds the disk" "$(alive "$stray")" "alive"
printf '%s\n%s\n' "$stray" "$DISK_B" >"$STATE/system-recovery-B-2tb.holder"
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "holder without the lock, A ended: exit 0" "$RC" "0"
check "holder without the lock, A ended: lock free" "$(lock_state)" "free"
check "holder without the lock, A ended: the record is emptied, never handed to it" "$(file "$LOCK")" ""
kill -TERM "$stray" 2>/dev/null || :
wait "$stray" 2>/dev/null || :
rm -f "${STATE:?}/system-recovery-B-2tb.holder"

# --wait-lock is the run's, never its drives': a drive given it would wait on
# the run's own lock, then refuse (final review M19).
for mode in sequential parallel; do
    unattended_fixture
    run_driver session A B --unattended --mode "$mode" --wait-lock 2
    check "both, $mode, --wait-lock: exit 0" "$RC" "0"
    lacks "both, $mode, --wait-lock: no drive waited on the run's own lock" "$OUT" "waiting for the DAS maintenance lock"
    check "both, $mode, --wait-lock: two history lines" "$(jq -r '.mode' "$H" | sort | uniq -c | tr -s ' ')" " 2 $mode"
done

fixture
run_driver session A system-recovery-A-2tb
check "both, the same drive twice: refused" "$RC" "1"
has "both, the same drive twice: says so" "$OUT" "are the same drive"
fixture
start_blocker
run_driver session A B
stop_blocker
check "both, the lock held by another job: refused" "$RC" "1"
check "both, the lock held: neither drive started" "$(file "$S/virsh.calls" | grep -c 'start --paused' || :)" "0"
fixture
DAS_RECOVERY_VM_LOCK_FD=9 run_driver session A
check "a drive's session with a descriptor that is not the lock: refused" "$RC" "1"
has "...says so" "$OUT" "is not an open descriptor of"
fixture
DAS_RECOVERY_VM_MODE=parallel run_driver session A
check "DAS_RECOVERY_VM_MODE without the run's lock: a usage error" "$RC" "2"

echo "--- the test hatch, a loop per drive (DAS_RECOVERY_VM_TEST_LOOPS, bd ofv7)"
# Two loop devices over two files, and the hatch's own boot record.
LABEL_A=system-recovery-A-2tb
LABEL_B=system-recovery-B-2tb
loops_fixture() {
    local n
    unattended_fixture
    for n in 7 8; do
        : >"$T/dev/loop$n"
        : >"$T/dev/loop${n}p2"
        echo "block special file:7" >"$S/stat.loop$n"
        echo loop >"$S/lsblk.type.loop$n"
        mkdir -p "$T/sys/block/loop$n/loop"
        : >"$T/drive$n.img"
        echo "$T/drive$n.img" >"$T/sys/block/loop$n/loop/backing_file"
    done
    mkdir -p "$T/hatch"
    cp "$STATE_FILE" "$T/hatch/recovery-os.json"
    OS_STATE="$T/hatch/recovery-os.json"
    LOOPS="$LABEL_A=$T/dev/loop7 $LABEL_B=$T/dev/loop8"
}
run_loops() {
    DRIVER_EXTRA_ENV=("DAS_RECOVERY_VM_TEST_LOOPS=$LOOPS")
    run_driver "$@"
    unset DRIVER_EXTRA_ENV
}
# Refused before any drive, real or loop, is claimed or attached: $1 the case,
# $2 what it says.
loops_refused() {
    check "loops, $1: refused" "$RC" "1"
    has "loops, $1: says why" "$OUT" "$2"
    check "loops, $1: nothing held" "$(file "$S/holder.calls")" ""
    check "loops, $1: nothing attached" "$(file "$S/attach.log")$(file "$S/domB/attach.log")" ""
}
for mode in sequential parallel; do
    loops_fixture
    run_loops session "$LABEL_A" "$LABEL_B" --unattended --mode "$mode"
    check "loops, both, $mode: exit 0" "$RC" "0"
    check "loops, both, $mode: each loop claimed, no drive" "$(sort "$S/holder.calls")" "hold-disk $T/dev/loop7
hold-disk $T/dev/loop8"
    has "loops, both, $mode: A's VM is lent A's loop" "$(file "$S/attach.log")" "<source dev='$T/dev/loop7'/>"
    lacks "loops, both, $mode: and not B's" "$(file "$S/attach.log")" "loop8"
    has "loops, both, $mode: B's VM is lent B's loop" "$(file "$S/domB/attach.log")" "<source dev='$T/dev/loop8'/>"
    lacks "loops, both, $mode: and not A's" "$(file "$S/domB/attach.log")" "loop7"
    check "loops, both, $mode: the session times kept beside the hatch's record" \
        "$(cut -d' ' -f1 "$T/hatch/recovery-os-vm-sessions" | sort -u | tr '\n' ' ')" "$LABEL_A $LABEL_B "
    check "loops, both, $mode: the usual session times and history untouched" "$(file "$SESSIONS")$(file "$H")" ""
done
loops_fixture
run_loops session "$LABEL_B" --dry-run
check "loops, one drive: exit 0" "$RC" "0"
check "loops, one drive: its own loop" "$(file "$S/holder.calls")" "hold-disk $T/dev/loop8"

# One file is never lent to both drives, however it is named twice.
loops_fixture
LOOPS="$LABEL_A=$T/dev/loop7 $LABEL_B=$T/dev/loop7"
run_loops session "$LABEL_A" "$LABEL_B" --unattended
loops_refused "one loop for both drives" "one file is never lent to two drives"
check "loops, one loop for both drives: before the lock" "$(file "$S/flock.calls")" ""
loops_fixture
echo "$T/drive7.img" >"$T/sys/block/loop8/loop/backing_file"
run_loops session "$LABEL_A" "$LABEL_B" --unattended --mode parallel
loops_refused "two loops over one file" "one file is never lent to two drives"
loops_fixture
ln -f "$T/drive7.img" "$T/drive8.img"
run_loops session "$LABEL_A" "$LABEL_B" --unattended
loops_refused "two loops over two names of one file" "one file is never lent to two drives"
loops_fixture
LOOPS="$LABEL_A=$T/dev/loop7 $LABEL_B=$T/dev/loop7"
run_loops session "$LABEL_A" --dry-run
loops_refused "one loop for both, a session of one drive" "one file is never lent to two drives"
loops_fixture
LOOP="$T/dev/loop7"
run_driver session "$LABEL_A" "$LABEL_B" --unattended
loops_refused "the one-loop form for a two-drive run" "DAS_RECOVERY_VM_TEST_LOOP lends one loop"
LOOP=""

# Anything the map does not say is refused: never the real drive instead.
loops_fixture
LOOPS="$LABEL_A=$T/dev/loop7"
run_loops session "$LABEL_B" --dry-run
loops_refused "a drive the map does not name" "names no loop for $LABEL_B"
run_loops session "$LABEL_A" "$LABEL_B" --unattended
loops_refused "a two-drive run, one drive not named" "names no loop for $LABEL_B"
LOOPS=""
run_loops session "$LABEL_A" --dry-run
loops_refused "set and empty" "names no loop for $LABEL_A"
LOOPS="$T/dev/loop7"
run_loops session "$LABEL_A" --dry-run
loops_refused "an entry without a label" "is not <label>=<loop device>"
LOOPS="A=$T/dev/loop7"
run_loops session "$LABEL_A" --dry-run
loops_refused "a shorthand in the map" "'A' is no role = \"mirror\" target"
LOOPS="$LABEL_A=$T/dev/loop7 $LABEL_A=$T/dev/loop8"
run_loops session "$LABEL_A" --dry-run
loops_refused "a drive named twice" "names $LABEL_A twice"
LOOPS="$LABEL_A=$T/dev/loop7 $LABEL_B=$DISK_B"
run_loops session "$LABEL_A" --dry-run
loops_refused "another drive's entry is no loop" "is not a loop device"
loops_fixture
run_loops session A --dry-run
loops_refused "a shorthand" "needs the target's full label"
run_loops session A B --unattended
loops_refused "a two-drive run by shorthand" "needs the target's full label"
LOOP="$T/dev/loop7"
run_loops session "$LABEL_A" --dry-run
loops_refused "both forms set" "are both set"
LOOP=""
OS_STATE=""
run_loops session "$LABEL_A" --dry-run
loops_refused "without its own record" "the test hatch needs DAS_RECOVERY_OS_STATE"

echo "--- both drives, sequential: past a 5 only on the first drive's own warnings (decision 9)"
# The classifier, on its own: every cause both ways, and what has none.
judge() {
    # $1 the causes file's content ("-" for no file, "/" for a directory).
    local cf="$T/judge.causes"
    rm -rf -- "${cf:?}"
    case "$1" in
        -) ;;
        /) mkdir -p "$cf" ;;
        *) printf '%s' "$1" >"$cf" ;;
    esac
    JUDGED="$(bash -c 'source "$1" && pair_judge_causes "$2" && printf "STOP=%s|GO=%s" "$PAIR_STOP" "$PAIR_GO"' _ "$DRIVER" "$cf" 2>&1)" || JUDGED="error: $JUDGED"
}
for c in guard-unconfirmed-no report-lines-lost guard-left egress-not-removed dry-run-override package-cdrom-left; do
    judge "$c"$'\n'
    matches "decision 9, $c alone: goes on" "$JUDGED" "^STOP=\|GO=.+"
    judge "$c"$'\n'"scan-failed"$'\n'
    matches "decision 9, $c beside a host cause: stops" "$JUDGED" "^STOP=the btrfs device scan failed\|"
done
for c in claim-lost reenumerated mounted-after mount-unknown scan-failed clock-gap reset-watch-stopped; do
    judge "$c"$'\n'
    matches "decision 9, $c: stops, named" "$JUDGED" "^STOP=[a-z].+\|GO=$"
    lacks "decision 9, $c: never an unclassified one" "$JUDGED" "unclassified"
done
for c in boot-override unmaskable-units reporter-silent something-new; do
    judge "$c"$'\n'
    has "decision 9, $c (unclassified): stops" "$JUDGED" "STOP=an unclassified cause ($c)"
done
judge ""
has "decision 9, exit 5 with no cause recorded: stops" "$JUDGED" "STOP=no cause was recorded|"
judge "-"
has "decision 9, no causes file: stops" "$JUDGED" "STOP=its causes cannot be read"
judge "/"
has "decision 9, causes not a file: stops" "$JUDGED" "STOP=its causes cannot be read"
judge $'guard-left\nNOT A WORD\n'
has "decision 9, a garbled cause: stops" "$JUDGED" "STOP=a cause that cannot be read|"

# The whole run: a first drive's 5 on a dry-run override goes on to B...
fixture
write_state 3 "$(record_json system-recovery-A-2tb no $((9 * 86400)))" "$(record_json system-recovery-B-2tb no)"
run_driver session A B --dry-run --accept-boot-record-risk
check "decision 9, A's 5 on a dry-run override: exit 5" "$RC" "5"
has "decision 9, A's own warning: B is started" "$OUT" "DRIVE system-recovery-B-2tb 0"
has "decision 9, A's own warning: says it went on, and past what" "$OUT" "exited 5 on warnings of its own session only (a dry run with --accept-boot-record-risk)"
has "decision 9, A's own warning: the closing lines say so" "$OUT" "exit 5, went on past: a dry run with --accept-boot-record-risk"
check "decision 9: no causes file left behind" "$(find "$STATE" -name '*.exit5*' 2>/dev/null | wc -l)" "0"

# ...one on a failed device scan stops it, and says which cause did.
unattended_fixture
touch "$S/scan_fail"
run_driver session A B --unattended --mode sequential
check "decision 9, A's 5 on a failed scan: exit 5" "$RC" "5"
has "decision 9, a host cause: B not started" "$OUT" "DRIVE system-recovery-B-2tb skipped"
lacks "decision 9, a host cause: B's domain never started" "$(file "$S/domB/events")" "virsh start"
has "decision 9, a host cause: names it" "$OUT" "is not started: system-recovery-A-2tb exited 5 -- the btrfs device scan failed"
has "decision 9, a host cause: the closing lines name it" "$OUT" "skipped: system-recovery-A-2tb exited 5 -- the btrfs device scan failed"
check "decision 9, a host cause: lock free" "$(lock_state)" "free"

echo "--- the console bridge (decision 2): one user, one connection, the session only"
console_fixture() {
    fixture
    mkdir -p "$STATE" "$T/var/lib/libvirt/qemu/domain-1-x"
    python3 -c 'import socket,sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' "$T/var/lib/libvirt/qemu/domain-1-x/vnc.sock"
    setsid env STUB="$S" REAL_FLOCK="$REAL_FLOCK" DAS_RECOVERY_VM_TEST_ROOT="$T" \
        "$T/bin/btrdasd" recovery-os hold-disk --device "$DISK_A" </dev/null >"$S/old.out" 2>&1 &
    cholder=$!
    for ((i = 0; i < 200; i++)); do grep -q '^held ' "$S/old.out" 2>/dev/null && break; sleep 0.05; done
    printf '%s\n%s\n' "$cholder" "$DISK_A" >"$STATE/system-recovery-A-2tb.holder"
    printf 'running\n' >"$S/states"
    printf "<domain>\n  <name>recovery-os-updater-system-recovery-A-2tb</name>\n  <devices>\n    <graphics type='vnc' socket='/var/lib/libvirt/qemu/domain-1-x/vnc.sock'>\n      <listen type='socket' socket='/var/lib/libvirt/qemu/domain-1-x/vnc.sock'/>\n    </graphics>\n  </devices>\n</domain>\n" >"$S/defined.xml"
}
me=$(id -u)
console_fixture
run_driver console-socket A "$me"
check "console: exit 0" "$RC" "0"
sock=$(driver_env bash "$DRIVER" console-socket A "$me" 2>/dev/null) || sock=""
matches "console: prints only the socket's path on stdout" "$sock" "^$STATE/console-system-recovery-A-2tb-[A-Za-z0-9]+/vnc\.sock$"
check "console: the socket is the user's, 0600" "$(stat -c '%u %a %F' "$sock" 2>/dev/null)" "$me 600 socket"
check "console: in a directory of root's (the runner's), 0711 -- never the user's" "$(stat -c '%u %a' "$(dirname "$sock")" 2>/dev/null)" "$(id -u) 711"
has "console: the socket's mode asked of socat" "$(tail -n 1 "$S/socat.calls")" ",mode=600,"
has "console: the socket's user asked of socat" "$(tail -n 1 "$S/socat.calls")" ",user=$me,"
check "console: the state directory can be passed through, not listed" "$(stat -c %a "$STATE")" "711"
has "console: proxied to libvirt's VNC socket" "$(file "$S/socat.calls")" "UNIX-CONNECT:$T/var/lib/libvirt/qemu/domain-1-x/vnc.sock"
has "console: one connection (no fork)" "$(tail -n 1 "$S/socat.calls")" "UNIX-LISTEN:$sock,mode=600,user=$me"
lacks "console: never forks" "$(file "$S/socat.calls")" "fork"
check "console: a new bridge replaced the old one" "$(find "$STATE" -mindepth 1 -maxdepth 1 -type d -name 'console-system-recovery-A-2tb-*' | wc -l)" "1"
bpid=$(head -n 1 "$STATE/system-recovery-A-2tb.console")
printf 'shut off\n' >"$S/states"
run_driver session-end A
check "console: session-end exit 0" "$RC" "0"
check "console: removed with the give-back" "$(find "$STATE" -mindepth 1 -maxdepth 1 -name 'console-*' 2>/dev/null | wc -l)" "0"
check "console: its process ended" "$([[ -d "/proc/$bpid" ]] && grep -q socat "/proc/$bpid/cmdline" 2>/dev/null && echo running || echo gone)" "gone"
check "console: its record gone" "$([[ -e "$STATE/system-recovery-A-2tb.console" ]] && echo left || echo gone)" "gone"
kill "$cholder" 2>/dev/null || :
wait "$cholder" 2>/dev/null || :

fixture
run_driver console-socket A "$me"
check "console, no session: refused" "$RC" "1"
has "console, no session: says so" "$OUT" "no session of system-recovery-A-2tb is running"
console_fixture
run_driver console-socket A root-please
check "console, a user that is no number: refused" "$RC" "1"
run_driver console-socket A 4294967290
check "console, a user that does not exist: refused" "$RC" "1"
has "console, a user that does not exist: says so" "$OUT" "no user has the id 4294967290"
printf 'paused\n' >"$S/states"
run_driver console-socket A "$me"
check "console, the domain not running: refused" "$RC" "1"
printf 'running\n' >"$S/states"
touch "$S/socat_fail"
run_driver console-socket A "$me"
check "console, socat fails: refused" "$RC" "1"
check "console, socat fails: nothing left" "$(find "$STATE" -mindepth 1 -maxdepth 1 -name 'console-*' 2>/dev/null | wc -l)" "0"
mkdir -p "$T/nosocat"
for t in bash env timeout readlink dirname basename cat head tr; do ln -sf "$(command -v "$t")" "$T/nosocat/$t"; done
cp "$T/bin/id" "$T/nosocat/id"
DRIVER_PATH="$T/nosocat" run_driver console-socket A "$me"
check "console, no socat: refused" "$RC" "1"
has "console, no socat: says so" "$OUT" "socat is not installed"
kill "$cholder" 2>/dev/null || :
wait "$cholder" 2>/dev/null || :

echo "--- a probe that could not run is asked again, never read as the step's end (ea3u)"
unattended_fixture
echo 2 >"$S/stage.upgrade.probe_garbage"
echo 4 >"$S/stage.upgrade.polls"
run_driver session A --unattended
check "probe garbage, then answers: exit 0" "$RC" "0"
check "probe garbage, then answers: every step ran" "$(tr '\n' ' ' <"$S/stages.log")" "$STEPS "
has "probe garbage, then answers: the step's output still read" "$OUT" "OUTPUT system-recovery-A-2tb upgrade did upgrade"
lacks "probe garbage, then answers: never 'stopped at'" "$OUT" "stopped at"
lacks "probe garbage, then answers: the complaint is not a status" "$OUT" "exit status /bin/sh"
unattended_fixture
echo 2 >"$S/stage.upgrade.probe_garbage"
touch "$S/stage.upgrade.probe_garbage_rc"
echo 4 >"$S/stage.upgrade.polls"
run_driver session A --unattended
check "probe garbage where the status goes: exit 0" "$RC" "0"
lacks "probe garbage where the status goes: never a status" "$OUT" "exit status /bin/sh"
# ...and a probe that never comes back readable ends the step after the grace, as a silent agent does -- never as a status.
unattended_fixture
echo 999 >"$S/stage.upgrade.probe_garbage"
DAS_RECOVERY_VM_AGENT_GRACE_SECS=1 run_driver session A --unattended
check "probe garbage past the grace: exit 7" "$RC" "7"
has "probe garbage past the grace: says what it could not read" "$OUT" "upgrade fail no readable answer about it for"
has "probe garbage past the grace: ...and the answer" "$OUT" "the probe's answer is no exit status: /bin/sh: line 1: head: command not found"
lacks "probe garbage past the grace: never a status" "$OUT" "exit status /bin/sh"
check "probe garbage past the grace: stopped at upgrade" "$(jq -r '.stopped_at' "$T/var/lib/das-backup/recovery-os-vm-history.jsonl")" "upgrade"
# The counter-control: a numeric status from the runner is still the step's end.
unattended_fixture
echo 1 >"$S/stage.upgrade.probe_garbage"
echo 3 >"$S/stage.upgrade.rc"
echo 3 >"$S/stage.upgrade.polls"
run_driver session A --unattended
check "probe garbage, then a real status 3: exit 7" "$RC" "7"
has "probe garbage, then a real status 3: that status" "$OUT" "PROGRESS system-recovery-A-2tb upgrade fail exit status 3"

echo "--- a step's looks: soon at first, then every interval (bd xmbl)"
# The driver's own waits, by step, in place of the time they take: a sleep
# that logs what the driver asked for and hardly sleeps. Every other sleep (a
# stub's, the driver's 0.x s ones) is the real one.
log_waits() {
    cat >"$T/bin/sleep" <<'SLEEP'
#!/bin/bash
if [[ "$1" != 0.? && -s "$STUB/stages.log" && "$(tr '\0' '\n' <"/proc/$PPID/cmdline" | sed -n 2p)" == */recovery-os-vm.sh ]]; then
    printf '%s %s %s\n' "$(tail -n 1 "$STUB/stages.log")" "$1" "$(grep -c domstate "$STUB/virsh.calls")" >>"$STUB/waits"
    exec /usr/bin/sleep 0.02
fi
exec /usr/bin/sleep "$@"
SLEEP
    chmod +x "$T/bin/sleep"
}
waits_of() { awk -v s="$1" '$1 == s { printf "%s ", $2 }' "$S/waits"; }
unattended_fixture
log_waits
for step in $STEPS; do echo 1 >"$S/stage.$step.polls"; done
echo 9 >"$S/stage.keyrings.polls"
: >"$S/stage.keyrings.out"
echo 9 >"$S/stage.upgrade.polls"
POLL=5 run_driver session A --unattended
check "short and long steps: exit 0" "$RC" "0"
check "a step over at the first look: one short wait, its output read with its end" "$(waits_of snapshot)" "0.500 "
has "a step over at the first look: its output" "$OUT" "OUTPUT system-recovery-A-2tb snapshot did snapshot"
has "a step over at the first look: its last line in its end" "$OUT" "PROGRESS system-recovery-A-2tb snapshot ok did snapshot"
check "a long step: the waits grow to the interval, on its beat, and stay there" "$(waits_of upgrade)" "0.500 1.500 3.000 5 5 5 5 5 5 "
check "a long step that prints nothing: the same" "$(waits_of keyrings)" "0.500 1.500 3.000 5 5 5 5 5 5 "
# The claim, the guard and the domain's state are looked at after every wait, a short one too.
check "every wait is followed by a look at the domain before the next" \
    "$(awk '$1 == "upgrade" { if (seen && $3 <= last) bad++; seen = 1; last = $3 } END { print bad + 0 }' "$S/waits")" "0"
# More than one probe carries (64 KiB): a step that has ended is read to its end.
unattended_fixture
log_waits
echo 1 >"$S/stage.snapshot.polls"
{ for ((i = 0; i < 1400; i++)); do printf 'line %04d %s\n' "$i" "........................................"; done; echo "the very last line"; } >"$S/stage.snapshot.out"
POLL=5 run_driver session A --unattended
check "over at the first look with more than a probe carries: exit 0" "$RC" "0"
has "over at the first look with more than a probe carries: read to its end" "$OUT" "PROGRESS system-recovery-A-2tb snapshot ok the very last line"
check "over at the first look with more than a probe carries: every line" "$(grep -c '^OUTPUT system-recovery-A-2tb snapshot line ' <<<"$OUT")" "1400"
# The refusing direction, inside the short waits: a recovery OS that powers
# off, a guard that fails, a claim lost -- each found at the first look.
unattended_fixture
log_waits
touch "$S/stage.snapshot.hangs" "$S/stage.snapshot.powers_off"
POLL=5 run_driver session A --unattended
check "powered off during the first short wait: exit 7" "$RC" "7"
has "powered off during the first short wait: said" "$OUT" "PROGRESS system-recovery-A-2tb snapshot fail the recovery OS powered off by itself"
check "powered off during the first short wait: seen at the first look" "$(waits_of snapshot)" "0.500 "
unattended_fixture may
log_waits
touch "$S/stage.snapshot.hangs" "$S/stage.snapshot.breaks_guard"
printf 'shut off\n' >"$S/states.after_shutdown"
POLL=5 run_driver session A --unattended
check "the guard fails during the first short wait, may: exit 6" "$RC" "6"
has "the guard fails during the first short wait: the step stopped" "$OUT" "PROGRESS system-recovery-A-2tb snapshot fail the session guard did not confirm"
unattended_fixture
log_waits
touch "$S/stage.snapshot.kills_holder"
echo 1 >"$S/stage.snapshot.polls"
POLL=5 run_driver session A --unattended
check "the claim lost during the first short wait: claimed again (exit 5)" "$RC" "5"
check "the claim lost during the first short wait: seen before the step's end" \
    "$([[ "$OUT" == *"claiming it again"*"snapshot ok"* ]] && echo yes || echo no)" "yes"
# An agent gone silent: the step ends after the same grace, on the clock.
unattended_fixture
echo 999 >"$S/stage.snapshot.probe_garbage"
DAS_RECOVERY_VM_AGENT_GRACE_SECS=2 POLL=1 run_driver session A --unattended
check "no readable answer, growing waits: exit 7 after the grace" "$RC" "7"
matches "no readable answer, growing waits: never before it" "$OUT" "snapshot fail no readable answer about it for 0h 00m 0[2-9]s"

echo "--- the unit around a session: never one cachyos-sentinel would run again (01ne)"
fixture
run_driver session A --dry-run
check "a login session's scope: the dry run goes on" "$RC" "0"
lacks "a login session's scope: no unit looked up" "$(file "$S/systemctl.calls")" "show"
U=das-recovery-os-update-system-recovery-A-2tb.service
cgroup "/system.slice/$U"
printf 'MainPID=@DRIVER@\nSuccessExitStatus=1 3 4 5 6 7\nRestart=no\n' >"$S/unit.show.$U"
run_driver session A --dry-run
check "the generated unit's shape: goes on" "$RC" "0"
has "the generated unit's shape: looked up" "$(file "$S/systemctl.calls")" "show -p MainPID -p SuccessExitStatus -p Restart -- $U"
printf 'MainPID=@DRIVER@\nSuccessExitStatus=1 3 4 5 6 7 SIGTERM\nRestart=no\n' >"$S/unit.show.$U"
run_driver session A --dry-run
check "a unit that also counts a signal: goes on" "$RC" "0"
U=das-recovery-os-manual-B-1301.service
cgroup "/system.slice/$U"
printf 'MainPID=@DRIVER@\nSuccessExitStatus=\nRestart=no\n' >"$S/unit.show.$U"
: >"$S/flock.calls" # the dry runs above tried the lock
run_driver session A --dry-run
check "an ad-hoc unit with no SuccessExitStatus: refused" "$RC" "1"
has "an ad-hoc unit with no SuccessExitStatus: the unit and the codes" "$OUT" "main process of $U, which counts a session that exits 1 3 4 5 6 7 as a failed unit (SuccessExitStatus=nothing)"
has "an ad-hoc unit with no SuccessExitStatus: why" "$OUT" "cachyos-sentinel restarts failed units"
has "an ad-hoc unit with no SuccessExitStatus: the way" "$OUT" "--detach"
check "an ad-hoc unit with no SuccessExitStatus: nothing taken" "$(file "$S/flock.calls")" ""
lacks "an ad-hoc unit with no SuccessExitStatus: no preflight" "$OUT" "PROGRESS"
printf 'MainPID=@DRIVER@\nSuccessExitStatus=3 5\nRestart=no\n' >"$S/unit.show.$U"
run_driver session A --dry-run
check "a unit missing some codes: refused" "$RC" "1"
has "a unit missing some codes: names the missing ones" "$OUT" "exits 1 4 6 7 as a failed unit (SuccessExitStatus=3 5)"
printf 'MainPID=@DRIVER@\nSuccessExitStatus=1 3 4 5 6 7\nRestart=on-failure\n' >"$S/unit.show.$U"
run_driver session A --dry-run
check "a unit with Restart=: refused" "$RC" "1"
has "a unit with Restart=: says so" "$OUT" "has Restart=on-failure: systemd itself would run the session again"
printf 'MainPID=1\nSuccessExitStatus=\nRestart=always\n' >"$S/unit.show.$U"
run_driver session A --dry-run
check "a child of a unit (the helper's job), not its main process: goes on" "$RC" "0"
touch "$S/systemctl_show_fail"
run_driver session A --dry-run
check "the unit cannot be read: refused" "$RC" "1"
has "the unit cannot be read: says so" "$OUT" "its properties cannot be read (systemctl said: Failed to get properties"
rm "${S:?}/systemctl_show_fail" "${T:?}/proc/self/cgroup"
run_driver session A --dry-run
check "the cgroup cannot be read: refused" "$RC" "1"
has "the cgroup cannot be read: says so" "$OUT" "cannot read $T/proc/self/cgroup"

echo "--- session --detach: the session in a unit no outcome of it leaves failed"
fixture
run_driver session A --unattended --detach
check "detach: exit 0" "$RC" "0"
call=$(grep -v -- '--scope' "$S/systemd-run.calls" | tail -n 1)
has "detach: a transient unit named for the drive" "$call" "--unit=das-recovery-os-session-A-"
has "detach: every outcome counts as success" "$call" "--property=SuccessExitStatus=1 3 4 5 6 7"
has "detach: systemd never restarts it" "$call" "--property=Restart=no"
has "detach: collected when it ends" "$call" "--collect"
has "detach: runs this script's session" "$call" " -- $(readlink -f "$DRIVER") session A --unattended"
lacks "detach: --detach is not passed on" "${call##* -- }" "--detach"
has "detach: this environment's DAS_RECOVERY_* settings go with it" "$call" "--setenv=DAS_RECOVERY_VM_POLL_SECS=0.05"
has "detach: prints the unit" "$OUT" "session started as das-recovery-os-session-A-"
lacks "detach: no session ran here" "$OUT" "PROGRESS"
check "detach: nothing taken here" "$(file "$S/flock.calls")" ""
run_driver session A B --unattended --detach
has "detach, both drives: named for both" "$(grep -v -- '--scope' "$S/systemd-run.calls" | tail -n 1)" "--unit=das-recovery-os-session-A-B-"
run_driver session A --dry-run --detach
check "detach with --dry-run: exit 2" "$RC" "2"
has "detach with --dry-run: said why" "$OUT" "--detach has no meaning with --dry-run"
touch "$S/systemd_run_detach_fail"
run_driver session A --unattended --detach
check "detach, systemd-run fails: refused" "$RC" "1"
has "detach, systemd-run fails: says so" "$OUT" "systemd-run could not start the session's unit"
rm "${S:?}/systemd_run_detach_fail" "${T:?}/bin/systemd-run"
DRIVER_PATH="$(minimal_path)" run_driver session A --unattended --detach
check "detach, no systemd-run: refused" "$RC" "1"
has "detach, no systemd-run: says so" "$OUT" "systemd-run is not available: --detach"

echo "--- the egress step waits for the recovery OS's network before judging (slu9)"
# The step's script as the driver generates it, run here against a stub curl:
# the guest agent answers before NetworkManager has a lease (A, 2026-10-12:
# the step was dispatched 0.5 s before the NIC began activating).
curl_stub() { # <n>: a curl that cannot resolve n times, then answers as the direct path
    mkdir -p "$T/curlstub"
    printf '%s\n' "$1" >"$T/curlstub/fail_first"
    : >"$T/curlstub/calls"
    cat >"$T/curlstub/curl" <<'EOF'
#!/bin/bash
d=$(dirname "$0"); echo "$*" >>"$d/calls"
if (($(wc -l <"$d/calls") <= $(cat "$d/fail_first"))); then echo "curl: (6) Could not resolve host: api.ipify.org" >&2; exit 6; fi
case "$*" in *ipify*) echo 203.0.113.7 ;; *ipinfo*) echo "AS64500 Example ISP" ;; esac
EOF
    chmod +x "$T/curlstub/curl"
}
run_egress_script() { # runs the captured step script; OUT and RC as run_driver
    RC=0
    OUT="$(PATH="$T/curlstub:$PATH" sh "$S/stage.egress.sh" 2>&1)" || RC=$?
}
unattended_fixture
DAS_RECOVERY_VM_NET_SECS=30 run_driver session A --unattended
check "egress wait: the driver still runs every step" "$(tr '\n' ' ' <"$S/stages.log")" "$STEPS "
has "egress wait: the budget goes into the step" "$(file "$S/stage.egress.sh")" "net_secs=30"
has "egress wait: at the driver's pace" "$(file "$S/stage.egress.sh")" "pace=0.05"
curl_stub 2
run_egress_script
check "egress wait, network up on the third try: exit 0" "$RC" "0"
has "egress wait, network up on the third try: said it waited" "$OUT" "waiting for the recovery OS's network (up to 30s): curl: (6) Could not resolve host: api.ipify.org"
has "egress wait, network up on the third try: then judged" "$OUT" "egress is direct (AS64500)"
check "egress wait, network up on the third try: two refusals, the address, the owner" "$(wc -l <"$T/curlstub/calls")" "4"
curl_stub 0
run_egress_script
check "egress wait, network up at once: exit 0" "$RC" "0"
lacks "egress wait, network up at once: never waited" "$OUT" "waiting for the recovery OS's network"
has "egress wait, network up at once: judged" "$OUT" "egress is direct (AS64500)"

echo "--- a NIC without a carrier: the host toggles its link once, before the egress step (bd z9zf)"
before_egress() { [[ "$OUT" == *"$1"*"PROGRESS system-recovery-A-2tb egress start"* ]] && echo yes || echo no; }
unattended_fixture
run_driver session A --unattended
check "carrier up: exit 0" "$RC" "0"
check "carrier up: looked" "$([[ -s "$S/carrier.probes" ]] && echo yes || echo no)" "yes"
check "carrier up: the link never touched" "$(file "$S/setlink.calls")" ""
lacks "carrier up: nothing said" "$OUT" "no carrier"
unattended_fixture
echo "enp1s0 0" >"$S/guest.carrier"
touch "$S/setlink.fixes"
DAS_RECOVERY_VM_CARRIER_SECS=1 DAS_RECOVERY_VM_NET_SECS=30 run_driver session A --unattended
check "no carrier, the toggle brings it: exit 0" "$RC" "0"
check "no carrier, the toggle brings it: down, then up, by the domain's MAC" "$(sed 's/ [^ ]*:[^ ]*:[^ ]* / MAC /' "$S/setlink.calls" | tr '\n' '|')" "recovery-os-updater-system-recovery-A-2tb MAC down|recovery-os-updater-system-recovery-A-2tb MAC up|"
has "no carrier, the toggle brings it: said why" "$OUT" "the recovery OS's NIC has had no carrier for 0h 00m 01s (enp1s0 0): toggling its link from the host, once"
has "no carrier, the toggle brings it: said it worked" "$OUT" "has a carrier after the toggle"
check "no carrier, the toggle brings it: before the egress step" "$(before_egress "toggling its link")" "yes"
check "no carrier, the toggle brings it: every step" "$(tr '\n' ' ' <"$S/stages.log")" "$STEPS "
unattended_fixture
echo "enp1s0 0" >"$S/guest.carrier"
DAS_RECOVERY_VM_CARRIER_SECS=1 DAS_RECOVERY_VM_NET_SECS=3 run_driver session A --unattended
check "no carrier ever: toggled once, not again" "$(wc -l <"$S/setlink.calls")" "2"
check "no carrier ever: the egress step still judges" "$(head -n 1 "$S/stages.log")" "egress"
lacks "no carrier ever: never claims it worked" "$OUT" "has a carrier after the toggle"
unattended_fixture
echo "enp1s0 down" >"$S/guest.carrier"
DAS_RECOVERY_VM_CARRIER_SECS=1 DAS_RECOVERY_VM_NET_SECS=3 run_driver session A --unattended
check "an interface that is down: counts as no carrier" "$(wc -l <"$S/setlink.calls")" "2"
unattended_fixture
: >"$S/guest.carrier"
DAS_RECOVERY_VM_CARRIER_SECS=1 DAS_RECOVERY_VM_NET_SECS=3 run_driver session A --unattended
check "no NIC yet: nothing toggled" "$(file "$S/setlink.calls")" ""
check "no NIC yet: the egress step still runs" "$(head -n 1 "$S/stages.log")" "egress"
unattended_fixture
printf 'enp1s0 0\nenp2s0 1\n' >"$S/guest.carrier"
DAS_RECOVERY_VM_CARRIER_SECS=1 DAS_RECOVERY_VM_NET_SECS=3 run_driver session A --unattended
check "two NICs, one with a carrier: nothing toggled" "$(file "$S/setlink.calls")" ""
unattended_fixture
echo "enp1s0 0" >"$S/guest.carrier"
touch "$S/setlink.fails"
DAS_RECOVERY_VM_CARRIER_SECS=1 DAS_RECOVERY_VM_NET_SECS=3 run_driver session A --unattended
has "the toggle refused: says so" "$OUT" "the link toggle failed; the egress step judges the network as it is"
check "the toggle refused: the link asked up again, never left down" "$(tail -n 1 "$S/setlink.calls" | awk '{print $NF}')" "up"
check "the toggle refused: the egress step still runs" "$(head -n 1 "$S/stages.log")" "egress"
fixture
DAS_RECOVERY_VM_CARRIER_SECS=0 run_driver status
check "carrier knob 0: usage" "$RC" "2"
has "carrier knob 0: says which" "$OUT" "_NET_SECS and _CARRIER_SECS take numbers above 0"

echo "--- the egress org: the variable, else config.toml's, never a built-in ISP (bd 6pd3)"
unattended_fixture
DAS_RECOVERY_VM_EGRESS_ORG=AS64511 run_driver session A --unattended
has "egress org: the variable beats config.toml's" "$(file "$S/stage.egress.sh")" "want=AS64511"
EGRESS_CFG=
unattended_fixture
run_driver session A --unattended
has "egress org unset: the step is given none" "$(file "$S/stage.egress.sh")" "want="$'\n'
curl_stub 0
run_egress_script
check "egress org unset: the step refuses (exit 3)" "$RC" "3"
has "egress org unset: says how to set it" "$OUT" "no egress org is configured: set egress_org under [recovery_os] in config.toml"
check "egress org unset: never asks who the address belongs to" "$(file "$T/curlstub/calls")" ""
EGRESS_CFG='AS64500;reboot'
unattended_fixture
run_driver session A --unattended
check "egress org from config.toml with a ';': refused (exit 1)" "$RC" "1"
has "egress org from config.toml with a ';': says which setting" "$OUT" "[recovery_os].egress_org in"
lacks "egress org from config.toml with a ';': nothing booted" "$(events)" "virsh start"
unset EGRESS_CFG
unattended_fixture
# A 2 s budget, not 1: the step measures whole seconds, so a tick of the
# clock between its start and its first look ends a 1 s budget after one ask
# (CI, 2026-10-12); two seconds cannot pass in under one.
DAS_RECOVERY_VM_NET_SECS=2 run_driver session A --unattended
curl_stub 1000
before=$SECONDS
run_egress_script
check "egress wait, network never up: exit 2" "$RC" "2"
has "egress wait, network never up: says so, with the budget" "$OUT" "cannot read this VM's public address: no answer from api.ipify.org for 2s after the agent answered -- the recovery OS's network may not be up (curl: (6) Could not resolve host: api.ipify.org)"
matches "egress wait, network never up: waited the budget out" "$((SECONDS - before))" "^[1-9][0-9]*$"
matches "egress wait, network never up: asked more than once" "$(wc -l <"$T/curlstub/calls")" "^([2-9]|[1-9][0-9]+)$"
for knob in 0 12x; do
    DAS_RECOVERY_VM_NET_SECS=$knob run_driver status
    check "net knob $knob: a usage error" "$RC" "2"
    has "net knob $knob: says which" "$OUT" "_AGENT_GRACE_SECS, _NET_SECS and _CARRIER_SECS take numbers above 0"
done

echo "--- the repos step: every [cachyos*] repository before [core] and [extra] (1igg)"
# pacman takes a package from the first repository that carries it: [core]
# above [cachyos] moved llvm-libs to 23 while mesa stayed CachyOS's build
# against LLVM 22 -- a dead desktop on both recovery drives (2026-10-07).
run_repos_script() { # <pacman.conf body>: the captured step script against it
    printf '%s\n' "$1" >"$T/pacman.conf"
    RC=0
    OUT="$(PACMAN_CONF="$T/pacman.conf" sh "$S/stage.repos.sh" 2>&1)" || RC=$?
}
GOOD=$'[options]\nHoldPkg = pacman glibc\n\n[cachyos-v3]\nInclude = /etc/pacman.d/cachyos-v3-mirrorlist\n[cachyos-core-v3]\nInclude = /etc/pacman.d/cachyos-v3-mirrorlist\n[cachyos-extra-v3]\nInclude = /etc/pacman.d/cachyos-v3-mirrorlist\n[cachyos]\nInclude = /etc/pacman.d/cachyos-mirrorlist\n\n[core]\nInclude = /etc/pacman.d/mirrorlist\n[extra]\nInclude = /etc/pacman.d/mirrorlist'
BAD=$'[options]\nHoldPkg = pacman glibc\n\n[core]\nInclude = /etc/pacman.d/mirrorlist\n[extra]\nInclude = /etc/pacman.d/mirrorlist\n\n[cachyos-v3]\nInclude = /etc/pacman.d/cachyos-v3-mirrorlist\n[cachyos]\nInclude = /etc/pacman.d/cachyos-mirrorlist'
ARCH=$'[options]\n\n[core]\nInclude = /etc/pacman.d/mirrorlist\n[extra]\nInclude = /etc/pacman.d/mirrorlist'
unattended_fixture
run_driver session A --unattended
check "repos: a step of its own, after egress, before the snapshot" "$(tr '\n' ' ' <"$S/stages.log")" "$STEPS "
has "repos: the family that must come first goes into the step" "$(file "$S/stage.repos.sh")" "first=cachyos"
run_repos_script "$GOOD"
check "repos, the CachyOS order: exit 0" "$RC" "0"
has "repos, the CachyOS order: the order, read" "$OUT" "repositories, in pacman's order: cachyos-v3 cachyos-core-v3 cachyos-extra-v3 cachyos core extra"
has "repos, the CachyOS order: judged" "$OUT" "every [cachyos*] repository comes before [core]: nothing shadows their builds"
run_repos_script "$BAD"
check "repos, [core] first: exit 3" "$RC" "3"
has "repos, [core] first: names the shadowing pair" "$OUT" "[cachyos-v3] is listed after [core]: pacman takes a package from the first repository that carries it, so [core] shadows every build [cachyos-v3] has of it"
has "repos, [core] first: names the fix" "$OUT" "move every [cachyos*] section above [core] in $T/pacman.conf -- refused"
run_repos_script "$ARCH"
check "repos, no cachyos repository: exit 3" "$RC" "3"
has "repos, no cachyos repository: says so" "$OUT" "no [cachyos*] repository in $T/pacman.conf: this OS is not a cachyos install -- refused"
run_repos_script $'[options]\nHoldPkg = pacman'
check "repos, no repository at all: exit 2" "$RC" "2"
has "repos, no repository at all: says so" "$OUT" "no repository section in $T/pacman.conf"
rm "${T:?}/pacman.conf"; RC=0; OUT="$(PACMAN_CONF="$T/pacman.conf" sh "$S/stage.repos.sh" 2>&1)" || RC=$?
check "repos, unreadable pacman.conf: exit 2" "$RC" "2"
has "repos, unreadable pacman.conf: says so" "$OUT" "cannot read $T/pacman.conf"
unattended_fixture
DAS_RECOVERY_VM_REPOS_FIRST='' run_driver session A --unattended
check "repos, the check turned off: the step still runs" "$(tr '\n' ' ' <"$S/stages.log")" "$STEPS "
run_repos_script "$ARCH"
check "repos, the check turned off: exit 0" "$RC" "0"
has "repos, the check turned off: says it did not judge" "$OUT" "repository order not checked (DAS_RECOVERY_VM_REPOS_FIRST is empty)"
unattended_fixture
DAS_RECOVERY_VM_REPOS_FIRST=manjaro run_driver session A --unattended
has "repos, another family: goes into the step" "$(file "$S/stage.repos.sh")" "first=manjaro"
run_repos_script "$GOOD"
check "repos, another family, absent: exit 3" "$RC" "3"
has "repos, another family, absent: says so" "$OUT" "no [manjaro*] repository"

echo "--- the repo-level step: [recovery_os].repo_level puts the -v3 repositories above [cachyos] (bd 54f0)"
# A recovery OS is built on the generic x86-64 repositories; an installation
# whose drives only boot x86-64-v3 machines may follow a host on the -v3 ones.
GENERIC=$'[options]\nArchitecture = auto\n\n[cachyos]\nInclude = /etc/pacman.d/cachyos-mirrorlist\n\n[core]\nInclude = /etc/pacman.d/mirrorlist\n[extra]\nInclude = /etc/pacman.d/mirrorlist'
run_level_script() { # <pacman.conf body> <ld.so stub> [mirrorlist]: the captured step script against them
    # In $T, which each fixture makes afresh: an ld.so --help that lists
    # x86-64-v3 as supported, one that lists it unsupported, the v3 mirrorlist.
    mkdir -p "$T/rl"
    printf '#!/bin/sh\necho "  x86-64-v3 (supported, searched)"\necho "  x86-64-v2 (supported, searched)"\n' >"$T/rl/ld-v3"
    printf '#!/bin/sh\necho "  x86-64-v3"\necho "  x86-64-v2 (supported, searched)"\n' >"$T/rl/ld-v2"
    chmod +x "$T/rl/ld-v3" "$T/rl/ld-v2"
    : >"$T/rl/cachyos-v3-mirrorlist"
    printf '%s\n' "$1" >"$T/pacman.conf"
    RC=0
    OUT="$(PACMAN_CONF="$T/pacman.conf" LDSO="$T/rl/$2" V3_MIRRORLIST="${3-$T/rl/cachyos-v3-mirrorlist}" sh "$S/stage.repo-level.sh" 2>&1)" || RC=$?
}
sections() { sed -n 's/^\[\(.*\)\]$/\1/p' "$T/pacman.conf" | tr '\n' ' '; }
unattended_fixture
run_driver session A --unattended
check "repo-level: a step of its own, after slot, before the guard is lifted" "$(tr '\n' ' ' <"$S/stages.log")" "$STEPS "
has "repo-level, unset: the step is given no level" "$(file "$S/stage.repo-level.sh")" "level="$'\n'
run_level_script "$GENERIC" ld-v3
check "repo-level, unset: exit 0" "$RC" "0"
has "repo-level, unset: says the repositories stay generic" "$OUT" "repository level: not set ([recovery_os].repo_level): the generic x86-64 repositories stay"
check "repo-level, unset: pacman.conf untouched" "$(cat "$T/pacman.conf")" "$GENERIC"
REPO_LEVEL_CFG=v3
unattended_fixture
run_driver session A --unattended
has "repo-level v3: the level goes into the step" "$(file "$S/stage.repo-level.sh")" "level=v3"
run_level_script "$GENERIC" ld-v3
check "repo-level v3: exit 0" "$RC" "0"
check "repo-level v3: the three -v3 sections above [cachyos], in the host's order" "$(sections)" "options cachyos-v3 cachyos-core-v3 cachyos-extra-v3 cachyos core extra "
check "repo-level v3: each section takes the v3 mirrorlist" "$(grep -c '^Include = /etc/pacman.d/cachyos-v3-mirrorlist$' "$T/pacman.conf")" "3"
has "repo-level v3: Architecture = auto is left as it is" "$(cat "$T/pacman.conf")" $'Architecture = auto\n'
has "repo-level v3: says what it did" "$OUT" "repository level v3: [cachyos-v3] [cachyos-core-v3] [cachyos-extra-v3] put above [cachyos]"
check "repo-level v3: the old file kept beside it" "$(cat "$T/pacman.conf.pre-repo-level")" "$GENERIC"
first=$(cat "$T/pacman.conf")
RC=0; OUT="$(PACMAN_CONF="$T/pacman.conf" LDSO="$T/rl/ld-v3" V3_MIRRORLIST="$T/rl/cachyos-v3-mirrorlist" sh "$S/stage.repo-level.sh" 2>&1)" || RC=$?
check "repo-level v3, run again: exit 0" "$RC" "0"
has "repo-level v3, run again: says it is already so" "$OUT" "repository level v3: [cachyos-v3] is already in"
check "repo-level v3, run again: nothing changed" "$(cat "$T/pacman.conf")" "$first"
run_level_script "${GENERIC/Architecture = auto/Architecture = x86_64}" ld-v3
check "repo-level v3, Architecture x86_64: exit 0" "$RC" "0"
has "repo-level v3, Architecture x86_64: x86_64_v3 added" "$(cat "$T/pacman.conf")" $'Architecture = x86_64 x86_64_v3\n'
run_level_script "$GENERIC" ld-v2
check "repo-level v3 on a CPU without x86-64-v3: exit 3" "$RC" "3"
has "repo-level v3 on a CPU without x86-64-v3: says so" "$OUT" "this CPU does not support x86-64-v3"
check "repo-level v3 on a CPU without x86-64-v3: pacman.conf untouched" "$(cat "$T/pacman.conf")" "$GENERIC"
run_level_script "$GENERIC" ld-v3 "$T/rl/absent"
check "repo-level v3, no v3 mirrorlist: exit 3" "$RC" "3"
has "repo-level v3, no v3 mirrorlist: names the package" "$OUT" "install cachyos-v3-mirrorlist"
check "repo-level v3, no v3 mirrorlist: pacman.conf untouched" "$(cat "$T/pacman.conf")" "$GENERIC"
run_level_script "${GENERIC/\[cachyos\]/[cachyos-local]}" ld-v3
check "repo-level v3, no [cachyos] section: exit 3" "$RC" "3"
has "repo-level v3, no [cachyos] section: says so" "$OUT" "no [cachyos] section"
# pacman trims a line before it reads a section header, so CRLF line ends and
# a trailing blank are the same header to it, and must be to this step (bd
# 3gzs.8).
for how in crlf blank; do
    case "$how" in
        crlf) conf=${GENERIC//$'\n'/$'\r\n'}$'\r' ;;
        blank) conf=${GENERIC/\[cachyos\]/[cachyos] } ;;
    esac
    run_level_script "$conf" ld-v3
    check "repo-level v3, $how: exit 0" "$RC" "0"
    check "repo-level v3, $how: the -v3 sections above [cachyos]" \
        "$(sed -n 's/^\[\(.*\)\][[:space:]]*$/\1/p' "$T/pacman.conf" | tr '\n' ' ')" "options cachyos-v3 cachyos-core-v3 cachyos-extra-v3 cachyos core extra "
done
run_level_script "${GENERIC/\[cachyos\]/$'[cachyos-v3] \nInclude = \/etc\/pacman.d\/cachyos-v3-mirrorlist\n\n[cachyos]'}" ld-v3
check "repo-level v3, already in with a trailing blank: exit 0" "$RC" "0"
has "repo-level v3, already in with a trailing blank: seen" "$OUT" "[cachyos-v3] is already in"
check "repo-level v3, already in with a trailing blank: not put in twice" "$(grep -c '^\[cachyos-v3\]' "$T/pacman.conf")" "1"
# pacman has no comment in the middle of a line (pacman.conf(5)): "# note" is
# more architectures to it, and one more at the end counts like the first.
run_level_script "${GENERIC/Architecture = auto/Architecture = x86_64 # note}" ld-v3
has "repo-level v3, Architecture with a trailing note: x86_64_v3 added" "$(cat "$T/pacman.conf")" $'Architecture = x86_64 # note x86_64_v3\n'
# The upgrade step's own log line, only when pacman ended well having done
# nothing: pacman logs that like an attempt that failed (bd eg4j.41).
unattended_fixture
run_driver session A --unattended
mkdir -p "$T/ug"
cat >"$T/ug/pacman" <<'EOF'
#!/bin/bash
echo "[2026-10-01T08:00:02+0200] [PACMAN] starting full system upgrade" >>"$PACMAN_LOG"
[[ "$UG" != upgraded ]] || echo "[2026-10-01T08:01:02+0200] [ALPM] transaction completed" >>"$PACMAN_LOG"
[[ "$UG" != failed ]] || exit 1
EOF
chmod +x "$T/ug/pacman"
for ug in nothing upgraded failed; do
    echo "[2026-09-01T08:01:02+0200] [ALPM] transaction completed" >"$T/ug/log"
    RC=0
    UG=$ug PACMAN_LOG="$T/ug/log" PATH="$T/ug:$PATH" sh "$S/stage.upgrade.sh" >/dev/null 2>&1 || RC=$?
    check "upgrade step, $ug: exit" "$RC" "$([[ $ug == failed ]] && echo 1 || echo 0)"
    check "upgrade step, $ug: 'nothing to do' lines logged" "$(grep -cE '^\[[0-9T:-]{19}[+-][0-9]{4}\] \[DAS\] full system upgrade: nothing to do$' "$T/ug/log")" "$([[ $ug == nothing ]] && echo 1 || echo 0)"
done
REPO_LEVEL_CFG='v3;reboot'
unattended_fixture
run_driver session A --unattended
check "repo-level from config.toml, not a level: refused (exit 1)" "$RC" "1"
has "repo-level from config.toml, not a level: says which setting" "$OUT" "[recovery_os].repo_level in"
lacks "repo-level from config.toml, not a level: nothing booted" "$(events)" "virsh start"
unset REPO_LEVEL_CFG
for knob in 'cachy os' 'a;b' '/x'; do
    DAS_RECOVERY_VM_REPOS_FIRST=$knob run_driver status
    check "repos knob '$knob': a usage error" "$RC" "2"
    has "repos knob '$knob': says which" "$OUT" "DAS_RECOVERY_VM_REPOS_FIRST takes letters, digits, '-' and '_' (a repository name's start: cachyos), or nothing"
done

echo "--- slot B: a matched previous kernel and a writable previous root, in one transaction (D1, operator 2026-10-13)"
# Before pacman runs, the slot step stages the kernel set the entries boot
# (and the two entries as they read now) in the ESP's previous.new/, a
# writable clone of the snapshot just taken as @.previous.new, and the two
# previous-root entries built from the staged copies; then it switches, in an
# order where every state boots a matched pair or the current OS. A failure
# never stops the upgrade: the old pair and its entries stay, or, when there
# is none, one notice entry boots the current OS.
MAIN_ENTRY=$'title CachyOS Emergency Recovery (Bay 1)\nsort-key cachyos\nlinux /vmlinuz-linux-cachyos\ninitrd /amd-ucode.img\ninitrd /initramfs-linux-cachyos.img\noptions root=UUID=1111-2222 rw rootflags=subvol=/@ quiet'
FB_ENTRY=$'title CachyOS Emergency Recovery — Fallback (Bay 1)\nlinux /vmlinuz-linux-cachyos\ninitrd /amd-ucode.img\ninitrd /initramfs-linux-cachyos-fallback.img\noptions root=UUID=1111-2222 rw rootflags=subvol=/@ quiet'
KSET="vmlinuz-linux-cachyos amd-ucode.img initramfs-linux-cachyos.img initramfs-linux-cachyos-fallback.img"
SNAP_NEW=@.pre-update.20261013-0300
SNAP_OLD=@.pre-update.20261012-0300
LIST_BASE=$'ID 256 gen 90 top level 5 path @\nID 300 gen 80 top level 5 path @.pre-update.20261012-0300\nID 310 gen 85 top level 5 path @.pre-update.20261013-0300'
LIST_PAIR="$LIST_BASE"$'\nID 400 gen 70 top level 5 path @.previous'
FSTAB=$'# /dev/sda2\nUUID=5eed0008-0000-4000-8000-000000000008\t/\tbtrfs\trw,noatime,compress=zstd:3,space_cache=v2,subvolid=256,subvol=/@\t0 0\nUUID=5eed0008-0000-4000-8000-000000000008\t/home\tbtrfs\trw,noatime,subvolid=257,subvol=/@home\t0 0\nUUID=ABCD-0003\t/boot\tvfat\trw,umask=0077\t0 2'
# The ESP and the top level of a recovery drive. $1: OLD (a pair of the last
# run's: previous/ with its kernel set paired with SNAP_OLD, the clone
# @.previous, and its two entries) or NONE.
slot_fixture() {
    rm -rf "${T:?}/esp" "${T:?}/top" "${T:?}/bin"
    mkdir -p "$T/esp/loader/entries" "$T/top/@" "$T/top/$SNAP_OLD" "$T/top/$SNAP_NEW" "$T/bin"
    printf '%s\n' "$MAIN_ENTRY" >"$T/esp/loader/entries/cachyos-recovery.conf"
    printf '%s\n' "$FB_ENTRY" >"$T/esp/loader/entries/cachyos-recovery-fallback.conf"
    local f
    for f in $KSET; do printf 'current %s\n' "$f" >"$T/esp/$f"; done
    printf '%s\n' "$LIST_BASE" >"$T/subvols"
    for f in "$SNAP_OLD" "$SNAP_NEW"; do
        mkdir -p "$T/top/$f/etc"
        printf '%s\n' "$FSTAB" >"$T/top/$f/etc/fstab"
    done
    if [[ "$1" == OLD ]]; then
        mkdir -p "$T/esp/previous" "$T/top/@.previous"
        printf 'uuid-%s\n' "$SNAP_OLD" >"$T/esp/previous/source-uuid"
        printf 'uuid-%s\n' "$SNAP_OLD" >"$T/top/@.previous/.parent-uuid"
        for f in $KSET; do printf 'previous %s\n' "$f" >"$T/esp/previous/$f"; done
        printf '%s\n' "$SNAP_OLD" >"$T/esp/previous/snapshot"
        printf 'title CachyOS Emergency Recovery — Previous root, 2026-10-12 03:00 (Bay 1)\nlinux /previous/vmlinuz-linux-cachyos\ninitrd /previous/amd-ucode.img\ninitrd /previous/initramfs-linux-cachyos.img\noptions root=UUID=1111-2222 rw rootflags=subvol=/@.previous quiet\n' >"$T/esp/loader/entries/cachyos-recovery-previous.conf"
        printf 'title CachyOS Emergency Recovery — Fallback — Previous root, 2026-10-12 03:00 (Bay 1)\nlinux /previous/vmlinuz-linux-cachyos\ninitrd /previous/amd-ucode.img\ninitrd /previous/initramfs-linux-cachyos-fallback.img\noptions root=UUID=1111-2222 rw rootflags=subvol=/@.previous quiet\n' >"$T/esp/loader/entries/cachyos-recovery-previous-fallback.conf"
        printf '%s\n' "$LIST_PAIR" >"$T/subvols"
    fi
    : >"$T/slot.calls"
    rm -f "${T:?}/df.avail" "${T:?}/cp.fail" "${T:?}/cp.corrupt" "${T:?}/cp.say" "${T:?}/mv.fail" "${T:?}/btrfs.snapshot.fail" "${T:?}/btrfs.delete.fail" "${T:?}/btrfs.fssync.fail" "${T:?}/mount.fail" "${T:?}/umount.fail"
}
# The step's script as the pipeline writes it, its snapshot line given here.
unattended_fixture
printf 'snapshot: %s (read-only)\n' "$SNAP_NEW" >"$S/stage.snapshot.out"
# the last session proved its desktop: the slot is refreshed (last known good)
printf '{"label":"system-recovery-A-2tb","start":1791860000,"end":1791863600,"mode":"single","unattended":true,"outcome":"clean","exit":0,"overridden":false,"kernel":"k","stopped_at":null,"desktop":"proven"}\n' >>"$H"
run_driver session A --unattended
check "slot: a step of its own, after snapshot, before guard-lift" "$(tr '\n' ' ' <"$S/stages.log")" "$STEPS "
lacks "slot: no loader step after the upgrade any more" "$(tr '\n' ' ' <"$S/stages.log")" "loader"
has "slot: paired with the snapshot the snapshot step printed" "$(file "$S/stage.slot.sh")" "snap=$SNAP_NEW"
SLOT_SH="$T/slot.sh"
run_slot_script() { # <snapshot name>
    sed "1s/^snap=.*/snap=$1/" "$S/stage.slot.sh" >"$SLOT_SH"
    # shellcheck disable=SC2016 # the stub's own script, written as is
    printf '#!/bin/sh\necho Avail\necho "$(cat "%s" 2>/dev/null || echo 1073741824)"\n' "$T/df.avail" >"$T/bin/df"
    # cp: fails while cp.fail exists (saying cp.say if given); copies then corrupts while cp.corrupt exists
    # shellcheck disable=SC2016 # the stub's own script, written as is
    printf '#!/bin/sh\necho "cp $*" >>"%s"\nif [ -e "%s" ]; then cat "%s" >&2 2>/dev/null || echo "cp: error writing: No space left on device" >&2; exit 1; fi\n/usr/bin/cp "$@" || exit\nif [ -e "%s" ]; then echo garbage >>"$2"; fi\n' "$T/slot.calls" "$T/cp.fail" "$T/cp.say" "$T/cp.corrupt" >"$T/bin/cp"
    # mv: fails when its source ends with the text in mv.fail
    # shellcheck disable=SC2016 # the stub's own script, written as is
    printf '#!/bin/sh\necho "mv $*" >>"%s"\nif [ -e "%s" ]; then case "$1" in *"$(cat "%s")") echo "mv: cannot move: Input/output error" >&2; exit 1 ;; esac; fi\nexec /usr/bin/mv "$@"\n' "$T/slot.calls" "$T/mv.fail" "$T/mv.fail" >"$T/bin/mv"
    printf '#!/bin/sh\necho "sync $*" >>"%s"\n' "$T/slot.calls" >"$T/bin/sync"
    cat >"$T/bin/btrfs" <<STUB
#!/bin/sh
echo "btrfs \$*" >>"$T/slot.calls"
case "\$1 \$2" in
    "filesystem sync") if [ -e "$T/btrfs.fssync.fail" ]; then echo "ERROR: sync failed" >&2; exit 1; fi ;;
esac
case "\$2" in
    list) if [ "\$(cat "$T/subvols")" = FAIL ]; then echo "ERROR: cannot access the top level" >&2; exit 1; fi; cat "$T/subvols" ;;
    show) [ -d "\$3" ] || { echo "ERROR: cannot find \$3" >&2; exit 1; }
          printf '\tUUID: \t\t\tuuid-%s\n\tParent UUID: \t\t%s\n' "\$(basename "\$3")" "\$(cat "\$3/.parent-uuid" 2>/dev/null || echo -)" ;;
    snapshot) if [ -e "$T/btrfs.snapshot.fail" ]; then echo "ERROR: cannot snapshot: No space left on device" >&2; exit 1; fi; [ ! -e "\$4" ] || { echo "ERROR: target path already exists: \$4" >&2; exit 1; }; /usr/bin/mkdir -p "\$4"; /usr/bin/cp -a "\$3/." "\$4/"; echo "uuid-\$(basename "\$3")" >"\$4/.parent-uuid" ;;
    delete) if [ -e "$T/btrfs.delete.fail" ]; then echo "ERROR: cannot delete" >&2; exit 1; fi; [ "\$3" = -R ] || { echo "stub: delete without -R" >&2; exit 9; }; rm -rf "\$4" ;;
esac
STUB
    for m in mount umount; do
        printf '#!/bin/sh\necho "%s $*" >>"%s"\nif [ -e "%s/%s.fail" ]; then echo "%s: stub refused" >&2; exit 32; fi\n' "$m" "$T/slot.calls" "$T" "$m" "$m" >"$T/bin/$m"
    done
    printf '#!/bin/sh\necho "findmnt $*" >>"%s"\necho "/dev/sdz2[/@]"\n' "$T/slot.calls" >"$T/bin/findmnt"
    chmod +x "$T/bin/"*
    RC=0
    if [[ -n "${SLOT_TOP_UNSET:-}" ]]; then
        # the step makes /run/das-vm-update/top: a stand-in, not root's /run
        printf '#!/bin/sh\necho "mkdir $*" >>"%s"\n' "$T/slot.calls" >"$T/bin/mkdir"
        chmod +x "$T/bin/mkdir"
        OUT="$(ESP="$T/esp" PATH="$T/bin:$PATH" sh "$SLOT_SH" 2>&1)" || RC=$?
    else
        OUT="$(ESP="$T/esp" TOP="$T/top" PATH="$T/bin:$PATH" sh "$SLOT_SH" 2>&1)" || RC=$?
    fi
    PREV="$T/esp/loader/entries/cachyos-recovery-previous.conf"
    PREVFB="$T/esp/loader/entries/cachyos-recovery-previous-fallback.conf"
}
present() { if [[ -e "$1" ]]; then echo present; else echo absent; fi; }
leftovers() { # how many staging paths are left (an unmatched glob is its own pattern: not there)
    local n=0 p
    for p in "$T/esp/previous.new" "$T/esp/previous.old" "$T/top/@.previous.new" "$T/esp/loader/entries/"*.new "$T/esp/loader/entries/"*.tmp "$T/esp/loader/entries/"*.keep "$T/esp/previous.old.keep"; do
        if [[ -e "$p" ]]; then n=$((n + 1)); fi
    done
    echo "$n"
}
old_pair_kept() { # <label>: the last run's pair and entries, untouched
    check "$1: the old kernel set kept" "$(cat "$T/esp/previous/vmlinuz-linux-cachyos")" "previous vmlinuz-linux-cachyos"
    check "$1: the old pairing kept" "$(cat "$T/esp/previous/snapshot")" "$SNAP_OLD"
    check "$1: the old clone kept" "$(present "$T/top/@.previous")" "present"
    has "$1: the old entry kept, with its date" "$(file "$PREV")" "Previous root, 2026-10-12 03:00 (Bay 1)"
    has "$1: the old fallback entry kept" "$(file "$PREVFB")" "Fallback — Previous root, 2026-10-12 03:00"
    check "$1: nothing staged left" "$(leftovers)" "0"
}
notice_written() { # <label> <reason text>
    has "$1: the notice entry" "$(file "$PREV")" "title CachyOS Emergency Recovery — Previous root UNAVAILABLE: $2"
    has "$1: the notice boots the current OS" "$(file "$PREV")" "— boots the current OS (Bay 1)"
    has "$1: with the current root" "$(file "$PREV")" "rootflags=subvol=/@ quiet"
    has "$1: and the current kernel" "$(file "$PREV")" "linux /vmlinuz-linux-cachyos"
    check "$1: no fallback previous entry" "$(present "$PREVFB")" "absent"
}

echo "--- slot: a first pair"
slot_fixture NONE
run_slot_script "$SNAP_NEW"
check "slot, first: exit 0" "$RC" "0"
has "slot, first: says what it kept" "$OUT" "slot B: amd-ucode.img initramfs-linux-cachyos-fallback.img initramfs-linux-cachyos.img vmlinuz-linux-cachyos paired with $SNAP_NEW; previous root: @.previous, a writable clone of $SNAP_NEW"
for f in $KSET; do
    check "slot, first: $f is the current one" "$(cat "$T/esp/previous/$f")" "current $f"
done
check "slot, first: paired with this run's snapshot" "$(cat "$T/esp/previous/snapshot")" "$SNAP_NEW"
check "slot, first: the main entry kept as read" "$(cat "$T/esp/previous/main.conf")" "$MAIN_ENTRY"
check "slot, first: the fallback entry kept as read" "$(cat "$T/esp/previous/fallback.conf")" "$FB_ENTRY"
has "slot, first: the clone made from the snapshot" "$(file "$T/slot.calls")" "btrfs subvolume snapshot $T/top/$SNAP_NEW $T/top/@.previous.new"
check "slot, first: the clone in place" "$(present "$T/top/@.previous")" "present"
has "slot, first: the entry boots the clone" "$(file "$PREV")" "options root=UUID=1111-2222 rw rootflags=subvol=/@.previous quiet"
has "slot, first: with the kept kernel" "$(file "$PREV")" "linux /previous/vmlinuz-linux-cachyos"
has "slot, first: and the kept initramfs" "$(file "$PREV")" "initrd /previous/initramfs-linux-cachyos.img"
check "slot, first: no current kernel named" "$(grep -c '^linux /vmlinuz\|^initrd /initramfs\|^initrd /amd' "$PREV" || :)" "0"
has "slot, first: dated" "$(file "$PREV")" "title CachyOS Emergency Recovery — Previous root, 2026-10-13 03:00 (Bay 1)"
has "slot, first: the fallback entry" "$(file "$PREVFB")" "initrd /previous/initramfs-linux-cachyos-fallback.img"
has "slot, first: the fallback title" "$(file "$PREVFB")" "title CachyOS Emergency Recovery — Fallback — Previous root, 2026-10-13 03:00 (Bay 1)"
has "slot, first: the fallback boots the clone too" "$(file "$PREVFB")" "rootflags=subvol=/@.previous quiet"
check "slot, first: the main entry untouched" "$(file "$T/esp/loader/entries/cachyos-recovery.conf")" "$MAIN_ENTRY"
check "slot, first: the snapshot's UUID recorded" "$(cat "$T/esp/previous/source-uuid")" "uuid-$SNAP_NEW"
check "slot, first: the clone made from it" "$(cat "$T/top/@.previous/.parent-uuid")" "uuid-$SNAP_NEW"
has "slot, first: the clone's root line mounts @.previous by name" "$(file "$T/top/@.previous/etc/fstab")" $'\t/\tbtrfs\trw,noatime,compress=zstd:3,space_cache=v2,subvol=/@.previous\t0 0'
check "slot, first: no subvolid left on the clone's root line" "$(grep -c $'\t/\t.*subvolid=' "$T/top/@.previous/etc/fstab" || :)" "0"
has "slot, first: the clone's other lines as they were" "$(file "$T/top/@.previous/etc/fstab")" "rw,noatime,subvolid=257,subvol=/@home"
check "slot, first: the snapshot's own fstab untouched" "$(cat "$T/top/$SNAP_NEW/etc/fstab")" "$FSTAB"
check "slot, first: no status file (nothing reads one)" "$(present "$T/esp/previous.status")" "absent"
check "slot, first: nothing staged left" "$(leftovers)" "0"
has "slot, first: the entries flushed" "$(file "$T/slot.calls")" "sync -f $PREV"
check "slot, TOP given: nothing mounted" "$(grep -c '^mount\|^umount' "$T/slot.calls" || :)" "0"

echo "--- slot: replacing the last run's pair"
slot_fixture OLD
run_slot_script "$SNAP_NEW"
check "slot, replace: exit 0" "$RC" "0"
check "slot, replace: the new pairing" "$(cat "$T/esp/previous/snapshot")" "$SNAP_NEW"
check "slot, replace: the new kernel set" "$(cat "$T/esp/previous/vmlinuz-linux-cachyos")" "current vmlinuz-linux-cachyos"
has "slot, replace: the new date" "$(file "$PREV")" "Previous root, 2026-10-13 03:00 (Bay 1)"
matches "slot, replace: the new clone made before the old one is deleted" "$(grep -o 'subvolume \(snapshot\|delete -R\)' "$T/slot.calls" | tr '\n' ' ')" "^subvolume snapshot subvolume delete -R $"
# the switch's order: the notice first (flushed), then the slot and the clone, then the entries
N_NOTICE=$(grep -n "^sync -f $PREV\$" "$T/slot.calls" | head -n 1 | cut -d: -f1) || N_NOTICE=0
N_SLOT=$(grep -n "^mv $T/esp/previous.new $T/esp/previous\$" "$T/slot.calls" | cut -d: -f1) || N_SLOT=0
N_CLONE=$(grep -n "^mv $T/top/@.previous.new $T/top/@.previous\$" "$T/slot.calls" | cut -d: -f1) || N_CLONE=0
N_ENTRY=$(grep -n "^mv $PREV.new $PREV\$" "$T/slot.calls" | cut -d: -f1) || N_ENTRY=0
N_SLOTSYNC=$(grep -n "^sync -f $T/esp/previous/snapshot\$" "$T/slot.calls" | tail -n 1 | cut -d: -f1) || N_SLOTSYNC=0
N_FSSYNC=$(grep -n "^btrfs filesystem sync $T/top\$" "$T/slot.calls" | cut -d: -f1) || N_FSSYNC=0
# a line not there is position 0: its check fails by name, it does not end the suite
N_NOTICE=${N_NOTICE:-0} N_SLOT=${N_SLOT:-0} N_CLONE=${N_CLONE:-0} N_ENTRY=${N_ENTRY:-0} N_SLOTSYNC=${N_SLOTSYNC:-0} N_FSSYNC=${N_FSSYNC:-0}
check "slot, replace: notice, then slot, then clone, then entries" "$((N_NOTICE < N_SLOT && N_SLOT < N_CLONE && N_CLONE < N_ENTRY))" "1"
check "slot, replace: the slot flushed before the clone is touched" "$((N_SLOT < N_SLOTSYNC && N_SLOTSYNC < N_CLONE))" "1"
check "slot, replace: btrfs synced after the clone, before the entries name it" "$((N_CLONE < N_FSSYNC && N_FSSYNC < N_ENTRY))" "1"
check "slot, replace: nothing staged left" "$(leftovers)" "0"

echo "--- slot: staging fails, the last pair stays"
slot_fixture OLD
# room for the copy and 16 MiB, not for the upgrade's new images as well
KNEED=0; for f in $KSET; do KNEED=$((KNEED + $(stat -c %s "$T/esp/$f"))); done
echo $((KNEED + 16777216 + KNEED / 2)) >"$T/df.avail"
run_slot_script "$SNAP_NEW"
check "slot, no headroom for the upgrade: exit 0 (never stops the upgrade)" "$RC" "0"
has "slot, no headroom: says so" "$OUT" "slot B not refreshed: the ESP is too full: the kernel set needs"
has "slot, no headroom: names the headroom" "$OUT" "as much again for the upgrade's new images"
old_pair_kept "slot, no headroom"
has "slot, no headroom: says the old pair stands" "$OUT" "the previous-root entries are kept as they were"
check "slot, no headroom: nothing copied, nothing cloned" "$(grep -c '^cp \|subvolume snapshot' "$T/slot.calls" || :)" "0"
slot_fixture OLD
: >"$T/cp.fail"
run_slot_script "$SNAP_NEW"
has "slot, a copy fails: says so" "$OUT" "slot B not refreshed: cp: error writing: No space left on device"
old_pair_kept "slot, a copy fails"
slot_fixture OLD
: >"$T/cp.corrupt"
run_slot_script "$SNAP_NEW"
has "slot, a copy reads back different: says which" "$OUT" "slot B not refreshed: the copy of amd-ucode.img differs from the ESP's"
old_pair_kept "slot, a copy reads back different"
slot_fixture OLD
: >"$T/btrfs.snapshot.fail"
run_slot_script "$SNAP_NEW"
has "slot, the clone cannot be made: says so" "$OUT" "slot B not refreshed: ERROR: cannot snapshot: No space left on device"
old_pair_kept "slot, the clone cannot be made"
slot_fixture OLD
rm "${T:?}/esp/initramfs-linux-cachyos-fallback.img"
run_slot_script "$SNAP_NEW"
has "slot, a named file missing: says which" "$OUT" "slot B not refreshed: initramfs-linux-cachyos-fallback.img, named by the entries, is not on the ESP"
old_pair_kept "slot, a named file missing"
slot_fixture OLD
run_slot_script ""
has "slot, no snapshot: says so" "$OUT" "slot B not refreshed: no snapshot was taken this run"
old_pair_kept "slot, no snapshot"
slot_fixture OLD
run_slot_script @.pre-update.20261001-0300
has "slot, a snapshot not on the top level: says so" "$OUT" "slot B not refreshed: the snapshot @.pre-update.20261001-0300 is not on the top level"
old_pair_kept "slot, a snapshot not on the top level"
slot_fixture OLD
sed -i 's#^linux /vmlinuz-linux-cachyos#linux /EFI/cachyos/vmlinuz#' "$T/esp/loader/entries/cachyos-recovery.conf"
run_slot_script "$SNAP_NEW"
has "slot, a nested path: refused" "$OUT" "slot B not refreshed: the entries name EFI/cachyos/vmlinuz, not a file at the top of the ESP"
slot_fixture OLD
printf 'title CachyOS Emergency Recovery (Bay 1)\nlinux /vmlinuz-linux-cachyos\noptions root=UUID=1111-2222 rw rootflags=subvol=/@home quiet\n' >"$T/esp/loader/entries/cachyos-recovery.conf"
run_slot_script "$SNAP_NEW"
has "slot, a main entry whose root is not @: refused" "$OUT" "slot B not refreshed: cachyos-recovery.conf has no rootflags=subvol=/@ to point elsewhere"
old_pair_kept "slot, a main entry whose root is not @"
slot_fixture OLD
printf 'FAIL\n' >"$T/subvols"
run_slot_script "$SNAP_NEW"
has "slot, the top level unreadable: says so" "$OUT" "slot B not refreshed: cannot read the top level"
check "slot, the top level unreadable: exit 0" "$RC" "0"

echo "--- slot: staging fails with no pair to keep: the notice"
slot_fixture NONE
echo 16777300 >"$T/df.avail"
run_slot_script "$SNAP_NEW"
check "slot, no pair, ESP full: exit 0" "$RC" "0"
notice_written "slot, no pair, ESP full" "the last upgrade ("
has "slot, no pair, ESP full: the reason" "$(file "$PREV")" "could not keep it: the ESP is too full"
slot_fixture NONE
: >"$T/cp.fail"
printf 'cp: a\\nlinux /nope & x/y#z\n' >"$T/cp.say"
run_slot_script "$SNAP_NEW"
check "slot, a reason with escapes: no injected line" "$(grep -c '^linux /nope' "$PREV" || :)" "0"
has "slot, a reason with escapes: written as given, on the title" "$(file "$PREV")" 'could not keep it: cp: a\nlinux /nope & x/y#z'

echo "--- slot: the old pair is kept only while it holds together"
slot_fixture OLD
rm -rf "${T:?}/top/@.previous"
echo 16777300 >"$T/df.avail"
run_slot_script "$SNAP_NEW"
notice_written "slot, the old clone gone" "the last upgrade ("
slot_fixture OLD
rm "${T:?}/esp/previous/initramfs-linux-cachyos-fallback.img"
echo 16777300 >"$T/df.avail"
run_slot_script "$SNAP_NEW"
notice_written "slot, a file the old fallback entry boots gone" "the last upgrade ("
slot_fixture OLD
printf 'uuid-@.pre-update.20261001-0300\n' >"$T/top/@.previous/.parent-uuid"
echo 16777300 >"$T/df.avail"
run_slot_script "$SNAP_NEW"
notice_written "slot, the old clone from another snapshot" "the last upgrade ("
slot_fixture OLD
rm "${T:?}/esp/previous/source-uuid"
echo 16777300 >"$T/df.avail"
run_slot_script "$SNAP_NEW"
notice_written "slot, a slot that names no source" "the last upgrade ("

echo "--- slot: a failure inside the switch keeps a pair that is still whole"
slot_fixture OLD
printf '%s' "/esp/previous" >"$T/mv.fail"
run_slot_script "$SNAP_NEW"
has "slot, the slot cannot be moved aside: says so" "$OUT" "slot B not refreshed: mv: cannot move: Input/output error"
old_pair_kept "slot, the slot cannot be moved aside"
slot_fixture OLD
printf '%s' ".tmp" >"$T/mv.fail"
run_slot_script "$SNAP_NEW"
has "slot, the notice cannot be written: says so" "$OUT" "slot B not refreshed: could not write the notice entry"
old_pair_kept "slot, the notice cannot be written"
slot_fixture OLD
: >"$T/btrfs.delete.fail"
run_slot_script "$SNAP_NEW"
has "slot, the old clone cannot be deleted: says so" "$OUT" "slot B not refreshed: ERROR: cannot delete"
notice_written "slot, the old clone cannot be deleted (the slot is already the new one)" "the last upgrade ("
slot_fixture OLD
: >"$T/btrfs.fssync.fail"
run_slot_script "$SNAP_NEW"
has "slot, btrfs cannot sync: says so" "$OUT" "slot B not refreshed: ERROR: sync failed"
notice_written "slot, btrfs cannot sync (the clone's rename may not be on disk)" "the last upgrade ("
# a stop after the slot was renamed and before the old one was removed
slot_fixture OLD
mkdir -p "$T/esp/previous.old"
cp -a "$T/esp/previous/." "$T/esp/previous.old/"
run_slot_script "$SNAP_NEW"
check "slot, a leftover previous.old beside a slot: refreshed" "$(cat "$T/esp/previous/snapshot")" "$SNAP_NEW"
check "slot, a leftover previous.old beside a slot: nothing left" "$(leftovers)" "0"

echo "--- slot: a stop in the switch boots something matched, and the next run completes"
for at in previous.new @.previous.new "$(basename "$T/esp/loader/entries/cachyos-recovery-previous.conf").new"; do
    slot_fixture OLD
    printf '%s' "$at" >"$T/mv.fail"
    run_slot_script "$SNAP_NEW"
    check "slot, the switch stops at $at: exit 0" "$RC" "0"
    has "slot, the switch stops at $at: says so" "$OUT" "slot B not refreshed: mv: cannot move: Input/output error"
    if [[ "$at" == previous.new ]]; then
        # the old slot was only moved aside, the old clone untouched: the old pair is whole
        old_pair_kept "slot, the switch stops at $at"
    else
        # the slot is the new one by now: nothing whole to keep but the current OS
        notice_written "slot, the switch stops at $at" "the last upgrade ("
    fi
    rm -f "${T:?}/mv.fail"
    : >"$T/slot.calls"
    run_slot_script "$SNAP_NEW"
    check "slot, after a stop at $at, the next run: exit 0" "$RC" "0"
    check "slot, after a stop at $at, the next run: paired" "$(cat "$T/esp/previous/snapshot")" "$SNAP_NEW"
    has "slot, after a stop at $at, the next run: the entry boots the clone" "$(file "$PREV")" "rootflags=subvol=/@.previous quiet"
    check "slot, after a stop at $at, the next run: the clone in place" "$(present "$T/top/@.previous")" "present"
    check "slot, after a stop at $at, the next run: nothing staged left" "$(leftovers)" "0"
done
# a run that stopped (a power-off) after staging its clone: the leftover goes first
slot_fixture OLD
mkdir -p "$T/top/@.previous.new"
run_slot_script "$SNAP_NEW"
check "slot, a staged clone left by a stop: refreshed anyway" "$(cat "$T/esp/previous/snapshot")" "$SNAP_NEW"
has "slot, a staged clone left by a stop: deleted first" "$(file "$T/slot.calls")" "btrfs subvolume delete -R $T/top/@.previous.new"
# a stop between the two renames of previous/ last time: put back first
slot_fixture OLD
mv "$T/esp/previous" "$T/esp/previous.old"
echo 16777300 >"$T/df.avail"
run_slot_script "$SNAP_NEW"
check "slot, a stop between the renames, then a full ESP: the last slot put back" "$(cat "$T/esp/previous/snapshot" 2>/dev/null)" "$SNAP_OLD"

echo "--- slot: TOP unset, the step mounts the top level as the snapshot step does"
slot_fixture NONE
SLOT_TOP_UNSET=1 run_slot_script "$SNAP_NEW"
has "slot, TOP unset: the device of /, the whole filesystem" "$(file "$T/slot.calls")" "mount -o subvolid=5 /dev/sdz2 /run/das-vm-update/top"
has "slot, TOP unset: unmounted after" "$(file "$T/slot.calls")" "umount /run/das-vm-update/top"
slot_fixture NONE
: >"$T/mount.fail"
SLOT_TOP_UNSET=1 run_slot_script "$SNAP_NEW"
check "slot, TOP unset, mount fails: exit 0 (never stops the upgrade)" "$RC" "0"
has "slot, TOP unset, mount fails: says so" "$OUT" "slot B not refreshed: cannot read the top level: mount failed"
check "slot, TOP unset, mount fails: nothing to unmount" "$(grep -c '^umount' "$T/slot.calls" || :)" "0"
slot_fixture NONE
: >"$T/umount.fail"
SLOT_TOP_UNSET=1 run_slot_script "$SNAP_NEW"
has "slot, TOP unset, umount fails: a warning the driver counts" "$OUT" "slot B warning: cannot unmount /run/das-vm-update/top"

echo "--- the desktop proof after the reboot, and the slot's last known good"
unattended_fixture
printf 'sddm\n' >"$S/guest.pgrep"
DRIVER_EXTRA_ENV=(DAS_RECOVERY_VM_DESKTOP_SECS=1)
run_driver session A --unattended
unset DRIVER_EXTRA_ENV
check "unattended, no desktop after the reboot: exit 7" "$RC" "7"
has "unattended, no desktop: named" "$OUT" "PROGRESS system-recovery-A-2tb desktop fail kwin_wayland or plasmashell is not running"
has "unattended, no desktop: the history says failed at desktop" "$(tail -n 1 "$H")" '"stopped_at":"desktop"'
lacks "unattended, no desktop: never proven" "$(tail -n 1 "$H")" '"desktop":"proven"'
# the slot step is told whether the last session proved its desktop
unattended_fixture
printf '{"label":"system-recovery-A-2tb","start":1791860000,"end":1791863600,"mode":"single","unattended":true,"outcome":"clean","exit":0,"overridden":false,"kernel":"k","stopped_at":null,"desktop":"proven"}\n' >>"$H"
run_driver session A --unattended
has "slot after a proven session: refreshed" "$(file "$S/stage.slot.sh")" "refresh=yes"
unattended_fixture
printf '{"label":"system-recovery-A-2tb","start":1791860000,"end":1791863600,"mode":"single","unattended":true,"outcome":"clean","exit":0,"overridden":false,"kernel":"k","stopped_at":null}\n' >>"$H"
run_driver session A --unattended
has "slot after a session that proved nothing: kept" "$(file "$S/stage.slot.sh")" "refresh=no"
has "slot after a session that proved nothing: why" "$(file "$S/stage.slot.sh")" "keepwhy='the last session (clean) did not prove its desktop'"
unattended_fixture
printf '{"label":"system-recovery-A-2tb","start":1791860000,"end":1791863600,"mode":"single","unattended":true,"outcome":"failed","exit":7,"overridden":false,"kernel":null,"stopped_at":"upgrade","desktop":"proven"}\n' >>"$H"
run_driver session A --unattended
has "slot after a failed session: kept" "$(file "$S/stage.slot.sh")" "refresh=no"
# the step script itself: kept while a pair holds, refreshed when there is none
slot_fixture OLD
sed -i "s/^refresh=.*/refresh=no/; s/^keepwhy=.*/keepwhy='the last session (clean) did not prove its desktop'/" "$S/stage.slot.sh"
run_slot_script "$SNAP_NEW"
check "slot, not proven, a pair holds: exit 0" "$RC" "0"
has "slot, not proven, a pair holds: kept, and why" "$OUT" "slot B kept: the last session (clean) did not prove its desktop; the last known good pair stays"
old_pair_kept "slot, not proven, a pair holds"
check "slot, not proven, a pair holds: nothing copied" "$(grep -c '^cp ' "$T/slot.calls" || :)" "0"
slot_fixture NONE
run_slot_script "$SNAP_NEW"
check "slot, not proven, no pair: refreshed anyway" "$(cat "$T/esp/previous/snapshot")" "$SNAP_NEW"
has "slot, not proven, no pair: says so" "$OUT" "no last known good pair to keep: refreshed from the current state"
sed -i "s/^refresh=.*/refresh=yes/; s/^keepwhy=.*/keepwhy=''/" "$S/stage.slot.sh"
# the step deletes nothing but @.previous and @.previous.new (M3)
slot_fixture OLD
mkdir -p "$T/top/@.previous.new"
run_slot_script "$SNAP_NEW"
check "slot: every subvolume delete names @.previous or @.previous.new" "$(grep 'subvolume delete' "$T/slot.calls" | grep -vcE "subvolume delete -R $T/top/@\.previous(\.new)?\$" || :)" "0"
matches "slot: ...and the check sees deletes" "$(grep -c 'subvolume delete' "$T/slot.calls" || :)" "^[12]$"

echo "--- slot: in the pipeline, a slot not refreshed is a warning and every later step runs"
unattended_fixture
printf 'slot B not refreshed: the ESP is too full\n' >"$S/stage.slot.out"
run_driver session A --unattended
check "slot not refreshed, the pipeline: exit 5" "$RC" "5"
check "slot not refreshed, the pipeline: every step ran" "$(tr '\n' ' ' <"$S/stages.log")" "$STEPS "
has "slot not refreshed, the pipeline: the warning" "$OUT" "slot B (the previous kernel set) not refreshed: the ESP is too full"
has "slot not refreshed, the pipeline: its result" "$OUT" "RESULT system-recovery-A-2tb 5 warnings"
unattended_fixture
printf 'slot B warning: cannot unmount /run/das-vm-update/top\n' >"$S/stage.slot.out"
run_driver session A --unattended
check "slot warning, the pipeline: exit 5" "$RC" "5"
has "slot warning, the pipeline: the warning" "$OUT" "slot B (the previous kernel set) warning: cannot unmount /run/das-vm-update/top"

echo "--- provision: preflight and the dry run (plan 2, Task 3a)"
provision_fixture() {
    unattended_fixture
    ISO="$T/cachyos.iso"
    PKG="$T/das-backup-manager-0.7.23.0-1-x86_64.pkg.tar.zst"
    KEYS="$T/keys"
    printf 'iso' >"$ISO"
    printf 'pkg' >"$PKG"
    printf 'ssh-ed25519 AAAA k\n' >"$KEYS"
    ISO_SHA=$(sha256sum "$ISO" | cut -d' ' -f1)
    PKG_SHA=$(sha256sum "$PKG" | cut -d' ' -f1)
    cat >"$T/bin/xorriso" <<'EOF'
#!/bin/bash
echo "xorriso $*" >>"$STUB/xorriso.log"
while (($# > 0)); do [[ "$1" != -o ]] || : >"$2"; shift; done
EOF
    chmod +x "$T/bin/xorriso"
    printf "DAS_RECOVERY_SUBDIR='recv'\nDAS_RECOVERY_ROOT_SERIES='root-'\nDAS_RECOVERY_STATE_SERIES='st'\n" >>"$S/dump-env"
    PROV=(provision A --iso "$ISO" --package "$PKG" --package-sha256 "$PKG_SHA" --authorized-keys "$KEYS")
    # The suite's own config.toml: the payload carries it, and the host's must
    # never be read by a test (it was, until CI's runner had none).
    printf '[general]\nversion = "test"\n' >"$T/config.toml"
    PROV_ENV=(DAS_RECOVERY_VM_ISO_SHA256="$ISO_SHA" DAS_RECOVERY_VM_PAYLOAD_DIR="$T/images" DAS_RECOVERY_VM_FIRSTBOOT_SECS=1 DAS_CONFIG="$T/config.toml")
}
# An array cannot prefix a function call (bash drops it): set, run, unset.
run_driver_env() {
    DRIVER_EXTRA_ENV=("${PROV_ENV[@]}")
    run_driver "$@"
    unset DRIVER_EXTRA_ENV
}

echo "--- session --package (bd eg4j.31): our own package, which no repository carries"
package_fixture() {
    provision_fixture
    echo "synced 20261226-0400; index current" >"$S/guest.sync-status"
    echo "st.20261226-0400" >"$S/guest.das-state"
    PSESS=(session A --unattended --package "$PKG" --package-sha256 "$PKG_SHA")
}
PKG_STEPS="egress repos payload snapshot slot repo-level guard-lift keyrings upgrade packages das-package initramfs verify-btrbk verify-boot guard-engage"
no_cdrom_left() { # $1 the case
    check "$1: no cdrom left in the definition" "$(file "$S/cdroms.xml")" ""
    check "$1: no cdrom image left on the host" "$(find "$T/images" -name '*.iso' 2>/dev/null)" ""
}
package_fixture
run_driver_env "${PSESS[@]}"
check "package: exit 0" "$RC" "0"
check "package: its two steps, the copy before the snapshot" "$(tr '\n' ' ' <"$S/stages.log")" "$PKG_STEPS "
matches "package: the cdrom in before the start, out after it" "$(tr '\n' '|' <"$S/events")" "virsh attach cdrom $T/images/das-package-system-recovery-A-2tb-[0-9-]+.iso\|.*virsh start.*virsh detach cdrom $T/images/das-package"
has "package: the state sync of the boot after proven" "$OUT" "PROGRESS system-recovery-A-2tb state-sync ok synced 20261226-0400"
no_cdrom_left "package"
check "package: nothing unexpected" "$(file "$S/forbidden")" ""
PAYLOAD_STEP=$(cat "$S/stage.payload.sh") DAS_PACKAGE_STEP=$(cat "$S/stage.das-package.sh")
for sync in "synced 20261225-0400; index current" "FAILED: the marker has no root_series= line" "no state snapshot"; do
    package_fixture
    echo "$sync" >"$S/guest.sync-status"
    run_driver_env "${PSESS[@]}"
    check "package, state sync says '$sync': exit 7" "$RC" "7"
    has "package, state sync says '$sync': stopped there, with both names" "$OUT" "state-sync fail state sync says '$sync'; the newest complete state snapshot on the drive is st.20261226-0400"
    no_cdrom_left "package, state sync says '$sync'"
done
for step in payload das-package; do
    package_fixture
    echo 3 >"$S/stage.$step.rc"
    run_driver_env "${PSESS[@]}"
    check "package, $step fails: exit 7" "$RC" "7"
    check "package, $step fails: nothing after it ran" "$(tail -n 1 "$S/stages.log")" "$step"
    no_cdrom_left "package, $step fails"
done
has "package, das-package stopped: may be half done, said" "$OUT" "may be half-upgraded ('das-package'"
# Stopped by a signal while the OS runs: kept, and session-end clears the
# cdrom -- also once the host's /run is empty (a reboot).
for how in "" rebooted; do
    package_fixture
    touch "$S/stage.payload.hangs"
    WAIT_FILE="$S/stage.payload.sh" DAS_RECOVERY_VM_PAYLOAD_DIR="$T/images" run_interrupted "${PSESS[@]}"
    check "package, interrupted: exit 3, kept" "$RC" "3"
    has "package, interrupted: the cdrom is still in it" "$(file "$S/cdroms.xml")" "das-package-system-recovery-A-2tb-"
    printf 'shut off\n' >"$S/states"
    [[ -z "$how" ]] || rm -f -- "${STATE:?}/system-recovery-A-2tb.cdrom-sdc.xml"
    run_driver_env session-end A
    check "package, session-end${how:+ after a reboot}: exit 0" "$RC" "0"
    no_cdrom_left "package, session-end${how:+ after a reboot}"
done
# A cdrom that will not come out: the disk goes back all the same.
package_fixture
: >"$S/detach_cdrom_fail"
run_driver_env "${PSESS[@]}"
check "package, the cdrom will not come out: exit 5" "$RC" "5"
has "package, the cdrom will not come out: in the summary, with the way out" "$OUT" "Warnings      the package cdrom is still in"
check "package, the cdrom will not come out: lock free" "$(lock_state)" "free"
rm -f -- "${S:?}/detach_cdrom_fail"
run_driver_env session-end A
no_cdrom_left "package, the cdrom left: session-end"
# Another image is never this script's to take out.
package_fixture
printf "<disk type='file' device='cdrom'>\n  <source file='/srv/other.iso'/>\n</disk>\n" >"$S/cdroms.xml"
run_driver_env session-end A
check "package, session-end with another image: exit 1" "$RC" "1"
has "package, session-end with another image: left there" "$(file "$S/cdroms.xml")" "/srv/other.iso"
# Refused before anything is taken.
package_refused() { # $1 the case, $2 the exit, $3 what it says
    check "package, $1: exit $2" "$RC" "$2"
    has "package, $1: says so" "$OUT" "$3"
    check "package, $1: nothing taken" "$(file "$S/flock.calls")$(file "$S/xorriso.log")" ""
}
package_fixture
run_driver_env session A --unattended --package "$PKG" --package-sha256 "${PKG_SHA//[0-9]/0}"
package_refused "another sha256" 1 "package sha256 is $PKG_SHA, not"
for args in "session A --package $PKG --package-sha256 $PKG_SHA" "session A B --unattended --package $PKG --package-sha256 $PKG_SHA" \
    "session A --unattended --package $PKG" "session A --unattended --package ${PKG##*/} --package-sha256 $PKG_SHA"; do
    package_fixture
    read -ra words <<<"$args"
    run_driver_env "${words[@]}"
    package_refused "'${args//"$T"/}'" 2 "--package takes an absolute path"
done
package_fixture
sed -i '/ROOT_SERIES/d' "$S/dump-env"
DAS_RECOVERY_ROOT_SERIES=inherited run_driver_env "${PSESS[@]}"
package_refused "no root series, one inherited" 1 "names no ROOT series"
package_fixture
sed -i "s/^DAS_RECOVERY_SUBDIR=.*/DAS_RECOVERY_SUBDIR='..\/x'/" "$S/dump-env"
run_driver_env "${PSESS[@]}"
package_refused "a series that is no plain name" 1 "is not a plain name"
package_fixture
run_driver_env "${PSESS[@]}" --dry-run
check "package, dry run: exit 0" "$RC" "0"
check "package, dry run: no cdrom built" "$(file "$S/xorriso.log")" ""

echo "--- [recovery_os].package: what every unattended session installs (bd eg4j.32)"
# $1 the file, @ for the case's own directory (default: the package); $2 its
# sha256 (default: the right one). An empty one is not configured.
configured_fixture() {
    local file=${1-"@/das-backup-manager-0.7.23.0-1-x86_64.pkg.tar.zst"}
    package_fixture
    [[ -z "$file" ]] || printf "DAS_RECOVERY_OS_PACKAGE='%s'\n" "${file/@/"$T"}" >>"$S/dump-env"
    [[ -z "${2-$PKG_SHA}" ]] || printf "DAS_RECOVERY_OS_PACKAGE_SHA256='%s'\n" "${2-$PKG_SHA}" >>"$S/dump-env"
}
configured_fixture
run_driver_env session A --unattended
check "configured package: exit 0" "$RC" "0"
check "configured package: the package's steps ran" "$(tr '\n' ' ' <"$S/stages.log")" "$PKG_STEPS "
has "configured package: the file and its hash go into the step" "$(file "$S/stage.payload.sh")" "file=${PKG##*/}"$'\n'"sha=$PKG_SHA"
no_cdrom_left "configured package"
for mode in sequential parallel; do
    configured_fixture
    run_driver_env session A B --unattended --mode "$mode"
    check "configured package, both drives, $mode: exit 0" "$RC" "0"
    check "configured package, both drives, $mode: both got it" "$(grep -c '^das-package$' "$S/stages.log")" "2"
    matches "configured package, both drives, $mode: A's own cdrom" "$(file "$S/xorriso.log")" "das-package-system-recovery-A-2tb-"
    matches "configured package, both drives, $mode: B's own cdrom" "$(file "$S/xorriso.log")" "das-package-system-recovery-B-2tb-"
    no_cdrom_left "configured package, both drives, $mode"
done
# --package on the command line wins, whatever is configured.
configured_fixture "@/gone.pkg.tar.zst"
run_driver_env "${PSESS[@]}"
check "configured package, --package given: exit 0" "$RC" "0"
has "configured package, --package given: that one is installed" "$(file "$S/stage.payload.sh")" "file=${PKG##*/}"
# An attended session never uses it, nor looks at it.
configured_fixture "@/gone.pkg.tar.zst"
printf 'running\nshut off\n' >"$S/states.running"
run_driver_env session A
check "configured package, attended: exit 0" "$RC" "0"
check "configured package, attended: no cdrom made" "$(file "$S/xorriso.log")" ""
# None configured: said once, and an inherited variable is not a configuration.
package_fixture
DAS_RECOVERY_OS_PACKAGE="$PKG" DAS_RECOVERY_OS_PACKAGE_SHA256="$PKG_SHA" run_driver_env session A --unattended
check "no package configured, one inherited: exit 0" "$RC" "0"
check "no package configured, one inherited: no cdrom made" "$(file "$S/xorriso.log")" ""
check "no package configured: said, in one line" "$(grep -c 'none configured (\[recovery_os\].package)' <<<"$OUT")" "1"
# What is configured but cannot be installed is refused, before anything is
# taken -- by a two-drive run too, whose lock its drives would find held.
for words in "A" "A B"; do
    read -ra drives <<<"$words"
    configured_fixture "@/gone.pkg.tar.zst"
    run_driver_env session "${drives[@]}" --unattended
    package_refused "configured, $words, missing" 1 "[recovery_os].package in $T/config.toml: $T/gone.pkg.tar.zst is not a readable file"
    # root reads through mode 000, so only an unprivileged run can make it unreadable
    if ((EUID != 0)); then
        configured_fixture "@/unreadable.pkg.tar.zst"
        printf 'pkg' >"$T/unreadable.pkg.tar.zst"
        chmod 000 "$T/unreadable.pkg.tar.zst"
        run_driver_env session "${drives[@]}" --unattended
        package_refused "configured, $words, unreadable" 1 "[recovery_os].package in $T/config.toml: $T/unreadable.pkg.tar.zst is not a readable file"
    fi
    configured_fixture "@/${PKG##*/}" "${PKG_SHA//[0-9]/0}"
    run_driver_env session "${drives[@]}" --unattended
    package_refused "configured, $words, another sha256" 1 "[recovery_os].package_sha256 in $T/config.toml"
    configured_fixture "@/${PKG##*/}" ""
    run_driver_env session "${drives[@]}" --unattended
    package_refused "configured, $words, without its sha256" 1 "[recovery_os].package and [recovery_os].package_sha256 in $T/config.toml"
    configured_fixture "${PKG##*/}"
    run_driver_env session "${drives[@]}" --unattended
    package_refused "configured, $words, not an absolute path" 1 "[recovery_os].package and [recovery_os].package_sha256 in $T/config.toml"
done
# The first drive's cdrom left in its own VM's definition: the second goes on.
configured_fixture
: >"$S/detach_cdrom_fail"
run_driver_env session A B --unattended
check "configured package, A's cdrom will not come out: exit 5" "$RC" "5"
has "configured package, A's cdrom will not come out: B is started" "$OUT" "went on past: the package's cdrom could not be taken out again"
check "configured package, A's cdrom will not come out: B got it" "$(grep -c '^das-package$' "$S/stages.log")" "2"
rm -f -- "${S:?}/detach_cdrom_fail"

# The steps themselves, against files of the test's own.
mkdir -p "$T/pk/bin" "$T/pk/disc" "$T/pk/usr" "$T/pk/etc"
cat >"$T/pk/bin/pacman" <<'EOF'
#!/bin/bash
echo "pacman $*" >>"$PK/calls"
case "$1" in
    -Qp) cat "$PK/new" ;;
    -Q) cat "$PK/old" ;;
    -U) cp "$PK/marker" "$PK/marker.at-install"; [[ ! -f "$PK/fails" ]] || exit 1; [[ -f "$PK/lies" ]] || cp "$PK/new" "$PK/old" ;;
esac
EOF
cat >"$T/pk/bin/vercmp" <<'EOF'
#!/bin/bash
[[ "$1" != "$2" ]] || { echo 0; exit; }
if [[ "$(printf '%s\n' "$1" "$2" | sort -V | tail -n 1)" == "$1" ]]; then echo 1; else echo -1; fi
EOF
cat >"$T/pk/bin/systemctl" <<'EOF'
#!/bin/bash
echo "systemctl $*" >>"$PK/calls"
EOF
printf '%s\n' "$PAYLOAD_STEP" >"$T/stage.payload.sh"
printf '%s\n' "$DAS_PACKAGE_STEP" >"$T/stage.das-package.sh"
chmod +x "$T/pk/bin/"*
OLD_MARKER=$'label=system-recovery-A-2tb\nbay=1\nprovisioned=20261119-0000'
NEW_MARKER="$OLD_MARKER"$'\ntarget_subdir=recv\nroot_series=root-\nstate_series=st'
pk_fixture() { # $1 the marker, $2 the package's name and version
    rm -f -- "${T:?}/pk/calls" "${T:?}/pk/fails" "${T:?}/pk/lies" "${T:?}/pk/marker.at-install"
    printf '%s' "$1" >"$T/pk/marker"
    echo "das-backup-manager 0.7.24.0.r30.ga4c799ab-1" >"$T/pk/old"
    echo "$2" >"$T/pk/new"
    printf 'pkg' >"$T/pk/disc/${PKG##*/}"
    echo new >"$T/pk/usr/das-recovery-state-sync.service"
    echo old >"$T/pk/etc/das-recovery-state-sync.service"
}
run_pk() { # $1 the step
    RC=0
    OUT="$(PATH="$T/pk/bin:$PATH" PK="$T/pk" PKG_DIR="$T/pk/run" PKG_DISC="$T/pk/disc" MARKER="$T/pk/marker" \
        UNIT_FROM="$T/pk/usr" UNIT_TO="$T/pk/etc" sh "$T/stage.$1.sh" 2>&1)" || RC=$?
}
NEW_PKG="das-backup-manager 0.7.24.0.r99.gbbbbbbbb-1"
pk_fixture "$OLD_MARKER" "$NEW_PKG"
run_pk payload
check "payload step: exit 0" "$RC" "0"
check "payload step: the marker untouched" "$(cat "$T/pk/marker")" "$OLD_MARKER"
run_pk das-package
check "das-package step: exit 0" "$RC" "0"
check "das-package step: the marker's lines there BEFORE pacman -U, the old ones kept" "$(cat "$T/pk/marker.at-install")" "$NEW_MARKER"
check "das-package step: the unit's copy refreshed" "$(cat "$T/pk/etc/das-recovery-state-sync.service")" "new"
has "das-package step: the version read back" "$OUT" "installed: $NEW_PKG"
run_pk das-package
check "das-package step, again: exit 0" "$RC" "0"
has "das-package step, again: says it was not installed again" "$OUT" "is already installed: not installed again"
check "das-package step, again: no line twice" "$(cat "$T/pk/marker")" "$NEW_MARKER"
touch "$T/pk/fails"
run_pk das-package
check "das-package step, pacman fails: exit 1" "$RC" "1"
pk_fixture "$OLD_MARKER" "$NEW_PKG"
touch "$T/pk/lies"
run_pk das-package
check "das-package step, pacman says done but the old one stays: exit 1" "$RC" "1"
has "das-package step, the old one stays: both named" "$OUT" "installed is 'das-backup-manager 0.7.24.0.r30.ga4c799ab-1', not '$NEW_PKG'"
payload_refused() { # $1 the case, $2 what it says
    run_pk payload
    check "payload step, $1: exit 3" "$RC" "3"
    has "payload step, $1: says so" "$OUT" "$2"
}
pk_fixture "$OLD_MARKER" "das-backup-manager 0.7.24.0.r12.gcccccccc-1"
payload_refused "an older version" "is older than the installed"
pk_fixture "$OLD_MARKER" "btrbk 9.9-1"
payload_refused "another package" "is the package btrbk, not das-backup-manager"
pk_fixture "$OLD_MARKER"$'\nroot_series=other' "$NEW_PKG"
payload_refused "a marker that says otherwise" "says root_series=other, the host's configuration root_series=root-"
pk_fixture "$OLD_MARKER" "$NEW_PKG"
printf 'changed' >"$T/pk/disc/${PKG##*/}"
payload_refused "another sha256" "-- refused"
rm -f -- "${T:?}/pk/marker"
payload_refused "no marker" "not a drive provision made"

provision_fixture
run_driver_env "${PROV[@]}" --dry-run
check "provision dry run: exit 0" "$RC" "0"
has "provision dry run: names the drive and its serial" "$OUT" "(drive A): serial SERIAL04"
has "provision dry run: the bay and hostname from display_name" "$OUT" "bay 1, hostname das-recovery-bay1, ESP label RECOV-ESP-1"
has "provision dry run: the entry titles" "$OUT" "CachyOS Emergency Recovery (Bay 1)"
matches "provision dry run: the package count" "$OUT" "packages: [0-9]+"
has "provision dry run: the ISO pinned" "$OUT" "iso sha256 ok"
has "provision dry run: the package pinned" "$OUT" "package sha256 ok"
has "provision dry run: the steps in order" "$OUT" "steps: egress payload capture replace-os pacstrap configure package bootloader repos verify unmount, then the first boot, delete-replaced"
has "provision dry run: no history for the other drive is a warning" "$OUT" "WARNING: system-recovery-B-2tb has no session in the history"
lacks "provision dry run: nothing booted" "$(file "$S/virsh.calls")" "start"
lacks "provision dry run: no disk attached" "$(file "$S/virsh.calls")" "attach"
check "provision dry run: no payload built" "$(file "$S/xorriso.log")" ""
check "provision dry run: no payload directory" "$([[ -e "$T/images" ]] && echo present || echo absent)" "absent"
check "provision dry run: no history written" "$(file "$H")" ""
check "provision dry run: no lock taken" "$(file "$S/flock.calls")" ""

provision_fixture
PROV_ENV=(DAS_RECOVERY_VM_ISO_SHA256=0000 DAS_RECOVERY_VM_PAYLOAD_DIR="$T/images" DAS_CONFIG="$T/config.toml")
run_driver_env "${PROV[@]}" --dry-run
check "provision, iso sha256 mismatch: exit 1" "$RC" "1"
has "provision, iso sha256 mismatch: names both" "$OUT" "iso sha256 is $ISO_SHA, not the pinned 0000"

provision_fixture
run_driver_env "${PROV[@]}" --package-sha256 1111 --dry-run
check "provision, package sha256 mismatch: exit 1" "$RC" "1"
has "provision, package sha256 mismatch: named" "$OUT" "package sha256 is $PKG_SHA, not 1111"

provision_fixture
cp "$PKG" "$T/das backup.pkg.tar.zst"
run_driver_env provision A --iso "$ISO" --package "$T/das backup.pkg.tar.zst" --package-sha256 "$PKG_SHA" --authorized-keys "$KEYS" --dry-run
check "provision, a package file name with a space: exit 1" "$RC" "1"
has "provision, a package file name with a space: refused" "$OUT" "the package's file name 'das backup.pkg.tar.zst' is not one word"

provision_fixture
: >"$KEYS"
run_driver_env "${PROV[@]}" --dry-run
check "provision, empty authorized_keys: exit 1" "$RC" "1"
has "provision, empty authorized_keys: refused" "$OUT" "authorized-keys file is empty: a drive with sshd and no key is unreachable"

provision_fixture
run_driver_env "${PROV[@]}" --also-replace nvme --dry-run
check "provision, --also-replace not an archive: exit 1" "$RC" "1"
has "provision, --also-replace not an archive: refused on the host" "$OUT" "--also-replace nvme: only @.archive.* names, one per option"

provision_fixture
run_driver_env "${PROV[@]}" --also-replace @.archive.20260101-0101.replaced.20261013-010203 --dry-run
check "provision, --also-replace of a set-aside archive: exit 1" "$RC" "1"
has "provision, --also-replace of a set-aside archive: refused" "$OUT" "only @.archive.* names, one per option"

provision_fixture
run_driver_env "${PROV[@]}" --also-replace @.archive.20260101-0101 --also-replace @.archive.20260202-0202 --dry-run
check "provision, two archives: exit 0" "$RC" "0"
has "provision, two archives: both named" "$OUT" "also replacing: @.archive.20260101-0101 @.archive.20260202-0202"

provision_fixture
run_driver_env provision A --iso "$ISO" --dry-run
check "provision without --package: exit 2" "$RC" "2"
run_driver_env provision --iso "$ISO" --dry-run
check "provision without a drive: exit 2" "$RC" "2"

provision_fixture
run_driver_env provision primary-22tb --iso "$ISO" --package "$PKG" --package-sha256 "$PKG_SHA" --authorized-keys "$KEYS" --dry-run
check "provision of the primary: exit 1" "$RC" "1"
has "provision of the primary: only a mirror" "$OUT" "only a role = \"mirror\" recovery drive"

provision_fixture
sed -i '/^DAS_TARGET_1_DISPLAY_NAME=/d' "$S/dump-env"
run_driver_env "${PROV[@]}" --dry-run
check "provision, no display_name: exit 1" "$RC" "1"
has "provision, no display_name: no bay" "$OUT" "no bay number in the display_name of system-recovery-A-2tb"

provision_fixture
printf '{"label":"system-recovery-B-2tb","start":1791860000,"end":1791863600,"mode":"single","unattended":true,"outcome":"failed","exit":7,"overridden":false,"kernel":null,"stopped_at":"upgrade"}\n' >>"$H"
run_driver_env "${PROV[@]}" --dry-run
check "provision, the other drive's last session failed: exit 1" "$RC" "1"
has "provision, the other drive failed: never two drives down" "$OUT" "system-recovery-B-2tb's last session was failed (stopped at upgrade): never two recovery drives down at once"

echo "--- provision: the installation's own documents, in dump-env's DAS_RECOVERY_OS_LOCAL_DOCS_DIR (bd 5237.6)"
provision_fixture
mkdir -p "$T/local-docs"
printf 'filled in\n' >"$T/local-docs/DISASTER-RECOVERY-GUIDE.md"
ln -s "$T/config.toml" "$T/local-docs/EMERGENCY-QUICK-REFERENCE.md"
run_driver_env "${PROV[@]}" --dry-run
check "provision, a symlink among the local documents: exit 1" "$RC" "1"
has "provision, a symlink among the local documents: named" "$OUT" "EMERGENCY-QUICK-REFERENCE.md' is not a readable regular file"
lacks "provision, a symlink among the local documents: nothing booted" "$(file "$S/virsh.calls")" "start"
check "provision, a symlink among the local documents: no lock taken" "$(file "$S/flock.calls")" ""
provision_fixture # a new $T: the documents are made again, without the symlink
mkdir -p "$T/local-docs"
printf 'filled in\n' >"$T/local-docs/DISASTER-RECOVERY-GUIDE.md"
printf 'top: @\ntop: @home\npackage: linux-cachyos 7.2.9-1\n' >"$S/stage.capture.out"
run_driver_env "${PROV[@]}"
check "provision with local documents: exit 0" "$RC" "0"
has "provision with local documents: package is told where they are" "$(file "$S/stage.package.sh")" "export DAS_INSTALL_LOCAL_DOCS=/run/das-provision/payload/docs"
has "provision with local documents: and where they go on the drive" "$(file "$S/stage.package.sh")" "DAS_INSTALL_LOCAL_DOCS_DEST=$T/local-docs"
# The old place, docs/ beside config.toml, is setup --upgrade's to move: left
# there, provision refuses rather than carry nothing.
provision_fixture
mkdir -p "$T/docs"
printf 'filled in\n' >"$T/docs/DISASTER-RECOVERY-GUIDE.md"
run_driver_env "${PROV[@]}" --dry-run
check "provision, documents left in docs/ beside config.toml: exit 1" "$RC" "1"
has "provision, documents left in docs/: says setup --upgrade moves them" "$OUT" "btrdasd setup --upgrade"
has "provision, documents left in docs/: names where to" "$OUT" "$T/local-docs"
lacks "provision, documents left in docs/: nothing booted" "$(file "$S/virsh.calls")" "start"
# btrdasd could not resolve the directory: its reason, and nothing touched.
LOCAL_DOCS_ENV="DAS_RECOVERY_OS_LOCAL_DOCS_ERROR='recovery_os.local_docs_dir /x is inside /x'"
provision_fixture
run_driver_env "${PROV[@]}" --dry-run
check "provision, the documents' directory unresolved: exit 1" "$RC" "1"
has "provision, the documents' directory unresolved: btrdasd's reason" "$OUT" "is inside /x"
# A btrdasd older than this script prints neither line.
LOCAL_DOCS_ENV=""
provision_fixture
run_driver_env "${PROV[@]}" --dry-run
check "provision, dump-env names no documents' directory: exit 1" "$RC" "1"
has "provision, dump-env names no documents' directory: said" "$OUT" "DAS_RECOVERY_OS_LOCAL_DOCS_DIR"
# Re-checked as config.rs checks it: it reaches the installer's shell.
LOCAL_DOCS_ENV="DAS_RECOVERY_OS_LOCAL_DOCS_DIR='/a b'"
provision_fixture
run_driver_env "${PROV[@]}" --dry-run
check "provision, a documents' directory that is not a plain path: exit 1" "$RC" "1"
unset LOCAL_DOCS_ENV

echo "--- provision: the new OS's account comes from config.toml, no built-in name"
for bad_user in "" Root "a;reboot" root; do
    INSTALL_USER_CFG=$bad_user
    provision_fixture
    run_driver_env "${PROV[@]}" --dry-run
    check "provision, install_user '$bad_user': exit 1" "$RC" "1"
    has "provision, install_user '$bad_user': names the setting" "$OUT" "install_user"
    lacks "provision, install_user '$bad_user': nothing booted" "$(file "$S/virsh.calls")" "start"
    check "provision, install_user '$bad_user': no lock taken" "$(file "$S/flock.calls")" ""
    check "provision, install_user '$bad_user': no payload built" "$(file "$S/xorriso.log")" ""
done
INSTALL_USER_CFG=
provision_fixture
run_driver_env "${PROV[@]}" --dry-run
has "provision, install_user unset: says where to set it" "$OUT" "set install_user under [recovery_os]"
unset INSTALL_USER_CFG

# The installer writes the backup series into the drive's marker, and reads
# them only once the old OS is aside: a configuration without one is refused
# before anything is held or booted (bd uk3v.11).
for k in SUBDIR ROOT_SERIES STATE_SERIES; do
    provision_fixture
    sed -i "/^DAS_RECOVERY_$k=/d" "$S/dump-env"
    run_driver_env "${PROV[@]}"
    check "provision, no DAS_RECOVERY_$k: exit 1" "$RC" "1"
    has "provision, no DAS_RECOVERY_$k: says which" "$OUT" "names no ${k%_SERIES} series"
    lacks "provision, no DAS_RECOVERY_$k: nothing booted" "$(file "$S/virsh.calls")" "start"
    check "provision, no DAS_RECOVERY_$k: no lock taken" "$(file "$S/flock.calls")" ""
    check "provision, no DAS_RECOVERY_$k: nothing held" "$(file "$S/holder.calls")" ""
    check "provision, no DAS_RECOVERY_$k: no payload built" "$(file "$S/xorriso.log")" ""
done
provision_fixture
sed -i "s/^DAS_RECOVERY_SUBDIR=.*/DAS_RECOVERY_SUBDIR='..\/x'/" "$S/dump-env"
run_driver_env "${PROV[@]}" --dry-run
check "provision, a series that is no plain name: exit 1" "$RC" "1"
has "provision, a series that is no plain name: says so" "$OUT" "is not a plain name"

provision_fixture
{
    printf '{"label":"system-recovery-B-2tb","start":1791860000,"end":1791863600,"mode":"single","unattended":true,"outcome":"failed","exit":7,"overridden":false,"kernel":null,"stopped_at":"upgrade"}\n'
    printf '{"label":"system-recovery-B-2tb","start":1791870000,"end":1791873600,"mode":"single","unattended":true,"outcome":"clean","exit":0,"overridden":false,"kernel":"7.2.9-1-cachyos","stopped_at":null}\n'
    printf '{"label":"system-recovery-A-2tb","start":1791880000,"end":1791883600,"mode":"single","unattended":true,"outcome":"failed","exit":7,"overridden":false,"kernel":null,"stopped_at":"upgrade"}\n'
} >>"$H"
run_driver_env "${PROV[@]}" --dry-run
check "provision, the other drive's LAST session clean (an earlier failed, this drive failed): exit 0" "$RC" "0"
lacks "provision, the other drive clean: no history warning" "$OUT" "has no session in the history"

# The other drive must be a usable fallback (operator, 2026-10-13): its last
# session clean or warnings, its record no or may. Today's real state: B's
# record says may (A to be rebuilt); A's last session warnings and its record
# may (B to be rebuilt) -- both must pass.
provision_fixture
write_state 4 "$(record_agent system-recovery-A-2tb may "$AGENT_ON")" "$(record_agent system-recovery-B-2tb may "$AGENT_ON")"
run_driver_env "${PROV[@]}" --dry-run
check "provision A, B's record says may: exit 0 (a usable fallback)" "$RC" "0"
provision_fixture
write_state 4 "$(record_agent system-recovery-A-2tb may "$AGENT_ON")" "$(record_agent system-recovery-B-2tb may "$AGENT_ON")"
printf '{"label":"system-recovery-A-2tb","start":1791880000,"end":1791883600,"mode":"single","unattended":false,"outcome":"warnings","exit":5,"overridden":false,"kernel":null,"stopped_at":null}\n' >>"$H"
run_driver_env provision B --iso "$ISO" --package "$PKG" --package-sha256 "$PKG_SHA" --authorized-keys "$KEYS" --dry-run
check "provision B, A's last session warnings and record may: exit 0" "$RC" "0"
has "provision B: its own bay" "$OUT" "bay 4, hostname das-recovery-bay4, ESP label RECOV-ESP-4"

provision_fixture
write_state 4 "$(record_agent system-recovery-A-2tb no "$AGENT_ON")" "$(record_agent system-recovery-B-2tb will "$AGENT_ON")"
run_driver_env "${PROV[@]}" --dry-run
check "provision, the other drive's record says will: exit 1" "$RC" "1"
has "provision, the other drive's record will: why" "$OUT" "system-recovery-B-2tb's boot record is will: booted in an emergency it would run btrbk against the backups -- not a fallback; never two recovery drives down at once"

provision_fixture
write_state 4 "$(record_agent system-recovery-A-2tb no "$AGENT_ON")"
run_driver_env "${PROV[@]}" --dry-run
check "provision, the other drive has no record: exit 1" "$RC" "1"
has "provision, the other drive has no record: why" "$OUT" "system-recovery-B-2tb's boot record is absent"

provision_fixture
printf '{"label":"system-recovery-B-2tb","start":1791880000,"end":1791883600,"mode":"single","unattended":true,"outcome":"kept","exit":3,"overridden":false,"kernel":null,"stopped_at":null}\n' >>"$H"
run_driver_env "${PROV[@]}" --dry-run
check "provision, the other drive's last session kept: exit 1" "$RC" "1"
has "provision, the other drive kept: never two down" "$OUT" "system-recovery-B-2tb's last session was kept: never two recovery drives down at once"

provision_fixture
write_state 4 "$(record_agent system-recovery-A-2tb will "$AGENT_ON")" "$(record_agent system-recovery-B-2tb no "$AGENT_ON")"
run_driver_env "${PROV[@]}" --dry-run
check "provision of a drive whose own record says will: exit 0 (its OS is the one replaced)" "$RC" "0"

provision_fixture
rm "${T:?}/config.toml"
run_driver_env "${PROV[@]}" --dry-run
check "provision without a readable config.toml: exit 1" "$RC" "1"
has "provision without a readable config.toml: refused before anything" "$OUT" "cannot read $T/config.toml: the payload carries it"

provision_fixture
rm "${T:?}/bin/xorriso"
# The host may have xorriso: a PATH of every host tool but it.
mkdir -p "$T/noxorriso"
for tool in $(compgen -c | sort -u); do
    [[ "$tool" != xorriso ]] || continue
    src=$(type -P "$tool") || continue
    ln -sf "$src" "$T/noxorriso/$tool"
done
DRIVER_PATH="$T/bin:$T/noxorriso" run_driver_env "${PROV[@]}" --dry-run
check "provision without xorriso: exit 1" "$RC" "1"
has "provision without xorriso: names the package" "$OUT" "xorriso is not installed (package libisoburn): the payload cdrom cannot be built"

provision_fixture
rm "${T:?}/usr/lib/das-backup/recovery-os-install.sh"
run_driver_env "${PROV[@]}" --dry-run
check "provision without the installer beside it: exit 1" "$RC" "1"
has "provision without the installer: says where it looked" "$OUT" "recovery-os-install.sh is not installed beside"

provision_fixture
run_driver_env "${PROV[@]}" --dry-run --detach
check "provision --dry-run --detach: usage" "$RC" "2"

echo "--- provision: Phase 2 steps and Phase 3 proof (plan 2, Task 3b)"
PSTEPS="egress payload capture replace-os pacstrap configure package bootloader repos verify unmount delete-replaced "
CAPDIR_A="$T/var/lib/das-backup/recovery-os-provision/system-recovery-A-2tb"
prov_events() { tr '\n' '|' <"$S/events"; }
provision_fixture
CAPDIR_A="$T/var/lib/das-backup/recovery-os-provision/system-recovery-A-2tb"
printf 'top: @\ntop: @home\ntop: @.archive.20260301-1200\npackage: linux-cachyos 7.2.9-1\n' >"$S/stage.capture.out"
run_driver_env "${PROV[@]}"
check "provision: exit 0" "$RC" "0"
check "provision: the steps in order, then the first boot's delete" "$(tr '\n' ' ' <"$S/stages.log")" "$PSTEPS"
has "provision: the live ISO attached read-only, boot order 1" "$(file "$S/attach.log")" "<source file='$ISO'/>
  <target dev='sdb' bus='sata'/>
  <readonly/>
  <boot order='1'/>"
has "provision: the payload attached read-only, boot order 3" "$(file "$S/attach.log")" "<target dev='sdc' bus='sata'/>
  <readonly/>
  <boot order='3'/>"
has "provision: the disk at boot order 2 for the install" "$(file "$S/attach.log")" "<target dev='sda' bus='sata'/>
  <boot order='2'/>"
has "provision: the disk at boot order 1 for the first boot" "$(file "$S/attach.log")" "<target dev='sda' bus='sata'/>
  <boot order='1'/>"
# libvirt refuses an attach whose boot order another device of the domain
# already holds ("boot order 2 is already used by another device") -- found
# on a scratch drive (bd eg4j.2): the NIC's order must be one no attach uses,
# at the install boot or at the first boot.
nic_order="$(sed -n "/<interface /,/<\/interface>/s/.*<boot order='\([0-9]*\)'\/>.*/\1/p" "$REPO/packaging/libvirt/recovery-os-updater.xml")"
matches "provision: the template's NIC has a boot order to compare" "$nic_order" "^[0-9][0-9]*$"
lacks "provision: no attach takes the NIC's boot order" "$(file "$S/attach.log")" "<boot order='$nic_order'/>"
matches "provision: the live ISO detached between the two starts" "$(prov_events)" "virsh start\|.*virsh detach cdrom $ISO\|.*virsh start\|"
matches "provision: started twice" "$(grep -c '^virsh start' "$S/events")" "^2$"
has "provision: replace-os gets the UUID" "$(file "$S/stage.replace-os.sh")" "DAS_INSTALL_UUID=5eed0008-0000-4000-8000-000000000008"
has "provision: replace-os gets p1's PARTUUID" "$(file "$S/stage.replace-os.sh")" "DAS_INSTALL_ESP_PARTUUID=5eed0025-0000-4000-8000-000000000025"
has "provision: replace-os gets the bay's ESP label" "$(file "$S/stage.replace-os.sh")" "DAS_INSTALL_ESP_LABEL=RECOV-ESP-1"
STAMP_LINE=$(grep -o 'DAS_INSTALL_STAMP=[0-9]\{8\}-[0-9]\{6\}' "$S/stage.replace-os.sh" 2>/dev/null | head -n 1) || STAMP_LINE=""
matches "provision: replace-os gets a stamp" "$STAMP_LINE" "^DAS_INSTALL_STAMP=[0-9]{8}-[0-9]{6}$"
has "provision: delete-replaced gets the same stamp" "$(file "$S/stage.delete-replaced.sh")" "$STAMP_LINE"
has "provision: verify gets the config from the payload" "$(file "$S/stage.verify.sh")" "DAS_INSTALL_CONFIG=/run/das-provision/payload/config.toml"
has "provision: configure gets the account from config.toml" "$(file "$S/stage.configure.sh")" "export DAS_INSTALL_USER=recovery"
has "provision: replace-os gets the account too (it refuses without one)" "$(file "$S/stage.replace-os.sh")" "export DAS_INSTALL_USER=recovery"
lacks "provision: no local documents, none passed" "$(file "$S/stage.package.sh")" "DAS_INSTALL_LOCAL_DOCS"
has "provision: each step runs the installer from the payload" "$(file "$S/stage.pacstrap.sh")" "/run/das-provision/payload/recovery-os-install.sh pacstrap"
has "provision: the payload step checks its sums" "$(file "$S/stage.payload.sh")" "sha256sum -c"
has "provision: repos runs the pipeline's own check against the new root" "$(file "$S/stage.repos.sh")" "PACMAN_CONF=/mnt/target/etc/pacman.conf"
has "provision: the payload holds the installer, package, keys and config" "$(file "$S/xorriso.log")" "-V DAS-PROVISION"
has "provision: the first boot's proof" "$OUT" "PROGRESS system-recovery-A-2tb first-boot ok"
has "provision: kernel read" "$OUT" "PROGRESS system-recovery-A-2tb kernel ok 7.2.9-1-cachyos"
has "provision: the sync unit's first-boot status" "$OUT" "state sync: no state snapshot (as expected before the next backup)"
has "provision: no database yet" "$OUT" "no backup index yet (as expected: the sync unit copied nothing)"
has "provision: desktop proven" "$OUT" "desktop: kwin_wayland and plasmashell running; screenshot $T/run/das-recovery-os-vm/provision-"
has "provision: the live system's guard said" "$OUT" "guard: engaged in the live system"
has "provision: the capture kept" "$(cat "$CAPDIR_A"/*/capture.txt 2>/dev/null)" "top: @.archive.20260301-1200"
has "provision: the old record kept beside it" "$(cat "$CAPDIR_A"/*/record.json 2>/dev/null)" '"btrbk_at_boot"'
has "provision: the first-boot line says there was no state to sync" "$OUT" "first-boot ok kernel 7.2.9-1-cachyos, desktop up, no state yet"
has "provision: the live system's row says it booted" "$OUT" "Live system   guard: engaged in the live system"
lacks "provision, exit 0: no cause named" "$OUT" "Needs a look"
has "provision: the last line" "$OUT" "Provisioned system-recovery-A-2tb: back in service only after the next backup run records it"
has "provision: history mode" "$(file "$H")" '"mode":"provision"'
has "provision: history stamp" "$(file "$H")" "\"stamp\":\"${STAMP_LINE#DAS_INSTALL_STAMP=}\""
has "provision: history clean" "$(file "$H")" '"outcome":"clean"'
check "provision: the payload ISO removed" "$(find "$T/images" -mindepth 1 2>/dev/null | wc -l)" "0"
check "provision: no cdrom left in the definition" "$(file "$S/cdroms.xml")" ""
has "provision: given back" "$(prov_events)" "virsh detach|"
check "provision: nothing forbidden" "$(file "$S/forbidden")" ""

provision_fixture
echo 2 >"$S/stage.pacstrap.rc"
run_driver_env "${PROV[@]}"
check "provision, pacstrap fails: exit 7" "$RC" "7"
has "provision, pacstrap fails: named" "$OUT" "stopped at pacstrap"
has "provision, pacstrap fails: the live system was booted, said" "$OUT" "Live system   booted; its guest agent answered"
has "provision, pacstrap fails: no kernel of an OS never booted" "$OUT" "Kernel        not read (the new OS was not booted)"
capdir=$(find "$T/var/lib/das-backup/recovery-os-provision/system-recovery-A-2tb" -mindepth 1 -maxdepth 1 -type d 2>/dev/null) || capdir=""
check "provision, pacstrap fails: the capture directory, once" "$(grep '^  Capture ' <<<"$OUT" || :)" "  Capture       $capdir"
has "provision, pacstrap fails: the set-aside name carries the whole stamp" "$OUT" "the old OS is set aside as *.replaced.${capdir##*/}; "
lacks "provision, pacstrap fails: nothing after it" "$(file "$S/stages.log")" "configure"
lacks "provision, pacstrap fails: nothing deleted" "$(file "$S/stages.log")" "delete-replaced"
has "provision, pacstrap fails: how to undo" "$OUT" "provision system-recovery-A-2tb --undo --iso"
has "provision, pacstrap fails: history failed" "$(file "$H")" '"outcome":"failed"'
has "provision, pacstrap fails: stopped_at" "$(file "$H")" '"stopped_at":"pacstrap"'
check "provision, pacstrap fails: started once" "$(grep -c '^virsh start' "$S/events")" "1"
check "provision, pacstrap fails: the payload ISO removed" "$(find "$T/images" -mindepth 1 2>/dev/null | wc -l)" "0"
check "provision, pacstrap fails: no cdrom left" "$(file "$S/cdroms.xml")" ""
has "provision, pacstrap fails: given back" "$(prov_events)" "virsh detach|"

# the installer's bootloader step runs after the old OS was set aside: a stop
# there is one undo is for, never "nothing changed"
provision_fixture
echo 2 >"$S/stage.bootloader.rc"
run_driver_env "${PROV[@]}"
check "provision, the bootloader step fails: exit 7" "$RC" "7"
has "provision, the bootloader step fails: named" "$OUT" "stopped at bootloader"
has "provision, the bootloader step fails: how to undo" "$OUT" "provision system-recovery-A-2tb --undo --iso"
lacks "provision, the bootloader step fails: never 'nothing changed'" "$OUT" "nothing on the drive was changed"

provision_fixture
: >"$S/guard-silent-phase2"
run_driver_env "${PROV[@]}"
check "provision, the guard silent in the live system: not a stop" "$RC" "0"
has "provision, the guard silent in the live system: said" "$OUT" "guard: silent in the live system (expected: it has no das-vm-guard unit)"
check "provision, the guard silent in the live system: every step" "$(tr '\n' ' ' <"$S/stages.log")" "$PSTEPS"

provision_fixture
: >"$S/guard-silent-phase3"
run_driver_env "${PROV[@]}"
check "provision, the guard silent at the first boot: exit 7" "$RC" "7"
has "provision, the guard silent at the first boot: named" "$OUT" "stopped at first-boot"
lacks "provision, the guard silent at the first boot: nothing deleted" "$(file "$S/stages.log")" "delete-replaced"

provision_fixture
: >"$S/agent-down-phase3"
printf 'shut off\n' >"$S/states.after_shutdown" # no agent: off by ACPI
run_driver_env "${PROV[@]}"
check "provision, no agent at the first boot: exit 7" "$RC" "7"
has "provision, no agent at the first boot: named" "$OUT" "stopped at first-boot"
lacks "provision, no agent at the first boot: nothing deleted" "$(file "$S/stages.log")" "delete-replaced"

# The live system was started and its agent never answered: the summary must
# not say it was not booted (bd DAS-Backup-Manager-eg4j.40).
provision_fixture
: >"$S/agent-down-phase2"
printf 'shut off\n' >"$S/states.after_shutdown" # no agent: off by ACPI
run_driver_env "${PROV[@]}"
check "provision, no agent in the live system: exit 7" "$RC" "7"
has "provision, no agent in the live system: stopped at boot" "$OUT" "stopped at boot"
has "provision, no agent in the live system: it was started, said" "$OUT" "Live system   started; its guest agent never answered"

provision_fixture
printf 'sddm\n' >"$S/guest.pgrep"
run_driver_env "${PROV[@]}"
check "provision, no desktop: exit 7" "$RC" "7"
has "provision, no desktop: named" "$OUT" "kwin_wayland or plasmashell is not running"
lacks "provision, no desktop: nothing deleted" "$(file "$S/stages.log")" "delete-replaced"

# The drive keeps p2, so a first boot finds the das-state snapshots the
# state pass already sent (drive A held das-state.20261012T1533 on 10-12): the
# sync unit's status must agree with what the drive holds, either way.
provision_fixture
printf 'synced 20261012T1533\n' >"$S/guest.sync-status"
printf 'das-state.20261012T1533\n' >"$S/guest.das-state"
: >"$S/guest.db"
run_driver_env "${PROV[@]}"
check "provision, the first boot synced the drive's newest state: exit 0" "$RC" "0"
has "provision, the first boot synced: said" "$OUT" "state sync: synced das-state.20261012T1533, the newest complete state snapshot on the drive; the backup index is there"
has "provision, the first boot synced: then deleted the old OS" "$(file "$S/stages.log")" "delete-replaced"
provision_fixture
printf 'synced 20261012T1533; catch-up index running (data 20261013T0300)\n' >"$S/guest.sync-status"
printf 'das-state.20261012T1533\n' >"$S/guest.das-state"
: >"$S/guest.db"
run_driver_env "${PROV[@]}"
check "provision, synced with a catch-up: exit 0" "$RC" "0"
provision_fixture
printf 'synced 20261012T0348\n' >"$S/guest.sync-status"
printf 'das-state.20261012T1533\n' >"$S/guest.das-state"
: >"$S/guest.db"
run_driver_env "${PROV[@]}"
check "provision, synced an older state than the drive's newest: exit 7" "$RC" "7"
has "provision, synced an older state: said" "$OUT" "state sync says it synced das-state.20261012T0348, but the newest complete state snapshot on the drive is das-state.20261012T1533"
lacks "provision, synced an older state: nothing deleted" "$(file "$S/stages.log")" "delete-replaced"
provision_fixture
printf 'synced 20261012T1533\n' >"$S/guest.sync-status"
printf 'das-state.20261012T1533\n' >"$S/guest.das-state"
run_driver_env "${PROV[@]}"
check "provision, synced but no index: exit 7" "$RC" "7"
has "provision, synced but no index: said" "$OUT" "state sync says synced, but there is no backup index"
provision_fixture
printf 'das-state.20261012T1533\n' >"$S/guest.das-state"
run_driver_env "${PROV[@]}"
check "provision, no state found but the drive holds one: exit 7" "$RC" "7"
has "provision, no state found but the drive holds one: said" "$OUT" "state sync found no state snapshot, but the drive holds das-state.20261012T1533"
provision_fixture
printf 'failed: no received root- snapshot\n' >"$S/guest.sync-status"
run_driver_env "${PROV[@]}"
check "provision, the sync unit failed: exit 7" "$RC" "7"
has "provision, the sync unit failed: quoted" "$OUT" "state sync says 'failed: no received root- snapshot'"
lacks "provision, the sync unit failed: nothing deleted" "$(file "$S/stages.log")" "delete-replaced"

provision_fixture
: >"$S/guest.db"
run_driver_env "${PROV[@]}"
check "provision, a database after the first boot: exit 7" "$RC" "7"
has "provision, a database after the first boot: said" "$OUT" "a database exists after the first boot"

provision_fixture
: >"$S/stage.capture.out"
run_driver_env "${PROV[@]}"
check "provision, the capture printed nothing: exit 7" "$RC" "7"
has "provision, the capture printed nothing: named" "$OUT" "stopped at capture"
has "provision, the capture printed nothing: nothing changed" "$OUT" "nothing on the drive was changed"
lacks "provision, the capture printed nothing: nothing set aside" "$(file "$S/stages.log")" "replace-os"

provision_fixture
echo 2 >"$S/stage.delete-replaced.rc"
run_driver_env "${PROV[@]}"
check "provision, delete-replaced fails: exit 7" "$RC" "7"
has "provision, delete-replaced fails: named" "$OUT" "stopped at delete-replaced"
has "provision, delete-replaced fails: the new OS stands" "$OUT" "the new OS booted and is proven"
has "provision, delete-replaced fails: how, in the new OS" "$OUT" "DAS_INSTALL_UUID=5eed0008-0000-4000-8000-000000000008 DAS_INSTALL_STAMP="
has "provision, delete-replaced fails: the installed installer" "$OUT" "/usr/lib/das-backup/recovery-os-install.sh delete-replaced"
lacks "provision, delete-replaced fails: never the deleted payload" "$OUT" "from the payload"

provision_fixture
: >"$S/detach_cdrom_fail"
run_driver_env "${PROV[@]}" 
check "provision, the live ISO cannot be detached: exit 7" "$RC" "7"
has "provision, the live ISO cannot be detached: named" "$OUT" "stopped at first-boot"
check "provision, the live ISO cannot be detached: started once" "$(grep -c '^virsh start' "$S/events")" "1"

echo "--- a provision restarts the drive's clean-run streak"
provision_fixture
for i in 1 2 3; do
    printf '{"label":"system-recovery-A-2tb","start":179186%s000,"end":179186%s600,"mode":"single","unattended":true,"outcome":"clean","exit":0,"overridden":false,"kernel":"k","stopped_at":null}\n' "$i" "$i" >>"$H"
done
run_driver_env clean-runs A
check "clean runs before a provision" "$(tail -n 1 <<<"$OUT")" "3"
printf '{"label":"system-recovery-A-2tb","start":1791870000,"end":1791873600,"mode":"provision","unattended":false,"outcome":"clean","exit":0,"overridden":false,"kernel":"k","stopped_at":null,"stamp":"20261013-010203","also_replace":[]}\n' >>"$H"
run_driver_env clean-runs A
check "clean runs after a provision: a new OS starts at 0" "$(tail -n 1 <<<"$OUT")" "0"

echo "--- the first boot's state proof, run against a drive's top level"
# The script as the driver hands it to the guest; findmnt, mount and umount
# stubbed, btrfs answering from marker files in each candidate directory.
PROOF_SH="$T/proof.sh"
( source "$REPO/scripts/recovery-os-vm.sh"; proof_newest_state ) >"$PROOF_SH"
run_proof() { # the top level is $T/ptop (the stub mount binds nothing)
    mkdir -p "$T/pbin"
    printf '#!/bin/sh\necho "/dev/sdz2[/@]"\n' >"$T/pbin/findmnt"
    printf '#!/bin/sh\nexit 0\n' >"$T/pbin/mount"
    printf '#!/bin/sh\nexit 0\n' >"$T/pbin/umount"
    cat >"$T/pbin/btrfs" <<'STUB'
#!/bin/sh
[ "$1 $2" = "subvolume show" ] || exit 9
[ -d "$3" ] || exit 1
printf '\tFlags: \t\t\t%s\n\tReceived UUID: \t\t%s\n' "$(cat "$3/.flags" 2>/dev/null || echo -)" "$(cat "$3/.received" 2>/dev/null || echo -)"
STUB
    chmod +x "$T/pbin/"*
    sed "s|top=/run/das-provision/proof|top=$T/ptop|" "$PROOF_SH" >"$T/proof.run.sh"
    RC=0
    OUT=$(PATH="$T/pbin:$PATH" timeout 30 sh "$T/proof.run.sh" 2>&1) || RC=$?
}
pstate() { # <name> <flags> <received uuid>
    mkdir -p "$T/ptop/nvme/$1"
    printf '%s\n' "$2" >"$T/ptop/nvme/$1/.flags"
    printf '%s\n' "$3" >"$T/ptop/nvme/$1/.received"
}
rm -rf "${T:?}/ptop"; mkdir -p "$T/ptop/nvme"
pstate das-state.20261012T1533 readonly 1111-aaaa
pstate das-state.20261013T0300 - 2222-bbbb
pstate das-state.20261013T0400 readonly -
run_proof
check "proof: the newest COMPLETE state (the newer ones are a writable and an unreceived one)" "$OUT" "newest=das-state.20261012T1533"
rm -rf "${T:?}/ptop"; mkdir -p "$T/ptop/nvme"
run_proof
check "proof: an empty nvme directory holds none" "$OUT" "newest=none"
rm -rf "${T:?}/ptop"; mkdir -p "$T/ptop"
run_proof
check "proof: no nvme directory: exit 2, never 'none'" "$RC" "2"
has "proof: no nvme directory: says so" "$OUT" "no received 'nvme' directory"
# root reads through mode 000, so only an unprivileged run can make it unreadable
if ((EUID != 0)); then
    rm -rf "${T:?}/ptop"; mkdir -p "$T/ptop/nvme"
    pstate das-state.20261012T1533 readonly 1111-aaaa
    chmod 000 "$T/ptop/nvme"
    run_proof
    chmod 755 "$T/ptop/nvme"
    check "proof: an unreadable nvme directory: exit 2, never 'none'" "$RC" "2"
    has "proof: an unreadable nvme directory: says so" "$OUT" "cannot list"
fi

echo "--- every progress step the driver names is one the GUI knows"
for s in $STEPS desktop $PSTEPS first-boot preflight start wait boot reboot kernel poweroff giveback; do
    [[ "$s" == delete-replaced || " egress payload capture replace-os pacstrap configure package bootloader repos verify unmount first-boot " == *" $s "* ]] && continue
    check "the GUI knows the step '$s'" "$(grep -c "^    \"$s\",\$" "$REPO/indexer/src/recovery_os/lines.rs" || :)" "1"
done

echo "--- provision: another program's mount of the drive (bd eg4j.19)"
provision_fixture
host_mount 0 "$CLEARED_OUT" unmount
printf 'top: @\ntop: @home\ntop: @.archive.20260301-1200\npackage: linux-cachyos 7.2.9-1\n' >"$S/stage.capture.out"
run_driver_env "${PROV[@]}"
check "provision, a host mount: cleared, exit 0" "$RC" "0"
has "provision, a host mount: the block" "$OUT" "DRIVE MOUNTED ON HOST"
has "provision, a host mount: continues" "$OUT" "drive clear -- continuing"
check "provision, a host mount: cleared under the held lock, before the claim" "$(file "$S/cleardrive.lock")/$(file "$S/cleardrive.holder")" "held/before-holder"
check "provision, a host mount: history is the provision's, with the lines" "$(jq -r '[.mode, (.host_mounts | length > 0)] | join(" ")' "$H")" "provision true"

provision_fixture
host_mount 3 "$WRITER_OUT"
run_driver_env "${PROV[@]}"
check "provision, a host mount with a writer: refused" "$RC" "1"
has "provision, a host mount with a writer: names it" "$OUT" "REFUSED: drive in use on this host -- pid 4121 kate"
check "provision, a host mount with a writer: nothing booted" "$(file "$S/virsh.calls" | grep -c '^start' || :)" "0"
check "provision, a host mount with a writer: lock free" "$(lock_state)" "free"

provision_fixture
host_mount 0 "$CLEARED_OUT" unmount
run_driver_env "${PROV[@]}" --dry-run
check "provision dry run, a host mount: exit 0" "$RC" "0"
has "provision dry run, a host mount: lists it" "$OUT" "sdj1 on /run/media/root/RECOV-ESP-1"
has "provision dry run, a host mount: says a real run clears it" "$OUT" "a real run clears these host mounts by the stop policy"
check "provision dry run, a host mount: clear-drive never asked" "$(file "$S/cleardrive.calls")" ""
has "provision dry run, a host mount: still mounted" "$(file "$S/lsblk.mounts.sdj")" "RECOV-ESP-1"

echo "--- provision --undo (plan 2, Task 3c)"
provision_fixture
run_driver_env "${PROV[@]}" --also-replace @.archive.20260301-1200
# An undo writes no marker: it needs no series in the configuration (uk3v.11).
sed -i '/^DAS_RECOVERY_[A-Z_]*\(SUBDIR\|SERIES\)=/d' "$S/dump-env"
check "undo setup: the provision ran" "$RC" "0"
has "undo setup: the provision row names its archives" "$(file "$H")" '"also_replace":["@.archive.20260301-1200"]'
STAMP=$(jq -r 'select(.mode == "provision") | .stamp' "$H" | tail -n 1)
: >"$S/stages.log"
: >"$S/events"
: >"$S/ip.calls"
run_driver_env provision A --undo --iso "$ISO"
check "undo: exit 0" "$RC" "0"
has "undo: the undo step ran with the provision's stamp" "$(file "$S/stage.undo.sh")" "DAS_INSTALL_STAMP=$STAMP"
has "undo: ...and its archives" "$(file "$S/stage.undo.sh")" "DAS_INSTALL_ALSO_REPLACE='@.archive.20260301-1200'"
lacks "undo: no account is passed (an undo creates none)" "$(file "$S/stage.undo.sh")" "DAS_INSTALL_USER"
check "undo: the payload mounted first, then undo only" "$(tr '\n' ' ' <"$S/stages.log")" "payload undo "
has "undo: booted the live system, not the drive" "$(prov_events)" "virsh attach cdrom $ISO|"
check "undo: started once" "$(grep -c '^virsh start' "$S/events")" "1"
has "undo: result" "$OUT" "Undone system-recovery-A-2tb ($STAMP): the old OS is back"
has "undo: history" "$(tail -n 1 "$H")" '"mode":"undo"'
has "undo: history stamp" "$(tail -n 1 "$H")" "\"stamp\":\"$STAMP\""
lacks "undo: no egress rule added (nothing is downloaded)" "$(file "$S/ip.calls")" "rule add"
check "undo: the payload ISO removed" "$(find "$T/images" -mindepth 1 2>/dev/null | wc -l)" "0"
check "undo: no cdrom left" "$(file "$S/cdroms.xml")" ""

# a driver that stopped without its history row (power loss, SIGKILL): the
# capture directory, made before anything boots, names the provision
provision_fixture
run_driver_env "${PROV[@]}" --also-replace @.archive.20260301-1200
STAMP=$(jq -r 'select(.mode == "provision") | .stamp' "$H" | tail -n 1)
sed -i '/"mode":"provision"/d' "$H"
: >"$S/stages.log"
run_driver_env provision A --undo --iso "$ISO"
check "undo with no history row, from the capture: exit 0" "$RC" "0"
has "undo with no history row: says where the stamp came from" "$OUT" "no provision of system-recovery-A-2tb in the history (a driver that stopped before writing it); the capture $T/var/lib/das-backup/recovery-os-provision/system-recovery-A-2tb/$STAMP names it"
has "undo with no history row: the capture's stamp" "$(file "$S/stage.undo.sh")" "DAS_INSTALL_STAMP=$STAMP"
has "undo with no history row: and its archives" "$(file "$S/stage.undo.sh")" "DAS_INSTALL_ALSO_REPLACE='@.archive.20260301-1200'"

provision_fixture
run_driver_env provision A --undo --iso "$ISO"
check "undo with no provision in the history: exit 1" "$RC" "1"
has "undo with no provision: says so" "$OUT" "no provision of system-recovery-A-2tb in the history and no capture of one: nothing to undo"
check "undo with no provision: nothing taken" "$(file "$S/flock.calls")" ""

provision_fixture
run_driver_env "${PROV[@]}"
echo 3 >"$S/stage.undo.rc"
printf 'the root installed by an earlier provision has booted: undo refused\n' >"$S/stage.undo.out"
run_driver_env provision A --undo --iso "$ISO"
check "undo refused by the installer: exit 7" "$RC" "7"
has "undo refused: the reason quoted" "$OUT" "has booted: undo refused"
has "undo refused: history failed" "$(tail -n 1 "$H")" '"outcome":"failed"'

provision_fixture
run_driver_env "${PROV[@]}"
run_driver_env provision A --undo --iso "$ISO" --dry-run
check "undo dry run: exit 0" "$RC" "0"
has "undo dry run: names the provision" "$OUT" "undo the provision of"
lacks "undo dry run: nothing booted" "$(tail -n 3 "$S/events")" "virsh start"

provision_fixture
run_driver_env provision A --undo --iso "$ISO" --package "$PKG"
check "undo with --package: usage" "$RC" "2"

echo "--- the first-boot line after a state sync (bd eg4j.13)"
provision_fixture
printf 'synced 20261012T1533\n' >"$S/guest.sync-status"
printf 'das-state.20261012T1533\n' >"$S/guest.das-state"
: >"$S/guest.db"
run_driver_env "${PROV[@]}"
check "provision, state synced: exit 0" "$RC" "0"
has "provision, state synced: the first-boot line says so" "$OUT" "first-boot ok kernel 7.2.9-1-cachyos, desktop up, state synced from das-state.20261012T1533"
lacks "provision, state synced: never 'no state yet'" "$OUT" "no state yet"

echo "--- a provision that ends 5 names its causes (bd eg4j.13)"
provision_fixture
: >"$S/scan_fail"
: >"$S/ip_del_fail"
run_driver_env "${PROV[@]}"
check "provision, two causes: exit 5" "$RC" "5"
has "provision, two causes: both named in the summary" "$OUT" "Needs a look  the egress rule was not taken out; the btrfs device scan failed"
cause_list=$( (source "$REPO/scripts/recovery-os-vm.sh"; declare -f exit5_causes) | grep -oE 'echo [a-z]+(-[a-z]+)+' | awk '{print $2}')
matches "the causes are read from exit5_causes" "$cause_list" "package-cdrom-left"
for c in $cause_list; do
    lacks "cause $c has a text" "$( (source "$REPO/scripts/recovery-os-vm.sh"; cause_text "$c"))" "an unknown cause"
done

echo "--- the wait for a power-off is watched time (bd eg4j.13)"
unattended_fixture
: >"$S/guest_ignores_shutdown"
echo 6 >"$S/shutdown_takes"
GRACE=40 CLOCK_GAP=4 run_driver session A --unattended
check "unattended, a slow power-off: exit 0" "$RC" "0"
has "unattended, a slow power-off: it did wait for it" "$OUT" "the recovery OS shut down on request"
lacks "unattended, a slow power-off: no gap" "$OUT" "passed between two looks"
unattended_fixture
: >"$S/guest_ignores_shutdown"
echo 3 >"$S/shutdown_takes"
WAIT_TEXT="asking the recovery OS to shut down" GRACE=60 CLOCK_GAP=4 STOP_SECS=8 run_stopped session A --unattended
check "unattended, stopped 8 s during the power-off wait: exit 5" "$RC" "5"
matches "unattended, stopped 8 s during the power-off wait: the gap counted" "$OUT" "passed in 1 gap between two looks"

echo "--- a definition is read to its end: no broken pipe (bd eg4j.7)"
# SIGPIPE ignored, as in a systemd unit: a reader that leaves early makes the
# writer say "write error: Broken pipe".
for fn in cdrom_defined disk_in_definition; do
    out=$(
        trap '' PIPE
        REPO="$REPO" FN="$fn" timeout 60 bash -c '
            source "$REPO/scripts/recovery-os-vm.sh"
            virsh_() {
                local i
                printf "<disk type=\x27file\x27>\n<source file=\x27/wanted\x27/>\n</disk>\n"
                for ((i = 0; i < 3000; i++)); do
                    printf "<disk type=\x27file\x27>\n<source file=\x27/other-%s-padding-padding-padding\x27/>\n</disk>\n" "$i"
                done
            }
            "$FN" /wanted && echo found
        ' 2>&1
    ) || :
    check "$fn: found, and nothing else said" "$out" "found"
done

echo "--- across every test above: destroy is unreachable after a resume (I-1)"
check "no virsh destroy of a domain that was resumed, in any test" "$(grep -c '^destroy after a resume' "$DESTROY_LOG")" "0"
matches "...and the log does see destroys: of domains never resumed, in the tests that need one" "$(grep -c '^destroy, never resumed' "$DESTROY_LOG")" "^[1-9][0-9]*$"

echo
echo "$passes passed, $fails failed"
if ((fails > 0)); then
    exit 1
fi
echo "RECOVERY-OS-VM SUITE GREEN"
