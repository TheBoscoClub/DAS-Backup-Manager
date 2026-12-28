#!/bin/bash
# shellcheck disable=SC2034,SC2329
# SC2034: the variables below are read by the functions extracted from the
#   scripts, so their use is invisible here.
# SC2329: the log/sleep/mountpoint/mount stubs are called by that code.
#
# tests/test_maintenance_lock.sh
#
# The shell side of the DAS maintenance lock (bd DAS-Backup-Manager-frb):
# acquire_maintenance_lock(), the record_/clear_maintenance_holder() pair,
# maintenance_holder(), run_indexer() and cleanup() from scripts/backup-run.sh,
# and take_maintenance_lock(), clear_maintenance_record() and
# check_btrbk_status() from scripts/backup-verify.sh, run against a lock file
# in a temp dir. Nothing here mounts anything: `btrdasd`, `mount`, `umount`,
# `btrbk` and `btrfs` are stubs.
#
# Whoever holds the lock records itself in the lock file, so a restore or
# index job that finds it held can say what it is waiting for:
#   - a backup that takes the lock records "backup-run.sh pid <pid>", and
#     empties the record again on its way out while it still holds the lock;
#   - a backup that is only WAITING leaves the holder's record alone — the
#     file is opened `<>`, never `>`, which would empty it on open — and says
#     who it waits for;
#   - `btrdasd walk`, run by the backup while it holds the lock, is handed
#     that lock (fd 8, named in DAS_MAINTENANCE_LOCK_FD) — without it, walk
#     would wait for its own caller forever;
#   - backup-verify.sh records itself too, empties the record on exit, leaves
#     another holder's record alone, and skips its read-only mount while the
#     lock is held — without reporting that skip as a failed mount (bd 0oi);
#   - backup-verify.sh mounts a RAID-1 primary only through `btrdasd backup
#     mount-target --read-only` (fd 8 handed down), never a hand `mount`, and a
#     guard failure is a failed mount, not a skip or a success (bd su1b.23).

# The shell options both scripts run under.
set -euo pipefail
# The task cap (tests/lib/bound.sh): a runaway PATH stub stops here, not at oomd
# shellcheck source=/dev/null
source "$(dirname "${BASH_SOURCE[0]}")/lib/bound.sh"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RUN="$ROOT/scripts/backup-run.sh"
VERIFY="$ROOT/scripts/backup-verify.sh"
WORK="$(mktemp -d)"
HOLDER_PID=""
cleanup_test() {
    : >"$WORK/release" 2>/dev/null || true
    [[ -n "$HOLDER_PID" ]] && wait "$HOLDER_PID" 2>/dev/null
    rm -rf "${WORK:?}"
}
trap cleanup_test EXIT

extract() { sed -n "/^$2() {/,/^}/p" "$1"; }
for fn in acquire_maintenance_lock acquire_claim release_claim record_maintenance_holder clear_maintenance_holder read_holder_record maintenance_holder run_indexer record_op abort_exit_status note_abort cleanup monotonic_secs; do
    body="$(extract "$RUN" "$fn")"
    [[ -n "$body" ]] || { echo "FAIL: $fn not found in backup-run.sh"; exit 1; }
    eval "$body"
done
for fn in read_holder_record maintenance_lock_holder take_maintenance_lock clear_maintenance_record mount_primary_guarded check_btrbk_status; do
    body="$(extract "$VERIFY" "$fn")"
    [[ -n "$body" ]] || { echo "FAIL: $fn not found in backup-verify.sh"; exit 1; }
    eval "$body"
done

# The rest of backup-run.sh that the extracted cleanup() reaches is not under
# test here: stubs, so a missing function is no "command not found" noise, and
# a command_not_found_handle that fails the suite should one appear again
# (bd DAS-Backup-Manager-2kb1.18).
clear_singleton_holder() { :; }
start_owed_scrub() { :; }
command_not_found_handle() {
    echo "$1" >>"$WORK/not-found"
    echo "bash: $1: command not found" >&2
    return 127
}

