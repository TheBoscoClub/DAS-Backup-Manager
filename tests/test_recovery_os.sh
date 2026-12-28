#!/bin/bash
# check_recovery_os / the WARN status level / the RECOVERY OS report section
# from scripts/backup-run.sh, against a stub btrdasd (bd DAS-Backup-Manager-xd3).
# Both directions: current -> OK and ALL OPERATIONS SUCCESSFUL; stale -> WARN,
# a warnings status line, and a run still recorded as SUCCESS; a current OS
# whose boot would run btrbk (bd 1yg) -> WARN saying so, not "stale";
# unreadable or a binary without the subcommand -> FAIL with the reason, and
# the run goes on.
set -euo pipefail
# The task cap (tests/lib/bound.sh): a runaway PATH stub stops here, not at oomd
# shellcheck source=/dev/null
source "$(dirname "${BASH_SOURCE[0]}")/lib/bound.sh"

SCRIPT="$(cd "$(dirname "$0")/.." && pwd)/scripts/backup-run.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK:?}"' EXIT

extract() { sed -n "/^$1() {/,/^}/p" "$SCRIPT"; }
for fn in check_recovery_os record_op any_op_is run_status subject_status generate_report; do
    body="$(extract "$fn")"
    [[ -n "$body" ]] || { echo "FAIL: $fn not found in backup-run.sh"; exit 1; }
    eval "$body"
done

# shellcheck disable=SC2329  # called by the eval-extracted functions
log_info() { echo "INFO: $*" >>"$WORK/log"; }; log_warn() { echo "WARN: $*" >>"$WORK/log"; }; log_error() { echo "ERROR: $*" >>"$WORK/log"; }
declare -A OP_STATUS=()
# shellcheck disable=SC2034  # read by the functions eval-extracted above
DAS_CONFIG="$WORK/config.toml"
# shellcheck disable=SC2034
DAS_RECOVERY_OS_STATE="$WORK/recovery-os.json"
# shellcheck disable=SC2034  # read by the extracted check_recovery_os
RECOVERY_OS_TIMEOUT_SECS=900
BTRDASD_BIN="$WORK/btrdasd"

# Stub: output, stderr and exit code chosen by files in $WORK.
cat >"$BTRDASD_BIN" <<'STUB'
#!/bin/bash
here="$(dirname "$0")"
echo "$*" >>"$here/calls"
if [[ -f "$here/no_subcommand" ]]; then
    echo "error: unrecognized subcommand 'recovery-os'" >&2
    exit 2
fi
cat "$here/out"
[[ -f "$here/err" ]] && cat "$here/err" >&2
exit "$(cat "$here/rc")"
STUB
chmod +x "$BTRDASD_BIN"

# Stub for coreutils timeout: records its arguments, then either reports a
# timeout (124), after the stderr the killed command had written by then
# ($WORK/partial_err), or runs the command after its three option words
# (-k 10 N).
# shellcheck disable=SC2329  # called by the extracted check_recovery_os
timeout() {
    echo "$*" >>"$WORK/timeout_calls"
    if [[ -f "$WORK/time_out" ]]; then
        [[ -f "$WORK/partial_err" ]] && cat "$WORK/partial_err" >&2
        return 124
    fi
    shift 3
    "$@"
}

fails=0
check() { if [[ "$2" == "$3" ]]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fails=$((fails + 1)); fi; }

# generate_report's helpers and host probe are stubbed; only the status line,
# the operation row and the section are under test.
systemctl() { :; }
generate_throughput_section() { echo "  tp"; }
generate_capacity_section() { echo "  cap"; }
generate_growth_section() { echo "  growth"; }
next_scheduled() { echo "unknown"; }
generate_smart_section() { echo "  smart"; }
# shellcheck disable=SC2034  # read by the extracted generate_report
BTRBK_START_TIME=0
# shellcheck disable=SC2034
BTRBK_END_TIME=0
# shellcheck disable=SC2034
BTRBK_LATEST=""
# shellcheck disable=SC2034
SUBVOL_SYNC_REPORT=""
SUBVOL_EXPIRE_REPORT=""
STATIC_REPORT=""

reset() { OP_STATUS=([btrbk]=OK [subvol_sync]=OK); : >"$WORK/calls"; : >"$WORK/log"; : >"$WORK/timeout_calls"; rm -f "${WORK:?}/err" "${WORK:?}/no_subcommand" "${WORK:?}/time_out" "${WORK:?}/partial_err"; }