# same_body <function> <file>...: "yes" when the function's text is byte for
# byte the same in every file (installed scripts source nothing, so a function
# two of them share is a copy and this keeps the copies one; bd
# DAS-Backup-Manager-2kb1.18), else "no", or "missing" when a file lacks it.
same_body() {
    local fn="$1" f first="" cur
    shift
    for f in "$@"; do
        cur="$(sed -n "/^$fn() {/,/^}/p" "$f")"
        [[ -n "$cur" ]] || { echo missing; return; }
        [[ -n "$first" ]] || first="$cur"
        [[ "$cur" == "$first" ]] || { echo no; return; }
    done
    echo yes
}
LOCK="$WORK/das-maintenance.lock"
MAINTENANCE_LOCKFILE="$LOCK"
CLAIM_LOCKFILE="$WORK/das-maintenance-claim.lock" # the claim a waiting backup holds (su1b.2)
YIELD_ANSWER_SECS=180
declare -A OP_STATUS=() # written by record_op, as in backup-run.sh
log_info() { echo "INFO: $*" >>"$WORK/log"; }
log_warn() { echo "WARN: $*" >>"$WORK/log"; }
log_error() { echo "ERROR: $*" >>"$WORK/log"; }
log_header() { :; }
sleep() { :; } # the 5 s announce probe; the waits below use `command sleep`
mountpoint() { true; }

fails=0
check() { if [[ "$2" == "$3" ]]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fails=$((fails + 1)); fi; }
# The check must be able to say no: a copy with one line changed differs.
# shellcheck disable=SC2016 # the sed text is literal
sed 's/^    local lock="\$1" line="" pid$/    local lock="$1" line="" pid x/' "$RUN" >"$WORK/run-changed.sh"
check "read_holder_record is the same text in backup-run.sh and backup-verify.sh" \
    "$(same_body read_holder_record "$RUN" "$VERIFY")" yes
check "the same-text check says no for a copy that differs" \
    "$(same_body read_holder_record "$RUN" "$WORK/run-changed.sh")" no

record() { head -n 1 "$LOCK" 2>/dev/null || true; }
free() { if flock -n "$LOCK" true; then echo free; else echo held; fi; }
wait_for_file() { local n=0; until [[ -e "$1" ]]; do command sleep 0.05; n=$((n + 1)); ((n < 200)) || return 1; done; }

# Another job takes the lock in its own process and records itself with its
# own (live) pid; it holds the lock until $WORK/release appears.
hold_lock() {
    rm -f "${WORK:?}/release" "${WORK:?}/held"
    bash -c 'exec 7<>"$1"; flock 7; printf "%s pid %s\n" "$2" "$$" >"$1"; echo "$$" >"$3"; until [[ -e "$4" ]]; do sleep 0.05; done' \
        _ "$LOCK" "$1" "$WORK/held" "$WORK/release" &
    HOLDER_PID=$!
    wait_for_file "$WORK/held"
}
holder_record() { echo "$1 pid $(cat "$WORK/held")"; }
release_lock() { : >"$WORK/release"; wait "$HOLDER_PID"; HOLDER_PID=""; }

# --- a backup that takes a free lock records itself -------------------------
: >"$WORK/log"
(
    acquire_maintenance_lock
    record >"$WORK/record"
    free >"$WORK/state"
)
check "free lock: the backup records itself" "$(cat "$WORK/record")" "backup-run.sh pid $$"
check "free lock: it is really held" "$(cat "$WORK/state")" "held"