# --- current ------------------------------------------------------------------
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    Result              current\n' >"$WORK/out"; echo 0 >"$WORK/rc"
check_recovery_os run
check "current: OK" "${OP_STATUS[recovery_os]}" "OK"
check "current: detail" "${OP_STATUS[recovery_os_detail]}" "nothing needs attention"
check "the call is bounded by timeout -k 10 900" "$(cat "$WORK/timeout_calls")" \
    "-k 10 900 $BTRDASD_BIN recovery-os status --config $DAS_CONFIG --state-file $DAS_RECOVERY_OS_STATE"
check "current: section captured" "$(head -n1 <<<"$RECOVERY_OS_REPORT")" "RECOVERY OS"
check "real run records the state file" "$(cat "$WORK/calls")" \
    "recovery-os status --config $DAS_CONFIG --state-file $DAS_RECOVERY_OS_STATE"
check "current: run status SUCCESS" "$(run_status)" "SUCCESS"
check "current: subject SUCCESS" "$(subject_status)" "SUCCESS"
report="$(generate_report)"
check "current: ALL OPERATIONS SUCCESSFUL" "$(grep -c '^  Status: ALL OPERATIONS SUCCESSFUL$' <<<"$report")" "1"
check "current: operation row" "$(grep -c '^  Recovery OS  *OK  (' <<<"$report")" "1"
check "current: section in the report" "$(grep -c '^RECOVERY OS$' <<<"$report")" "1"
check "no double blank line" "$(grep -c -Pzo '\n\n\n' <<<"$report" || true)" "0"

# The section sits after RETIRED SUBVOLUMES and before THROUGHPUT.
SUBVOL_EXPIRE_REPORT=$'RETIRED SUBVOLUMES\n  @opt'
report="$(generate_report)"
check "section order" "$(grep -E '^(RETIRED SUBVOLUMES|RECOVERY OS|THROUGHPUT)$' <<<"$report" | tr '\n' ' ')" \
    "RETIRED SUBVOLUMES RECOVERY OS THROUGHPUT "
check "still no double blank line" "$(grep -c -Pzo '\n\n\n' <<<"$report" || true)" "0"
# shellcheck disable=SC2034  # read by the extracted generate_report
SUBVOL_EXPIRE_REPORT=$'RETIRED SUBVOLUMES\n  @opt'
STATIC_REPORT=$'STATIC SUBVOLUMES\n  SENT x'
report="$(generate_report)"
check "static section sits after the expiry's and before the recovery OS's" \
    "$(grep -E '^(RETIRED SUBVOLUMES|STATIC SUBVOLUMES|RECOVERY OS|THROUGHPUT)$' <<<"$report" | tr '\n' ' ')" \
    "RETIRED SUBVOLUMES STATIC SUBVOLUMES RECOVERY OS THROUGHPUT "
check "its row is in the table" "$(grep -c '^  Static subvolumes ' <<<"$report")" "1"
# shellcheck disable=SC2034  # read by the extracted generate_report
SUBVOL_EXPIRE_REPORT=""
# shellcheck disable=SC2034  # read by the extracted generate_report
STATIC_REPORT=""

# --- dry run: read, never record ------------------------------------------------
reset
check_recovery_os dryrun
check "dry run: no --state-file, report-only" "$(cat "$WORK/calls")" "recovery-os status --config $DAS_CONFIG --report-only"
check "dry run: still recorded OK" "${OP_STATUS[recovery_os]}" "OK"

# --- stale ------------------------------------------------------------------
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    Result              STALE — last upgrade unknown\n' >"$WORK/out"; echo 1 >"$WORK/rc"
rc=0; check_recovery_os run || rc=$?
check "stale: returns 0" "$rc" "0"
check "stale: WARN, not FAIL" "${OP_STATUS[recovery_os]}" "WARN"
check "stale: detail" "${OP_STATUS[recovery_os_detail]}" "stale — see RECOVERY OS in the report"
check "stale: logged as a warning" "$(grep -c '^WARN: .*recovery OS' "$WORK/log")" "1"
report="$(generate_report)"
check "stale: status says warnings" "$(grep -c '^  Status: COMPLETED WITH WARNINGS$' <<<"$report")" "1"
check "stale: not ALL OPERATIONS SUCCESSFUL" "$(grep -c 'ALL OPERATIONS SUCCESSFUL' <<<"$report" || true)" "0"
check "stale: not FAILURES DETECTED" "$(grep -c 'FAILURES DETECTED' <<<"$report" || true)" "0"
check "stale: row shows WARN" "$(grep -c '^  Recovery OS  *WARN  (stale' <<<"$report")" "1"
check "stale: the run is still recorded as SUCCESS" "$(run_status)" "SUCCESS"
check "stale: the subject says so" "$(subject_status)" "SUCCESS WITH WARNINGS"
# A failure elsewhere outranks a warning.
OP_STATUS[btrbk]=FAIL
check "FAIL outranks WARN: run" "$(run_status)" "FAILURE"
check "FAIL outranks WARN: subject" "$(subject_status)" "FAILURE"
check "FAIL outranks WARN: status line" "$(generate_report | grep -c '^  Status: FAILURES DETECTED$')" "1"

# --- current, but btrbk would run when it boots (bd 1yg) -------------------------
# Exit 1 with a current Result: the WARNING row is why, and the detail says so.
boot_warning='btrbk will run when this OS boots — btrbk.timer starts btrbk.service, which runs btrbk straight after boot (Persistent catch-up), with /etc/btrbk/btrbk.conf present: check its config before booting it, on bare metal or in the update VM'
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    Enabled timers      btrbk.timer (etc)\n    btrbk config        /etc/btrbk/btrbk.conf (412 bytes)\n    btrbk at boot       will\n    WARNING             %s\n    Result              current\n' \
    "$boot_warning" >"$WORK/out"; echo 1 >"$WORK/rc"
rc=0; check_recovery_os run || rc=$?
check "boot warning: returns 0" "$rc" "0"
check "boot warning: WARN, not FAIL" "${OP_STATUS[recovery_os]}" "WARN"
check "boot warning: detail says btrbk, not stale" "${OP_STATUS[recovery_os_detail]}" "btrbk may run at boot — see RECOVERY OS in the report"
check "boot warning: logged once, as a warning" "$(grep -c '^WARN: ' "$WORK/log")" "1"
check "boot warning: the log line names btrbk" "$(grep -c '^WARN: btrbk may run when a recovery OS boots' "$WORK/log")" "1"
report="$(generate_report)"
check "boot warning: status says warnings" "$(grep -c '^  Status: COMPLETED WITH WARNINGS$' <<<"$report")" "1"
check "boot warning: row shows WARN" "$(grep -c '^  Recovery OS  *WARN  (btrbk may run at boot' <<<"$report")" "1"

# --- a boot problem: an fstab entry naming a partition the drive lacks ------
# (bd DAS-Backup-Manager-ac82) — its own words, not "btrbk" and not "stale".
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    BOOT PROBLEM        etc/fstab mounts /efi from LABEL=RECOV-ESP-3, which no partition of this drive has: its boot stops in emergency mode\n    Result              current\n' >"$WORK/out"; echo 1 >"$WORK/rc"
rc=0; check_recovery_os run || rc=$?
check "boot problem: returns 0" "$rc" "0"
check "boot problem: WARN" "${OP_STATUS[recovery_os]}" "WARN"
check "boot problem: detail says the boot may stop" "${OP_STATUS[recovery_os_detail]}" "its boot may stop: see BOOT PROBLEM — see RECOVERY OS in the report"
check "boot problem: the log line says so" "$(grep -c '^WARN: A recovery OS may not boot — see BOOT PROBLEM in RECOVERY OS in the report' "$WORK/log")" "1"

check "boot warning: the WARNING row reaches the report" "$(grep -c "^    WARNING             $boot_warning\$" <<<"$report")" "1"
check "boot warning: the run is still recorded as SUCCESS" "$(run_status)" "SUCCESS"
check "boot warning: the subject says so" "$(subject_status)" "SUCCESS WITH WARNINGS"
check "boot warning: the drive counts as inspected, not unmounted" "$(grep -c 'not mounted' <<<"${OP_STATUS[recovery_os_detail]}" || true)" "0"

# --- a boot problem from the drive's ESP: a file a loader entry names is
# missing (bd DAS-Backup-Manager-sp78.20) — the same row, the same words.
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    BOOT PROBLEM        loader entry linux-cachyos.conf names initrd /amd-ucode.img, which this drive'"'"'s ESP does not have: that entry does not boot\n    Result              current\n' >"$WORK/out"; echo 1 >"$WORK/rc"
rc=0; check_recovery_os run || rc=$?
check "esp problem: returns 0" "$rc" "0"
check "esp problem: WARN" "${OP_STATUS[recovery_os]}" "WARN"
check "esp problem: detail says the boot may stop" "${OP_STATUS[recovery_os_detail]}" "its boot may stop: see BOOT PROBLEM — see RECOVERY OS in the report"