# --- the lock file is root's alone (bd DAS-Backup-Manager-qab) ---------------
# flock works on a read-only descriptor, so a lock file anyone can open is one
# anyone can hold. Both openers narrow a file an older version left 0644.
for opener in acquire_maintenance_lock "take_maintenance_lock $LOCK"; do
    rm -f "${LOCK:?}"
    : >"$LOCK"
    chmod 644 "$LOCK"
    (
        # shellcheck disable=SC2086  # the opener and its argument, split on purpose
        $opener >/dev/null || true
    )
    check "${opener%% *}: a 0644 lock file is narrowed to 0600" "$(stat -c %a "$LOCK")" "600"
done
rm -f "${LOCK:?}"

# --- a waiting backup leaves the holder's record alone, and names it --------
rm -f "${LOCK:?}"
: >"$WORK/log"
hold_lock "btrdasd scrub run"
scrub="$(holder_record "btrdasd scrub run")"
rm -f "${WORK:?}/acquired" "${WORK:?}/done"
(
    acquire_maintenance_lock
    record >"$WORK/record"
    : >"$WORK/acquired"
    until [[ -e "$WORK/done" ]]; do command sleep 0.05; done
) &
BACKUP_PID=$!
# The waiting line is logged after the file is opened and before the wait.
n=0
until grep -q 'waiting' "$WORK/log"; do command sleep 0.05; n=$((n + 1)); ((n < 200)) || break; done
check "while waiting: the backup names who it waits for" \
    "$(grep -c "DAS maintenance lock held by $scrub — waiting\.\.\." "$WORK/log")" "1"
check "while waiting: the holder's record is intact" "$(record)" "$scrub"
check "while waiting: the backup has not taken the lock" "$([[ -e "$WORK/acquired" ]] && echo yes || echo no)" "no"
release_lock
wait_for_file "$WORK/acquired" || true
check "after release: the backup records itself" "$(cat "$WORK/record" 2>/dev/null)" "backup-run.sh pid $$"
: >"$WORK/done"
wait "$BACKUP_PID"

# --- what the backup reads from the record -----------------------------------
printf '' >"$LOCK"
check "holder: an empty record is unknown" "$(maintenance_holder)" "an unknown holder"
printf 'recovery-os VM session A\n' >"$LOCK"
check "holder: a record without a pid is only the last one" "$(maintenance_holder)" \
    "an unknown holder (last recorded: recovery-os VM session A)"
printf 'backup-run.sh pid 4194304999\n' >"$LOCK"
check "holder: a record whose process is gone is not the holder" "$(maintenance_holder)" \
    "an unknown holder (the last recorded holder, backup-run.sh pid 4194304999, is no longer running)"
printf 'btrdasd restore browse pid %s\n' "$$" >"$LOCK"
check "holder: a record whose process runs names it" "$(maintenance_holder)" "btrdasd restore browse pid $$"
rm -f "${LOCK:?}"
check "holder: no lock file is unknown" "$(maintenance_holder)" "an unknown holder"

# --- a pid is ASCII digits, whatever the locale (bd DAS-Backup-Manager-1bsx) --
# Under en_US.UTF-8 bash's regex [0-9] also matches digits of other scripts and
# superscripts, so a record whose "pid" was one of those read as a holder whose
# process had gone, "no longer running"; it is a record with no pid in it.
# These cases need a locale where bash's own [0-9] matches such a digit (C and
# C.UTF-8 show nothing); where none does they could not fail, so they print
# NOT RUN instead of passing.
ARABIC_THREE=$'\xd9\xa3' SUPERSCRIPT_TWO=$'\xc2\xb2'
not_run=""
# shellcheck disable=SC2030,SC2031  # this block only: every LC_ALL set in it is meant to stay in its subshell
if (export LC_ALL=en_US.UTF-8; [[ $ARABIC_THREE =~ [0-9] ]]) 2>/dev/null; then # locale-range-ok: the probe
    for digit in "$ARABIC_THREE" "$SUPERSCRIPT_TWO" "1$ARABIC_THREE"; do
        printf 'backup-run.sh pid %s\n' "$digit" >"$LOCK"
        check "holder, en_US.UTF-8: a pid written '$digit' is no pid" \
            "$(export LC_ALL=en_US.UTF-8; maintenance_holder)" \
            "an unknown holder (last recorded: backup-run.sh pid $digit)"
    done
    printf 'btrdasd restore browse pid %s\n' "$$" >"$LOCK"
    check "holder, en_US.UTF-8: an ASCII pid still names its live holder" \
        "$(export LC_ALL=en_US.UTF-8; maintenance_holder)" "btrdasd restore browse pid $$"
    rm -f "${LOCK:?}"
else
    not_run="the en_US.UTF-8 cases: bash's [0-9] matches no non-ASCII digit here (locale missing?)"
    echo "NOT RUN: $not_run"
fi

# --- the backup empties its record on the way out, while it holds the lock ---
(
    exec 8<>"$LOCK"
    flock 8
    printf 'backup-run.sh pid %s\n' "$$" >"$LOCK"
    CLEANUP_ARMED="true"; SCRIPT_COMPLETED="true"; DRYRUN_BTRBK_CONF=""; STOP_SIGNAL=""
    cleanup
)
check "on exit: the backup's record is emptied" "$(wc -c <"$LOCK" | tr -d ' ')" "0"
# An abort once the lock is ours runs cleanup()'s recovery body: the record
# still names the run while it unmounts, is emptied after, and the run exits
# 3 — it had begun its work, whatever status ended it (bd
# DAS-Backup-Manager-d1r; tests/test_backup_exit_semantics.sh has every path).
rc=0
(
    set +e
    exec 8<>"$LOCK"
    flock 8
    printf 'backup-run.sh pid %s\n' "$$" >"$LOCK"
    CLEANUP_ARMED="true"; SCRIPT_COMPLETED="false"; BACKUP_MODE_REAL="false"; DRYRUN_BTRBK_CONF=""; STOP_SIGNAL=""
    unmount_all() { record >"$WORK/during_unmount"; }
    (exit 1)
    cleanup
) || rc=$?
check "on abort: the record names the run while it unmounts" "$(cat "$WORK/during_unmount")" "backup-run.sh pid $$"
check "on abort: the backup's record is emptied" "$(wc -c <"$LOCK" | tr -d ' ')" "0"
check "on abort: the run exits 3" "$rc" "3"
# A stop the run itself received keeps the signal's code, lock held or not
# (bd DAS-Backup-Manager-d1r round 3, M2).
rc=0
(
    set +e
    exec 8<>"$LOCK"
    flock 8
    printf 'backup-run.sh pid %s\n' "$$" >"$LOCK"
    CLEANUP_ARMED="true"; SCRIPT_COMPLETED="false"; BACKUP_MODE_REAL="false"; DRYRUN_BTRBK_CONF=""; STOP_SIGNAL="HUP"
    unmount_all() { :; }
    (exit 129)
    cleanup
) || rc=$?
check "on a stop: the run exits with the signal's code" "$rc" "129"
check "on a stop: the backup's record is emptied" "$(wc -c <"$LOCK" | tr -d ' ')" "0"
printf 'btrdasd scrub run pid 77\n' >"$LOCK"
rm -f "${WORK:?}/during_unmount"
rc=0
(
    # Everything the recovery body reads is set, so it is the gate alone
    # that keeps the run away from unmount_all.
    CLEANUP_ARMED="false"; SCRIPT_COMPLETED="false"; BACKUP_MODE_REAL="false"; DRYRUN_BTRBK_CONF=""; STOP_SIGNAL=""
    unmount_all() { record >"$WORK/during_unmount"; }
    cleanup
) || rc=$?
check "exit before the lock is ours: another holder's record is left alone" "$(record)" "btrdasd scrub run pid 77"
check "exit before the lock is ours: nothing is unmounted" "$([[ -e "$WORK/during_unmount" ]] && echo yes || echo no)" "no"
check "exit before the lock is ours: it could not start, exit 1" "$rc" "1"