# --- an ESP not checked is shown, never a WARN by itself ---------------------
reset
# shellcheck disable=SC2016 # the backticks are the report's own text
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    ESP                 not checked: no `esp_partuuid` is configured for this target\n    Result              current\n' >"$WORK/out"; echo 0 >"$WORK/rc"
rc=0; check_recovery_os run || rc=$?
check "esp not checked: OK" "${OP_STATUS[recovery_os]}" "OK"

# --- a warning about the ESP is not one about btrbk (bd DAS-Backup-Manager-eg4j.22)
# Read from the text the command prints for it, so a rewording shows here.
esp_warning="$(sed -n '/^const ESP_NOT_READ_WARNING: /{n;s/^ *"\(.*\)";$/\1/p}' "${SCRIPT%/scripts/*}/indexer/src/recovery_os.rs")"
check "esp warning: its text was found in the source" "$([[ -n "$esp_warning" ]] && echo yes)" "yes"
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    WARNING             %s\n    ESP                 not checked: x\n    Result              current\n' \
    "$esp_warning" >"$WORK/out"; echo 1 >"$WORK/rc"
check_recovery_os run
check "esp warning: WARN" "${OP_STATUS[recovery_os]}" "WARN"
check "esp warning: detail names the ESP, not btrbk" "${OP_STATUS[recovery_os_detail]}" \
    "its ESP was not read: see the ESP row — see RECOVERY OS in the report"
check "esp warning: logged once, naming the ESP" "$(grep '^WARN: ' "$WORK/log")" \
    "WARN: A recovery OS's ESP was not read — see the ESP row in RECOVERY OS in the report"

# Both kinds, one drive each: both said. A WARNING of a kind this script does
# not know is never called btrbk's.
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    WARNING             %s\n    Result              current\n  B  (/mnt/b/@)\n    WARNING             %s\n    WARNING             something else\n    Result              current\n' \
    "$boot_warning" "$esp_warning" >"$WORK/out"; echo 1 >"$WORK/rc"
check_recovery_os run
check "each kind of warning: all in the detail" "${OP_STATUS[recovery_os_detail]}" \
    "btrbk may run at boot; its ESP was not read: see the ESP row; it has a warning: see WARNING — see RECOVERY OS in the report"

# Stale and warned at once: both said, in that order, one log line each.
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    WARNING             %s\n    Result              STALE — x\n  B  not mounted\n' \
    "$boot_warning" >"$WORK/out"; echo 1 >"$WORK/rc"
check_recovery_os run
check "stale and warned: both in the detail" "${OP_STATUS[recovery_os_detail]}" \
    "stale; btrbk may run at boot — see RECOVERY OS in the report; not mounted: B"
check "stale and warned: two warning lines logged" "$(grep -c '^WARN: ' "$WORK/log")" "2"

# Exit 1 with neither row (a binary that says something else): still WARN,
# without claiming a reason the section does not show.
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    Result              current\n' >"$WORK/out"; echo 1 >"$WORK/rc"
check_recovery_os run
check "exit 1, no row: WARN" "${OP_STATUS[recovery_os]}" "WARN"
check "exit 1, no row: a neutral detail" "${OP_STATUS[recovery_os_detail]}" "needs attention — see RECOVERY OS in the report"
check "exit 1, no row: logged once" "$(grep -c '^WARN: ' "$WORK/log")" "1"

# A WARNING row with exit 0 is not possible from btrdasd; were it to appear,
# the exit status still decides (OK), as for every other row.
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    WARNING             x\n    Result              current\n' >"$WORK/out"; echo 0 >"$WORK/rc"
check_recovery_os run
check "exit 0 decides: OK" "${OP_STATUS[recovery_os]}" "OK"

# --- unreadable root / state not recorded -------------------------------------
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)  UNREADABLE: /mnt/a/@ is not a directory\n' >"$WORK/out"
printf 'Error: could not record the result: /var/lib/x: Permission denied\n' >"$WORK/err"
echo 2 >"$WORK/rc"
rc=0; check_recovery_os run || rc=$?
check "unreadable: returns 0, the run goes on" "$rc" "0"
check "unreadable: FAIL" "${OP_STATUS[recovery_os]}" "FAIL"
check "unreadable: detail carries the reason" "${OP_STATUS[recovery_os_detail]}" \
    "exit code 2: Error: could not record the result: /var/lib/x: Permission denied"
check "unreadable: section kept" "$(sed -n 2p <<<"$RECOVERY_OS_REPORT")" "  A  (/mnt/a/@)  UNREADABLE: /mnt/a/@ is not a directory"
check "unreadable: run FAILURE" "$(run_status)" "FAILURE"

# --- a btrdasd without the subcommand -----------------------------------------
reset
touch "$WORK/no_subcommand"
check "old binary: a bare call under set -e returns and the run continues" \
    "$(set -e; check_recovery_os run; echo continued)" "continued"
: >"$WORK/log"
check_recovery_os run
check "old binary: FAIL" "${OP_STATUS[recovery_os]}" "FAIL"
check "old binary: detail" "${OP_STATUS[recovery_os_detail]}" \
    "exit code 2: error: unrecognized subcommand 'recovery-os'"
check "old binary: the section says the check failed" "$RECOVERY_OS_REPORT" \
    $'RECOVERY OS\n  CHECK FAILED: exit code 2: error: unrecognized subcommand \'recovery-os\''
check "old binary: error logged" "$(grep -c '^ERROR: .*recovery OS' "$WORK/log")" "1"

# --- the binary missing entirely ----------------------------------------------
reset
BTRDASD_BIN="$WORK/absent"
check_recovery_os run
check "no binary: FAIL" "${OP_STATUS[recovery_os]}" "FAIL"
check "no binary: detail names the exit code" "${OP_STATUS[recovery_os_detail]%%:*}" "exit code 127"
BTRDASD_BIN="$WORK/btrdasd"

# --- not mounted drives are named in the detail --------------------------------
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    Result              current\n  B  not mounted\n  C D  not mounted\n' >"$WORK/out"; echo 0 >"$WORK/rc"
check_recovery_os run
check "some unmounted: detail names them" "${OP_STATUS[recovery_os_detail]}" "nothing needs attention; not mounted: B, C D"
printf 'RECOVERY OS\n  B  not mounted\n' >"$WORK/out"
check_recovery_os run
check "none mounted: nothing inspected, and which" "${OP_STATUS[recovery_os_detail]}" "nothing inspected; not mounted: B"
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    Result              STALE — x\n  B  not mounted\n' >"$WORK/out"; echo 1 >"$WORK/rc"
check_recovery_os run
check "stale and unmounted: both said" "${OP_STATUS[recovery_os_detail]}" "stale — see RECOVERY OS in the report; not mounted: B"

# --- a slow read times out, and says which drive it was on (bd kbzr) ------------
reset
touch "$WORK/time_out"
check "timeout: a bare call under set -e returns and the run continues" \
    "$(set -e; check_recovery_os run; echo continued)" "continued"
: >"$WORK/log"
check_recovery_os run
check "timeout: FAIL" "${OP_STATUS[recovery_os]}" "FAIL"
check "timeout before any note: detail" "${OP_STATUS[recovery_os_detail]}" \
    "recovery-os status timed out after 900 s before reading any drive"
check "timeout: the section says so" "$RECOVERY_OS_REPORT" \
    $'RECOVERY OS\n  CHECK FAILED: recovery-os status timed out after 900 s before reading any drive'
check "timeout: the run status is FAILURE, the exit rule is untouched" "$(run_status)" "FAILURE"
check "timeout: logged as an error" "$(grep -c '^ERROR: .*timed out after 900 s' "$WORK/log")" "1"
check "timeout: no guessed cause" "$(grep -c 'stalled' "$WORK/log" || true)" "0"
printf 'recovery-os: reading A at /mnt/a/@\nrecovery-os: read A in 41.2 s\nrecovery-os: reading B at /mnt/b/@\n' >"$WORK/partial_err"
: >"$WORK/log"
check_recovery_os run
check "timeout mid-drive: detail names the drive" "${OP_STATUS[recovery_os_detail]}" \
    "recovery-os status timed out after 900 s while reading B at /mnt/b/@"
check "timeout mid-drive: the notes are info, not warnings" "$(grep -c '^WARN: ' "$WORK/log" || true)" "0"
check "timeout mid-drive: the earlier drive's time is logged" "$(grep -c '^INFO: .*read A in 41.2 s$' "$WORK/log")" "1"
printf 'recovery-os: reading A at /mnt/a/@\nrecovery-os: read A in 41.2 s\n' >"$WORK/partial_err"
check_recovery_os run
check "timeout after the last drive: detail says so" "${OP_STATUS[recovery_os_detail]}" \
    "recovery-os status timed out after 900 s after reading every mounted drive"
rm -f "${WORK:?}/partial_err" "${WORK:?}/time_out"

# --- the notes of a finished run are info; real stderr still warns ------------------
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    Result              current\n' >"$WORK/out"; echo 0 >"$WORK/rc"
printf 'recovery-os: reading A at /mnt/a/@\nrecovery-os: read A in 3.0 s\n' >"$WORK/err"
: >"$WORK/log"
check_recovery_os run
check "notes only: OK" "${OP_STATUS[recovery_os]}" "OK"
check "notes only: no warning" "$(grep -c '^WARN: ' "$WORK/log" || true)" "0"
check "notes only: both logged at info" "$(grep -cxE 'INFO:   (reading A at /mnt/a/@|read A in 3\.0 s)' "$WORK/log")" "2"
printf 'recovery-os: reading A at /mnt/a/@\nError: x\nsecond\n' >"$WORK/err"; echo 2 >"$WORK/rc"
: >"$WORK/log"
check_recovery_os run
check "a real error beside the notes: its first line is the detail" "${OP_STATUS[recovery_os_detail]}" "exit code 2: Error: x"
check "a real error beside the notes: the rest still warns" "$(grep -c '^WARN:   second$' "$WORK/log")" "1"
rm -f "${WORK:?}/err"

# --- a corrupt state file: the way out reaches the report ----------------------
reset
printf 'RECOVERY OS\n  A  (/mnt/a/@)\n    Result              current\n' >"$WORK/out"
printf "Error: could not record the result: %s: expected value — left as it is; remove it to start over: rm -- '%s'\n" \
    "$DAS_RECOVERY_OS_STATE" "$DAS_RECOVERY_OS_STATE" >"$WORK/err"
echo 2 >"$WORK/rc"
check_recovery_os run
check "corrupt state: FAIL with the fix in the detail" "${OP_STATUS[recovery_os_detail]}" \
    "exit code 2: Error: could not record the result: $DAS_RECOVERY_OS_STATE: expected value — left as it is; remove it to start over: rm -- '$DAS_RECOVERY_OS_STATE'"

# --- one name for the state path --------------------------------------------------
# shellcheck disable=SC2016
check "the script defaults DAS_RECOVERY_OS_STATE, the name the Rust side reads" \
    "$(grep -c '^DAS_RECOVERY_OS_STATE="${DAS_RECOVERY_OS_STATE:-/var/lib/das-backup/recovery-os.json}"$' "$SCRIPT")" "1"
check "no other name for it remains" "$(grep -cE '(\$\{?|^)RECOVERY_OS_STATE([^_A-Z]|$)' "$SCRIPT" || true)" "0"
# shellcheck disable=SC2016
check "the timeout bound is 900 s" "$(grep -c '^RECOVERY_OS_TIMEOUT_SECS=900$' "$SCRIPT")" "1"

# --- main(): wiring -------------------------------------------------------------
main_body="$(awk '/^main\(\) \{/,/^}/' "$SCRIPT")"
# The patterns below are literal script text, not expansions.
# shellcheck disable=SC2016
# shellcheck disable=SC2016
check "main: the check runs after btrbk, expiry and the static pass, before unmount" \
    "$(grep -n -E '^ +(run_btrbk "\$mode"|expire_retired_subvolumes "\$mode"|send_static_subvolumes "\$mode"|check_recovery_os "\$mode"|unmount_all)$' <<<"$main_body" | cut -d: -f2 | tr -s ' ' | tr '\n' '|')" \
    ' run_btrbk "$mode"| expire_retired_subvolumes "$mode"| send_static_subvolumes "$mode"| check_recovery_os "$mode"| unmount_all| unmount_all|'
# shellcheck disable=SC2016
check "main: the DB status comes from run_status" "$(grep -c 'overall_status="\$(run_status)"' <<<"$main_body")" "1"
# shellcheck disable=SC2016
check "main: the subject comes from subject_status" "$(grep -c 'send_report "\$report" "\$(subject_status)"' <<<"$main_body")" "1"

if [[ $fails -eq 0 ]]; then
    echo "ALL RECOVERY OS SHELL TESTS PASSED"
else
    echo "$fails FAILED"
    exit 1
fi