# --- walk is handed the lock the backup holds --------------------------------
rm -f "${LOCK:?}"
cat >"$WORK/btrdasd" <<'STUB'
#!/bin/bash
# What `btrdasd walk` would find: the descriptor it is told about, and
# whether that descriptor is the lock file and holds the lock.
{
    echo "args=$*"
    echo "fd=${DAS_MAINTENANCE_LOCK_FD:-unset}"
    fd="${DAS_MAINTENANCE_LOCK_FD:-}"
    if [[ -n "$fd" && /proc/self/fd/$fd -ef "$LOCK" ]]; then echo "is-the-lock-file=yes"; else echo "is-the-lock-file=no"; fi
    if [[ -n "$fd" ]] && flock -n "$fd"; then echo "holds-it=yes"; else echo "holds-it=no"; fi
    if flock -n "$LOCK" true; then echo "a-fresh-open-gets-it=yes"; else echo "a-fresh-open-gets-it=no"; fi
} >"$OUT"
echo "Discovered: 0 snapshots"
STUB
chmod +x "$WORK/btrdasd"
BTRDASD_BIN="$WORK/btrdasd"
DAS_DB_PATH="$WORK/index.db"
declare -A TARGET_ROLES=([primary-22tb]=primary)
declare -A TARGET_MOUNTS=([primary-22tb]=/mnt/backup-22tb)
export LOCK
export OUT="$WORK/walk"
: >"$WORK/log"
(
    acquire_maintenance_lock
    run_indexer
    echo "${OP_STATUS[indexer]:-unset}" >"$WORK/indexer_status"
)
check "walk: run as before" "$(grep '^args=' "$WORK/walk")" "args=walk /mnt/backup-22tb --db $WORK/index.db"
check "walk: told which descriptor holds the lock" "$(grep '^fd=' "$WORK/walk")" "fd=8"
check "walk: that descriptor is the lock file" "$(grep '^is-the-lock-file=' "$WORK/walk")" "is-the-lock-file=yes"
check "walk: and holds the lock" "$(grep '^holds-it=' "$WORK/walk")" "holds-it=yes"
check "walk: while nobody else could take it" "$(grep '^a-fresh-open-gets-it=' "$WORK/walk")" "a-fresh-open-gets-it=no"
check "walk: the indexer step is recorded OK" "$(cat "$WORK/indexer_status")" "OK"

# --- backup-verify.sh takes the lock and records itself ---------------------
rm -f "${LOCK:?}"
: >"$WORK/log"
(
    if take_maintenance_lock "$LOCK"; then echo took >"$WORK/verify"; else echo skipped >"$WORK/verify"; fi
    record >"$WORK/record"
    free >"$WORK/state"
)
check "verify, free lock: takes it" "$(cat "$WORK/verify")" "took"
check "verify, free lock: records itself" "$(cat "$WORK/record")" "backup-verify.sh pid $$"
check "verify, free lock: it is really held" "$(cat "$WORK/state")" "held"
check "verify, on exit: its record is emptied" "$(wc -c <"$LOCK" | tr -d ' ')" "0"

: >"$WORK/log"
hold_lock "btrdasd restore browse"
browse="$(holder_record "btrdasd restore browse")"
(
    if take_maintenance_lock "$LOCK"; then echo took >"$WORK/verify"; else echo skipped >"$WORK/verify"; fi
)
check "verify, held lock: skips the mount" "$(cat "$WORK/verify")" "skipped"
check "verify, held lock: says why" "$(grep -c 'maintenance lock held' "$WORK/log")" "1"
check "verify, held lock: the holder's record is intact" "$(record)" "$browse"
release_lock

# The skip line names the holder, as the holder recorded itself (bd 3wc), and
# says plainly when there is nothing to name.
skip_line() { grep 'maintenance lock held' "$WORK/log" || true; }
: >"$WORK/log"
hold_lock "btrdasd restore browse"
browse="$(holder_record "btrdasd restore browse")"
(take_maintenance_lock "$LOCK" || true)
check "verify, held lock: the skip line names the holder" "$(skip_line)" \
    "WARN: DAS maintenance lock held by $browse — skipping btrbk/usage inspection"
release_lock

: >"$WORK/log"
rm -f "${WORK:?}/release" "${WORK:?}/held"
bash -c 'exec 7<>"$1"; flock 7; : >"$1"; echo "$$" >"$2"; until [[ -e "$3" ]]; do sleep 0.05; done' \
    _ "$LOCK" "$WORK/held" "$WORK/release" &
HOLDER_PID=$!
wait_for_file "$WORK/held"
(take_maintenance_lock "$LOCK" || true)
check "verify, held lock with an empty record: says so, names no one" "$(skip_line)" \
    "WARN: DAS maintenance lock held by an unknown holder (its record in $LOCK is empty) — skipping btrbk/usage inspection"
release_lock

: >"$WORK/log"
hold_lock "recovery-os VM session A"
printf 'recovery-os VM session A\n' >"$LOCK"
(take_maintenance_lock "$LOCK" || true)
check "verify, held lock, record without a pid: shown as the last recorded" "$(skip_line)" \
    "WARN: DAS maintenance lock held by an unknown holder (last recorded: recovery-os VM session A) — skipping btrbk/usage inspection"
release_lock

: >"$WORK/log"
hold_lock "backup-run.sh"
printf 'backup-run.sh pid 4194304999\n' >"$LOCK"
(take_maintenance_lock "$LOCK" || true)
check "verify, held lock, recorded pid gone: says it is no longer running" "$(skip_line)" \
    "WARN: DAS maintenance lock held by an unknown holder (the last recorded holder, backup-run.sh pid 4194304999, is no longer running) — skipping btrbk/usage inspection"
release_lock

check "verify, record that cannot be read: says so" "$(maintenance_lock_holder "$WORK/no-such-lock")" \
    "an unknown holder (its record in $WORK/no-such-lock cannot be read)"

# --- backup-verify.sh: a deliberate skip is not a failed mount (bd 0oi) ------
# check_btrbk_status only tries the primary when its partition is a block
# device; any node ending in 1 will do — `mount` is a stub, nothing is touched,
# and the node is only ever tested with -b, never opened.
#
# A container's /dev holds no block devices (CI's archlinux container has none),
# so when the host offers none of these, make one in the temp dir. 0:0 is the
# "unnamed" major, which no block driver owns, so even an accidental open could
# only fail. mknod needs CAP_MKNOD, which root in CI's container has; with
# neither a host node nor the capability the suite FAILS — it never skips.
blockdev=""
for b in /dev/loop1 /dev/vda1 /dev/sda1 /dev/nvme0n1p1 /dev/ram1; do
    if [[ -b "$b" ]]; then blockdev="$b"; break; fi
done
mknod_err=""
if [[ -z "$blockdev" ]]; then
    if mknod_err="$(mknod "$WORK/blk1" b 0 0 2>&1)" && [[ -b "$WORK/blk1" ]]; then
        blockdev="$WORK/blk1"
    fi
fi
if [[ -z "$blockdev" ]]; then
    echo "FAIL: no block device node ending in 1 to drive check_btrbk_status with (mknod: ${mknod_err:-made no node})"
    fails=$((fails + 1))
else
    DAS_DEVICES=("${blockdev%1}")
    DAS_BTRBK_CONF="$WORK/btrbk.conf"
    : >"$DAS_BTRBK_CONF"
    DAS_TARGET_COUNT=1
    DAS_TARGET_0_ROLE="primary"
    DAS_TARGET_0_SERIAL="SERIAL1"
    DAS_TARGET_0_MOUNT="$WORK/primary"
    read_drive_serial() { echo "SERIAL1"; }
    mount() { echo "mount $*" >>"$WORK/mounts"; echo "wrong fs type" >&2; return 32; }
    # Never reached while the mount fails; stubbed so nothing real can run.
    umount() { echo "umount $*" >>"$WORK/mounts"; }
    btrbk() { echo "btrbk $*" >>"$WORK/mounts"; }
    btrfs() { echo "btrfs $*" >>"$WORK/mounts"; }

    : >"$WORK/log"; : >"$WORK/mounts"
    take_maintenance_lock() { log_warn "DAS maintenance lock held by another job — skipping btrbk/usage inspection"; return 1; }
    check_btrbk_status
    check "verify skip: the skip is said" "$(grep -c 'skipping btrbk/usage inspection' "$WORK/log")" "1"
    check "verify skip: no failed mount is reported" "$(grep -c 'Failed to mount' "$WORK/log" || true)" "0"
    check "verify skip: nothing was mounted" "$(wc -l <"$WORK/mounts" | tr -d ' ')" "0"

    : >"$WORK/log"; : >"$WORK/mounts"
    take_maintenance_lock() { return 0; }
    check_btrbk_status
    check "verify, lock taken and the mount fails: that IS reported" \
        "$(grep -c "^ERROR: Failed to mount $blockdev at $WORK/primary: wrong fs type" "$WORK/log")" "1"
    check "verify, lock taken: the mount was tried" "$(wc -l <"$WORK/mounts" | tr -d ' ')" "1"
    check "verify, single-device primary: the hand mount never asks for degraded" \
        "$(grep -c degraded "$WORK/mounts" || true)" "0"

    # --- a RAID-1 primary is mounted only through the guard (bd su1b.23) ------
    # `btrdasd backup mount-target --read-only`, handed the maintenance lock as
    # fd 8; never a hand `mount`. The stub records its arguments and the
    # descriptor named in DAS_MAINTENANCE_LOCK_FD, prints the line the real one
    # prints and exits with $WORK/guard-rc.
    cat >"$WORK/btrdasd-stub" <<'STUB'
#!/bin/bash
w="$(dirname "${BASH_SOURCE[0]}")"
echo "btrdasd $* fd=${DAS_MAINTENANCE_LOCK_FD:-unset}" >>"$w/mounts"
cat "$w/guard-line"
exit "$(cat "$w/guard-rc")"
STUB
    chmod +x "$WORK/btrdasd-stub"
    BTRDASD_BIN="$WORK/btrdasd-stub"
    DAS_CONFIG="$WORK/config.toml"
    DAS_TARGET_0_LABEL="primary-x"
    DAS_TARGET_0_SERIALS="SERIAL1 SERIAL2"
    DAS_TARGET_0_MOUNT_UUID="5eed0001-0000-4000-8000-000000000001"

    echo "RAID GUARD: OK  (both members present)" >"$WORK/guard-line"
    echo 0 >"$WORK/guard-rc"
    : >"$WORK/log"; : >"$WORK/mounts"
    check_btrbk_status >"$WORK/out" 2>&1
    check "verify, RAID-1 primary: the guard mounts it read-only, handed fd 8" \
        "$(grep -c "^btrdasd backup mount-target --label primary-x --config $WORK/config.toml --read-only fd=8$" "$WORK/mounts")" "1"
    check "verify, RAID-1 primary: no hand mount" "$(grep -c '^mount ' "$WORK/mounts" || true)" "0"
    check "verify, RAID-1 primary: the guard's mount is unmounted at the end" \
        "$(grep -c "^umount $WORK/primary" "$WORK/mounts")" "1"
    check "verify, RAID-1 primary: the inspection ran" "$(grep -c '^btrbk ' "$WORK/mounts")" "1"
    # Only the primary is mounted here, so the listing is scoped to its target
    # directories: unscoped, btrbk fails on the unmounted recovery targets and
    # the section printed "snapshot status UNKNOWN" (bd DAS-Backup-Manager-su1b.23).
    check "verify, RAID-1 primary: btrbk lists only the primary's targets" \
        "$(grep -cF "btrbk -c $WORK/btrbk.conf list latest $WORK/primary/*" "$WORK/mounts")" "1"

    check "verify, RAID-1 primary, whole: the RESULT row is OK" "${BTRBK_RESULT%%|*}" "OK"

    # A mount the guard warns about is not an OK row (bd su1b.28): verify is
    # read-only, so it neither records the rejoin nor starts the scrub owed.
    echo "RAID GUARD: SCRUB-OWED  (all 2 members present; a scrub is owed before the pair is trusted (stub))" >"$WORK/guard-line"
    : >"$WORK/log"; : >"$WORK/mounts"
    check_btrbk_status >"$WORK/out" 2>&1
    check "verify, a scrub owed: the guard's line is a warning" \
        "$(grep -c '^WARN:.*SCRUB-OWED  (all 2 members present; a scrub is owed' "$WORK/log")" "1"
    check "verify, a scrub owed: the RESULT row is WARN and says so" "$BTRBK_RESULT" \
        "WARN|primary read, but the RAID-1 guard says SCRUB-OWED (above)"
    check "verify, a scrub owed: the inspection still ran" "$(grep -c '^btrbk ' "$WORK/mounts")" "1"
    echo "RAID GUARD: OK  (both members present)" >"$WORK/guard-line"
    check_btrbk_status >"$WORK/out" 2>&1
    check "verify, whole again: no status is left over from the run before" "${BTRBK_RESULT%%|*}" "OK"

    echo "RAID GUARD: REFUSED  (split brain: the other member holds the last writes)" >"$WORK/guard-line"
    echo 3 >"$WORK/guard-rc"
    : >"$WORK/log"; : >"$WORK/mounts"
    check_btrbk_status >"$WORK/out" 2>&1
    check "verify, guard refuses: reported as a failure, with the guard's reason" \
        "$(grep -c '^ERROR: Failed to mount primary-x at '"$WORK"'/primary through the RAID-1 guard (exit 3): RAID GUARD: REFUSED  (split brain' "$WORK/log")" "1"
    check "verify, guard refuses: not read as a missing drive" "$(grep -c 'not among the detected' "$WORK/log" || true)" "0"
    check "verify, guard refuses: no inspection, no unmount, no hand mount" \
        "$(grep -c '^btrbk \|^umount \|^mount ' "$WORK/mounts" || true)" "0"

    echo "RAID GUARD: CANNOT-RUN  (no such thing)" >"$WORK/guard-line"
    echo 2 >"$WORK/guard-rc"
    : >"$WORK/log"; : >"$WORK/mounts"
    check_btrbk_status >"$WORK/out" 2>&1
    check "verify, guard cannot run (exit 2): reported as a failure" \
        "$(grep -c '^ERROR: Failed to mount primary-x .*(exit 2)' "$WORK/log")" "1"

    : >"$WORK/guard-line"
    echo 139 >"$WORK/guard-rc"
    : >"$WORK/log"; : >"$WORK/mounts"
    check_btrbk_status >"$WORK/out" 2>&1
    check "verify, guard prints nothing and fails: still a failure, says so" \
        "$(grep -c '^ERROR: Failed to mount primary-x .*(exit 139): no RAID GUARD line' "$WORK/log")" "1"
fi

check "no command the suite ran was missing" "$(cat "$WORK/not-found" 2>/dev/null || true)" ""
if [[ $fails -eq 0 ]]; then
    [[ -z "$not_run" ]] || echo "NOT RUN: $not_run"
    echo "MAINTENANCE LOCK SUITE GREEN"
else
    echo "$fails FAILED"
    exit 1
fi
