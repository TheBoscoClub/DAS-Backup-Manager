#!/bin/bash
# recovery-os-vm.sh - update a recovery drive's own OS by booting it in a VM
# Version: 2.11.0
# Date: 2026-12-28
#
# Each role = "mirror" target (a 2 TB recovery drive) carries a fully
# independent install: its own ESP on partition 1, its own root as subvolume
# @ on partition 2 -- and that partition-2 filesystem also receives backups
# from the host. This boots that OS in a libvirt domain of its own --
# recovery-os-updater-<label>, one per role = "mirror" target, each with its
# own NVRAM, console, log and guard channel, all rendered from one template
# (define) -- with the WHOLE physical disk passed through, so it can be
# updated from inside -- keyring, full upgrade, reboot, verify -- without
# rebooting the workstation. bd DAS-Backup-Manager-7wb; the unattended
# update, both drives in one run, the egress rule, the session history and
# the console bridge: bd DAS-Backup-Manager-8249.
#
# What a session guarantees, and how:
#   - The host never mounts or writes the drive while the VM has it. Two
#     kernels mounting one BTRFS filesystem corrupt it. Two guards:
#       1. /run/das-maintenance.lock, taken without waiting and held for the
#          whole session: backups and scrubs wait for it, and the other jobs
#          that mount targets defer.
#       2. `btrdasd recovery-os hold-disk` holds the whole disk open O_EXCL.
#          While it does, the kernel refuses to mount any partition of it, by
#          device or by UUID, in any mount namespace -- while qemu's own
#          non-exclusive open still works (proven on a test VM, bd
#          DAS-Backup-Manager-frb). The holder runs in a session of its own
#          (setsid: no Ctrl-C or hangup reaches it) and in a scope of its own
#          (systemd-run --scope, outside the operator's login session, so
#          ending that session or its user manager does not end it), and it
#          inherits the lock's descriptor: the claim AND the lock outlive this
#          script if it is killed while the VM still runs. The lock's record
#          names the holder, which is what holds it. A holder that dies while
#          the VM runs is replaced at the next check, and tried for at every
#          check until a claim holds again; a session that lost its claim at
#          all ends with exit 5, saying whether it was taken again.
#   - Only a role = "mirror" target: found by the serial config.toml gives
#     it, the serial read back from the disk, and partition 2 carrying the
#     filesystem config mounts that target by (mount_uuid). A serial that also
#     belongs to a role = "primary" target is refused, whatever the mirror
#     entry says.
#   - SATA, not virtio: the recovery OS's initramfs almost certainly lacks
#     virtio drivers. Its default image boots on SATA only if it was built
#     with ahci (installed on a machine with an AHCI controller); one built
#     with the drive already in the USB enclosure may lack it, and the first
#     boot in the VM then needs the fallback entry -- the documented path,
#     not a defect.
#   - btrbk cannot run in the booted OS (bd 1yg, 0zm): the drive holds the
#     received backups on the same partition 2, and a btrbk run by that OS
#     could delete or rewrite them. Two layers:
#       1. The boot record. The nightly backup run records, per drive, what
#          booting its OS would run (`btrdasd recovery-os status
#          --state-file`, /var/lib/das-backup/recovery-os.json) and one
#          verdict: will, may or no. All three go on attended, the guard
#          enforcing -- "will" with a banner telling the operator to disable
#          it in the session (decision 3 of bd 8249); --unattended refuses
#          "will", whatever the options. The record must also be at most
#          MAX_RECORD_AGE_DAYS old and made after this drive's last session
#          (the OS may have changed in it; the time of each session is kept
#          in recovery-os-vm-sessions beside the record, written just before
#          the OS is resumed and again when the disk is back -- never for a
#          session that ended before the resume: that OS never ran, so its
#          record still describes it and a retry is admitted, bd
#          DAS-Backup-Manager-dmxt).
#          --accept-boot-record-risk lets an age or a session
#          through, loudly and into the summary -- never a record that is
#          missing, of another schema, or says nothing about this drive,
#          and never one that is not of this drive's filesystem: its
#          mount_uuid (bd df0) must be the one config mounts the target by,
#          which partition 2 must carry too, so a label pointed at another
#          drive, or a filesystem made again, never inherits the old verdict.
#          The rule that makes the verdict is btrdasd's; this only reads it
#          (jq).
#          Advisory on its own: no static reading of shell and systemd is
#          complete, and a stock install reads "may" for ever.
#       2. The session guard, the enforcement. For this session only, the
#          domain is defined with SMBIOS Type 11 strings that systemd >= 256
#          in the guest turns into units (systemd.system-credentials(7)):
#          btrbk's own units, every cron daemon and every unit the record
#          names as running btrbk are masked -- an empty unit plus a drop-in,
#          sorting last, whose condition can never hold -- and
#          das-vm-guard.service binds a btrbk that refuses (and says so on
#          the kernel log) over every btrbk in the usual bin directories,
#          before udev's coldplug and sysinit.target. A record naming a unit
#          the guard cannot mask is refused on "will" or "may".
#          das-vm-guard-report.service checks all of it and writes a line to
#          the virtio port org.dasbackup.guard -- at the start of every boot
#          and every minute after, each with the boot's id and a sequence
#          number -- which lands in a root-only file here (followed across
#          virtlogd's rotation). Every line is judged: each boot must begin
#          engaged and none may be NOT engaged. The guard's enforcement does
#          not depend on its reporter, so silence after a boot confirmed is
#          a warning, repeated, never a stop -- the reporter died or the OS
#          hung, which this script cannot tell apart -- except after a reset:
#          libvirt's reboot event is watched, and after one the next boot
#          must report engaged within GUARD_SECS, as the first boot must
#          from the start (a reset the watch reads late is placed where the
#          report stood when it read it: the cautious side). A failure on a
#          "will" or "may" record asks the recovery OS to shut down (exit
#          6); on "no" it is a warning. Not seen: a new boot without a
#          reset that says nothing (kexec) -- it is only silence, a
#          warning. A host suspend, or a paused domain,
#          is not silence. The domain is started paused, afresh (never from
#          a managed-save image: one refuses the session), and resumed only
#          if its live definition carries the guard; otherwise it is
#          destroyed before it ran an instruction, and nothing boots.
#          Lifted inside the guest for the update (systemctl stop
#          das-vm-guard: pacman cannot replace a file something is mounted
#          on), engaged again after. Afterwards the domain is defined from
#          the template again; the template itself carries none of it.
#          status and session-end judge the report too, before session-end
#          removes anything, with the resets the session saw (one unanswered
#          is pending, then NOT confirmed) -- and status counts silence too,
#          since it cannot see a reset made after the session ended.
#          Before the report goes, it is kept beside the session history
#          (recovery-os-vm-guard/<label>.report and .state: when the domain
#          started, resumed and, where known, powered off); a recovery OS
#          that never reported is said with how long it ran (bd yvcs).
#   - This script never destroys a running recovery OS -- it could be in the
#     middle of an update. Every stop is an ACPI request (virsh shutdown),
#     sent again until it is off, and bounded (exit 3 at the bound). The one
#     exception, approved by the operator on 2026-10-05 (bd
#     DAS-Backup-Manager-0zm): `virsh destroy` of a domain started --paused
#     and never resumed, whose guest has not executed a single instruction --
#     no firmware, no OS, no write to the disk (started with --force-boot,
#     so never a restored image). destroy_never_resumed is the only call: it
#     refuses once `virsh resume` has been tried, and unless one read
#     immediately before says the domain is paused AND its vCPUs have never
#     run (their CPU time 0: paused alone could be a resume and a pause by
#     something else); a read that fails destroys nothing. A stop that does
#     not land within the bound is left to the operator, with the facts and
#     the trade-off. An
#     interrupt or an expired --timeout leaves the VM, the claim and the lock
#     as they are and says how to finish -- and what the guard was, or that
#     it was not judged.
#   - The host never writes the drive: no mount, no chroot, no copy. Every
#     write -- its ESP included -- is made by its own OS, booted in the VM.
#   - The VM's traffic goes direct (decision 5 of 2026-10-07): before the
#     domain starts, `ip rule add from <the subnet of libvirt's network
#     default> lookup main priority 5100` -- above a VPN exit node's lookup
#     (Tailscale's 5270), for that subnet only -- and it is taken out when the
#     disk is given back, on every way out that gives it back. A session left
#     running (exit 3) leaves it; session-end takes it out once no recovery
#     OS runs. One found in place (a session that did not finish) is taken
#     over and taken out.
#   - --unattended (decisions 1 and 3-8 of bd 8249): the update runs through
#     the recovery OS's own QEMU guest agent (virsh qemu-agent-command,
#     guest-exec; no SSH, no password), only when the boot record says the
#     agent is installed and started at boot, and never on a "will" record.
#     Its steps, each a transient unit in the recovery OS (it outlives a
#     restart of the agent): wait for the guard and the agent; egress -- a
#     NIC without a carrier for CARRIER_SECS gets one link toggle from the
#     host (bd z9zf), then, once the OS's network answers (NET_SECS: the agent is up before the NIC is),
#     the VM's public address must belong to EGRESS_ORG, else nothing is updated;
#     repos -- in the OS's pacman.conf every [REPOS_FIRST*] section comes
#     before any other, or [core] would shadow its builds (bd 1igg);
#     snapshot -- the OS snapshots its own @ read-only to
#     @.pre-update.<YYYYMMDD-HHMM>, keeping the newest 2 (its own btrfs,
#     never the host's); slot -- the last known good pair (the boot slot's
#     entries and files, a writable clone of the snapshot as @.previous, the
#     previous-root entries cachyos-recovery-previous.conf rebuilt from them),
#     refreshed only when the last session proved its desktop, else kept;
#     a failure only warns; repo-level -- with [recovery_os].repo_level = "v3",
#     [cachyos-v3], [cachyos-core-v3] and [cachyos-extra-v3] put above
#     [cachyos] (refused on a CPU without x86-64-v3; unset: nothing changes,
#     bd 54f0); guard-lift (systemctl stop das-vm-guard); keyrings;
#     upgrade (pacman -Syu --noconfirm); packages (qemu-guest-agent and the
#     rescue tools git partclone zip gvfs gvfs-smb gvfs-mtp, and amd-ucode
#     intel-ucode reinstalled); with a package of our own (--package, else
#     [recovery_os].package in config.toml, which only an unattended session
#     uses) das-backup-manager too, which no repository carries (bd eg4j.31,
#     eg4j.32); initramfs (the fallback image added
#     to a preset that lacks it, then mkinitcpio -P); verify-btrbk
#     (pacman -Qkk btrbk: 0 altered files); verify-boot (every file the loader
#     entries name is on the ESP, every LABEL=/UUID= of /etc/fstab
#     resolves -- bd ac82, read inside the OS); guard-engage (started again,
#     every btrbk bound); reboot (a new boot whose guard reports engaged
#     and whose agent answers); kernel (uname -r); desktop (kwin_wayland and plasmashell running); poweroff. Anything
#     unexpected stops it: the recovery OS is asked to power off (its agent,
#     then ACPI until it has; never destroyed), the disk is given back, exit 7.
#   - --wait-lock <minutes>: a scheduled session (the GUI's helper writes a
#     timer for it) may fire while a backup runs: instead of refusing at
#     once, wait up to that long for the target units to be inactive and the
#     maintenance lock to be free, looking every POLL_SECS, then go on as
#     usual (the lock is still taken without waiting: a job that slips in
#     between is refused there). Past the bound: refused, nothing held. A
#     two-drive run waits once, before taking the lock; its children do not.
#   - Both drives in one run (session A B --mode sequential|parallel): ONE
#     process holds the maintenance lock, once, and the egress rule, and runs
#     each drive's session as its child through that lock's descriptor;
#     sequential runs the second drive only after a first that exited 0, or
#     5 on warnings of its own session alone (decision 9, below); parallel
#     runs both at once.
#   - The session history: one JSON line per drive per session that took
#     the lock, in recovery-os-vm-history.jsonl beside the boot record;
#     `history` prints it and `clean-runs` counts a drive's consecutive clean
#     unattended sessions (any failed, kept, warned or overridden one resets
#     it to 0).
#   - console-socket: for a running session, the domain's VNC (libvirt's
#     root-only socket) offered through a socket of its own -- mode 0600, of
#     one user, in a fresh 0711 directory of root's under
#     /run/das-recovery-os-vm (0711) -- by socat, for one connection; taken
#     away when the disk is given back. No libvirt group, no ACL is changed.
#
# Usage (as root; history and clean-runs need only read access):
#   recovery-os-vm.sh define
#   recovery-os-vm.sh session <A|B|label> [--unattended] [--dry-run]
#                             [--timeout <minutes>] [--wait-lock <minutes>]
#                             [--accept-boot-record-risk]
#                             [--package <path> --package-sha256 <hex>]
#   recovery-os-vm.sh session <A|B|label> <A|B|label>
#                             [--mode sequential|parallel] [--unattended]
#                             [--dry-run] [--timeout <minutes>]
#                             [--wait-lock <minutes>]
#                             [--accept-boot-record-risk]
#   recovery-os-vm.sh session-end <A|B|label>
#   recovery-os-vm.sh provision <A|B|label> --iso <path> --package <path>
#                             --package-sha256 <hex> --authorized-keys <file>
#                             [--also-replace <@.archive.name>]... [--dry-run]
#                             [--detach] [--wait-lock <minutes>]
#   recovery-os-vm.sh provision <A|B|label> --undo --iso <path>
#   recovery-os-vm.sh status
#   recovery-os-vm.sh screenshot <A|B|label> <file.png>
#   recovery-os-vm.sh console-socket <A|B|label> <uid>
#   recovery-os-vm.sh history [<A|B|label>]
#   recovery-os-vm.sh clean-runs <A|B|label>
#
# Progress, for the GUI's helper to parse (one line each, on stdout; the
# label never holds a space):
#   PROGRESS <label> <step> <event>[ <message>]
#       step: preflight, start, wait, boot, egress, repos, snapshot, slot, guard-lift,
#       keyrings, upgrade, packages, initramfs, verify-btrbk, verify-boot,
#       guard-engage, reboot, kernel, poweroff, giveback; event: start, ok,
#       fail (the message says why). An attended session has preflight,
#       start, wait and giveback only.
#   OUTPUT <label> <step> <text>      a line a step printed in the recovery OS
#   RESULT <label> <exit> <outcome>   a drive's session ended (after it took
#                                     the lock): outcome clean (0), warnings
#                                     (5), kept (3, 4) or failed (any other)
#   DRIVE <label> <exit|skipped>      a two-drive run: each drive's end
#   Every other line is for people. console-socket prints only the socket's
#   path on stdout; clean-runs only the count.
#
# A and B are shorthands for the one role = "mirror" target whose label
# contains that letter as a dash-separated word (system-recovery-A-2tb).
#
# Exit status:
#   0  done
#   1  refused, failed or interrupted -- nothing is held (a started domain
#      without the guard is destroyed while still paused: nothing ran, a
#      retry is safe, and a repeat means a cause to fix; a session
#      interrupted as its recovery OS powered off gives everything back and
#      says what the guard was -- 5 if it did not confirm on a "no" record)
#   2  usage
#   3  the recovery OS is still running (an interrupt, --timeout without a
#      shutdown, or a shutdown asked for the guard and not done within
#      DAS_RECOVERY_VM_GRACE_SECS): the claim and the lock are KEPT; finish
#      with session-end. The message says first what the guard was: engaged,
#      NOT confirmed (power it off now), or not yet judged
#   4  the disk could not be returned completely (a detach, or the holder's
#      exit, failed): the claim and the lock are KEPT; finish with session-end
#   5  the session ended and the disk was given back, but something needs a
#      look (see the summary): the claim was lost while the VM ran (taken
#      again or not), the drive re-enumerated during the session, a
#      partition was mounted afterwards, the device scan failed, the
#      boot-record check was overridden (a dry run with the override too),
#      the session guard did not confirm on a "no" record, its reporter went
#      silent, lost lines or left its last one unfinished at power-off, time
#      was skipped between two looks (a host suspend, or this script
#      stopped: the guest may have run unwatched), the reset watch stopped,
#      or it could not be taken out of the domain's definition again
#   7  an unattended update stopped at a step (the summary and its PROGRESS
#      fail line name it): the recovery OS was asked to power off -- its
#      agent, and ACPI until it went; never destroyed -- and the disk was
#      given back; nothing after that step ran. Stopped at keyrings,
#      upgrade, packages or initramfs, the OS may be half-upgraded (the
#      power-off may end pacman mid-transaction): the summary names the
#      @.pre-update.<stamp> snapshot to roll back to. Not off within
#      DAS_RECOVERY_VM_GRACE_SECS: 3, as above
#   6  the session guard did not confirm on a "will" or "may" record: the
#      recovery OS was asked to shut down (ACPI, again until it went; never
#      destroyed) and powered off, or powered off by itself without
#      confirming -- a session interrupted as it did, too -- and the disk was
#      given back. status and session-end exit 6 (5 on a "no" record) when
#      the guard's report says NOT engaged, is missing for a recovery OS that
#      ran, cannot be read, shows a reset the session saw that no boot after
#      it answered (once shut off, or GUARD_SECS after it; pending before),
#      or -- status, for one not shut off -- has been silent for GUARD_SECS
#   A two-drive run exits with the gravest of its drives': 4, 3, 6, 7, 5,
#   then 1 (a drive skipped is not one), else 0; and 5 when its egress rule
#   could not be taken out. Sequential, the second drive starts after a
#   first that exited 0, or 5 for causes that stayed in its own session
#   only: the guard unconfirmed on a "no" record, its reporter's lost or
#   unfinished lines, the guard left in the domain's definition, the egress
#   rule not taken out, a dry run with --accept-boot-record-risk. A 5 for
#   the host, the enclosure or the mechanism -- the claim lost, the drive
#   re-enumerated, a partition mounted afterwards (or not known), the device
#   scan failed, time skipped, the reset watch stopped -- stops it, and so
#   does a 5 with no cause recorded, unreadable, or not in either list (a
#   real session's override, units the guard cannot mask, a silent
#   reporter). The warnings and the run's closing lines name the cause.
#   Any other exit (1, 3, 4, 6, 7) always stops it.
#
# The unit a session runs in. A session's exit is its outcome (1 refused,
# 3/4 kept, 5 warnings, 6 guard, 7 stopped), never a malfunction of the
# unit around it -- and cachyos-sentinel restarts every unit it sees
# failed. A restarted session is a second boot of the recovery drive, and an
# unattended one replaces the drive's pre-update snapshot with one taken
# AFTER the update (observed 2026-10-10: one session run three more times).
# So a session that is the main process of a system service (its cgroup, and
# the unit's MainPID is this process) refuses, before the lock and the drive,
# unless the unit counts 1 3 4 5 6 7 as success and has Restart=no. The
# helper's generated das-recovery-os-update-* units do; a session the helper
# runs as its own child is not the unit's main process and is not judged.
# `session ... --detach` starts the session in a transient unit of that shape
# (--collect: gone once it ends, failed or not, so nothing is left to
# restart) and prints its name.
#
# Every step is logged to stdout and to the journal (tag das-recovery-os-vm).
#
# Test seams -- tests/test_recovery_os_vm.sh. Never set them in real use:
#   DAS_RECOVERY_VM_TEST_ROOT   prefix for every host path this script reads
#                               or writes (/run, /dev/disk/by-id, /sys,
#                               firmware). With it set, the lock taken is NOT
#                               the one backups and scrubs take; it is announced.
#   DAS_RECOVERY_VM_TEST_LOOP   a loop device (major 7, checked with stat)
#                               backed by a regular file, to lend instead of the
#                               drive. Only with a full target label; it
#                               replaces the drive's identity checks (serial,
#                               filesystem UUID) and nothing else. One drive
#                               only: a two-drive run refuses it.
#   DAS_RECOVERY_VM_TEST_LOOPS  the same for each drive by name, so a two-drive
#                               run can be proven on two copies:
#                               "<label>=/dev/loopN <label>=/dev/loopM" (full
#                               labels, separated by blanks). Every entry is
#                               checked at every use; two entries that lead to
#                               one file are refused, and so is a drive it does
#                               not name -- its real drive is never lent
#                               instead. Never both forms.
#   DAS_RECOVERY_OS_STATE       the boot record to read instead (and the session
#                               times beside it). Only with the test hatch, and
#                               the hatch only with it: the record is what keeps
#                               a real drive's backups safe from its own OS, the
#                               hatch lends a loop file, and a hatch session must
#                               never count as a session of the real drive.
#   DAS_RECOVERY_VM_TEST_NO_EGRESS_RULE
#                               with the hatch only: put no egress rule in
#                               place (the unattended egress check's
#                               counter-test, on a real VM)
#   DAS_RECOVERY_VM_POLL_SECS (5), DAS_RECOVERY_VM_MINUTE_SECS (60),
#   DAS_RECOVERY_VM_GRACE_SECS (600), DAS_RECOVERY_VM_GUARD_SECS (900),
#   DAS_RECOVERY_VM_RESEND_SECS (20), DAS_RECOVERY_VM_CLOCK_GAP_SECS (120),
#   DAS_RECOVERY_VM_UPDATE_SECS (7200: the full upgrade's limit),
#   DAS_RECOVERY_VM_AGENT_SECS (GUARD_SECS: the agent's to answer after the
#   start), DAS_RECOVERY_VM_AGENT_GRACE_SECS (300: its silence while a step
#   runs), DAS_RECOVERY_VM_NET_SECS (120: the egress step's wait for the
#   recovery OS's network), DAS_RECOVERY_VM_CARRIER_SECS (20: a NIC's time
#   without a carrier before the host toggles its link),
#   DAS_RECOVERY_VM_SESSIONS_LOCK_SECS (30: the wait for another session to
#   finish writing its session time)                         clocks
#   DAS_RECOVERY_VM_EGRESS_ORG  what the direct path egresses as (ipinfo.io's
#                               org line begins with it), e.g. AS64500;
#                               overrides [recovery_os].egress_org; with
#                               neither, the egress step refuses
#   DAS_RECOVERY_VM_REPOS_FIRST the repository family that must come first in
#                               the recovery OS's pacman.conf: cachyos by
#                               default; empty, the order is not judged
#   BTRDASD_BIN, DAS_CONFIG     as in backup-run.sh
# Set by a two-drive run for each drive's session, never by hand:
#   DAS_RECOVERY_VM_LOCK_FD (the run's descriptor of the maintenance lock),
#   DAS_RECOVERY_VM_MODE (sequential or parallel), DAS_RECOVERY_VM_EGRESS_HELD,
#   DAS_RECOVERY_VM_CAUSE_FILE (sequential: where the drive writes the causes
#   of its exit 5, one word a line, for the run to read)

set -euo pipefail
# One locale: bracket ranges then mean ASCII (bd 1bsx's class), and virsh
# says "shut off" -- what this script waits for -- in English.
export LC_ALL=C
# And no bracket range anyway (the tree's rule, bd 1bsx): digits are
# [[:digit:]], letters are spelt out.
readonly ASCII_LOWER=abcdefghijklmnopqrstuvwxyz
readonly ASCII_LETTERS=abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ
# No job control: the holder must start in this process group, so that
# `setsid` gives it a session of its own without forking a second time.
set +m
# The holder's transient scope: <prefix>-<label>, -<n> for a replacement.
readonly HOLDER_UNIT_PREFIX="das-recovery-os-holder"

# One libvirt domain per role = "mirror" target (bd DAS-Backup-Manager-7wb,
# the operator's decision of 2026-10-04): recovery-os-updater-<label>, each
# with its own NVRAM, console, log and guard channel, rendered from the one
# template. DOMAIN is the domain of the drive a command is about
# (set_domain); LEGACY_DOMAIN is the one shared domain of before, which
# define retires.
readonly DOMAIN_BASE="recovery-os-updater"
readonly LEGACY_DOMAIN="$DOMAIN_BASE"
DOMAIN=""
readonly LIBVIRT_URI="qemu:///system"
# The NAT network the template puts the VM on: its subnet is what the egress
# rule routes (decision 5 of 2026-10-07).
readonly LIBVIRT_NETWORK="default"
readonly LOG_TAG="das-recovery-os-vm"
# Every unit that mounts the backup targets. Not named DAS_*: load_targets
# evals `btrdasd config dump-env`, which writes that namespace.
readonly TARGET_UNITS=(das-backup.service das-backup-full.service das-scrub.service das-backup-doctor.service)

SELF="$(readlink -f -- "${BASH_SOURCE[0]}")"
readonly SELF
SCRIPT_DIR="$(dirname -- "$SELF")"
readonly SCRIPT_DIR
BTRDASD_BIN="${BTRDASD_BIN:-/usr/bin/btrdasd}"
DAS_CONFIG="${DAS_CONFIG:-/etc/das-backup/config.toml}"

readonly TEST_ROOT="${DAS_RECOVERY_VM_TEST_ROOT:-}"
readonly TEST_LOOP="${DAS_RECOVERY_VM_TEST_LOOP:-}"
readonly TEST_LOOPS="${DAS_RECOVERY_VM_TEST_LOOPS:-}"
# Whether this run lends loop files. The map counts even when it is empty: it
# then names no drive, and no drive is lent -- never the real one instead.
TEST_HATCH=false
if [[ -n "$TEST_LOOP" || -n "${DAS_RECOVERY_VM_TEST_LOOPS+set}" ]]; then
    TEST_HATCH=true
fi
readonly TEST_HATCH
readonly POLL_SECS="${DAS_RECOVERY_VM_POLL_SECS:-5}"
readonly MINUTE_SECS="${DAS_RECOVERY_VM_MINUTE_SECS:-60}"
readonly GRACE_SECS="${DAS_RECOVERY_VM_GRACE_SECS:-600}"
# How long the recovery OS has, from its start, to report the session guard,
# and at most between two of its reports. Sized from the guide's own first
# boot: firmware and boot menu, a default entry that cannot find its root
# (a systemd initramfs waits 90 s for it), the operator rebooting into the
# fallback entry, and that boot -- a 5-minute limit races it.
readonly GUARD_SECS="${DAS_RECOVERY_VM_GUARD_SECS:-900}"
# How often a request to shut down is sent again until the recovery OS is
# off: one sent while it is in its firmware, boot menu or initramfs is
# dropped (QEMU drops a power-button press the guest has not enabled).
readonly RESEND_SECS="${DAS_RECOVERY_VM_RESEND_SECS:-20}"
# Two looks this far apart mean this script did not run in between -- a host
# suspend (the recovery OS did not run either), or this script stopped: the
# guard's clock does not count that time. A look takes at most about 45 s
# (a holder claimed again), so this is well above any look's own length.
readonly CLOCK_GAP_SECS="${DAS_RECOVERY_VM_CLOCK_GAP_SECS:-120}"
# Unattended sessions: how long the full upgrade may take, how long the guest
# agent has to answer after the start, and how long it may be silent while a
# step runs (pacman restarting it, or systemd re-executing).
readonly UPDATE_SECS="${DAS_RECOVERY_VM_UPDATE_SECS:-7200}"
readonly AGENT_SECS="${DAS_RECOVERY_VM_AGENT_SECS:-$GUARD_SECS}"
readonly AGENT_GRACE_SECS="${DAS_RECOVERY_VM_AGENT_GRACE_SECS:-300}"
# How long the desktop has, after the reboot that ends an unattended update,
# to show kwin_wayland and plasmashell (the proof a run is "clean" by; the
# slot keeps the last known good pair until a run proves it).
readonly DESKTOP_SECS="${DAS_RECOVERY_VM_DESKTOP_SECS:-600}"
# How long the egress step waits for the recovery OS's network before it
# judges: the guest agent answers before NetworkManager has a lease (bd slu9,
# 2026-10-12: the step ran 0.5 s before the NIC began activating).
readonly NET_SECS="${DAS_RECOVERY_VM_NET_SECS:-120}"
# How long a NIC in the recovery OS may sit without a carrier before the host
# toggles its link, once (bd z9zf, 2026-10-30: NetworkManager held drive A's
# enp1s0 "unavailable" for 131 s while the host's bridge port forwarded; a
# link toggle from the host brought it up at once).
readonly CARRIER_SECS="${DAS_RECOVERY_VM_CARRIER_SECS:-20}"
# The repository family that must come first in the recovery OS's pacman.conf
# (the start of its sections' names): pacman takes a package from the first
# repository that carries it, so [core] above [cachyos] shadowed CachyOS's
# builds -- llvm-libs 23 beside a mesa built against LLVM 22, a dead desktop
# on both drives (2026-10-07, bd 1igg). Empty: the order is not judged.
readonly REPOS_FIRST="${DAS_RECOVERY_VM_REPOS_FIRST-cachyos}"
# What the VM's direct path egresses as, the start of ipinfo.io's org line
# (decision 5 of 2026-10-07): this variable, else [recovery_os].egress_org in
# config.toml (load_targets). No built-in ISP: unset, the egress step refuses
# (bd DAS-Backup-Manager-6pd3).
EGRESS_ORG="${DAS_RECOVERY_VM_EGRESS_ORG:-}"
# The egress rule's priority: above Tailscale's lookup 52 (5270).
readonly EGRESS_PRIORITY=5100
# provision: the CachyOS live ISO a drive is rebuilt from must be exactly this
# one (cachyos-desktop-linux-260809.iso, its published .sha256), and the
# payload cdrom (the installer, the package, the keys) is built here.
readonly ISO_SHA256="${DAS_RECOVERY_VM_ISO_SHA256:-959f6577f45e25ee9fd8c220fd221b08e4ea79412c7315c0f922dd6d86d5e33c}"
readonly PAYLOAD_DIR="${DAS_RECOVERY_VM_PAYLOAD_DIR:-/var/lib/libvirt/images}"
# How long the new OS's first boot has, after its agent answers, for the sync
# unit's status and the desktop.
readonly FIRSTBOOT_SECS="${DAS_RECOVERY_VM_FIRSTBOOT_SECS:-600}"
# How long a session waits for another to finish writing its session time.
readonly SESSIONS_LOCK_SECS="${DAS_RECOVERY_VM_SESSIONS_LOCK_SECS:-30}"
readonly PROVISION_STEP_NAMES="egress payload capture replace-os pacstrap configure package bootloader repos verify unmount"

# Installed side by side by CMake: ${prefix}/lib/das-backup/{this script,libvirt/}.
# The template; each drive's definition is rendered from it (render_domain_xml)
# into DOMAIN_XML, beside the session's other state.
readonly DOMAIN_TEMPLATE="$SCRIPT_DIR/libvirt/$DOMAIN_BASE.xml"
DOMAIN_XML=""
# Must match indexer/src/scrub.rs MAINTENANCE_LOCK_PATH and backup-run.sh.
readonly MAINTENANCE_LOCK="$TEST_ROOT/run/das-maintenance.lock"
# The backup singleton (backup.md "Maintenance Interlock"): define rewrites
# what a backup run reads, so it takes this first, then the maintenance lock
# -- always that order, never the reverse (bd DAS-Backup-Manager-o1re).
readonly BACKUP_LOCK="$TEST_ROOT/run/das-backup.lock"
readonly STATE_DIR="$TEST_ROOT/run/das-recovery-os-vm"
# libvirt's log of each domain (qemu:///system): a line at each start and
# each stop, "<UTC time>+0000: shutting down, reason=...". Read only for when
# a recovery OS that never reported powered off (bd DAS-Backup-Manager-yvcs).
readonly QEMU_LOG_DIR="$TEST_ROOT/var/log/libvirt/qemu"
readonly LIBVIRT_STOP_RE='^([[:digit:]]{4}-[[:digit:]]{2}-[[:digit:]]{2} [[:digit:]]{2}:[[:digit:]]{2}:[[:digit:]]{2})(\.[[:digit:]]+)?\+0000: shutting down'
# The egress rule's subnet, while a rule this script put in place is there.
readonly EGRESS_FILE="$STATE_DIR/egress.rule"
readonly BY_ID="$TEST_ROOT/dev/disk/by-id"
readonly SYS_BLOCK="$TEST_ROOT/sys/block"
# This process's cgroup: the service unit it is the main process of, if any.
readonly CGROUP_FILE="$TEST_ROOT/proc/self/cgroup"
# Every exit of a session that is its outcome, not a malfunction: the unit
# around it must count them as success (SuccessExitStatus), or
# cachyos-sentinel restarts the session. Must match render_service in
# indexer/src/recovery_os/schedule.rs.
readonly SESSION_OUTCOME_EXITS="1 3 4 5 6 7"

# The boot record (bd DAS-Backup-Manager-1yg): the schemas this reads (4 adds
# the guest agent, which only --unattended needs), and the age past which it
# no longer describes the drive (the nightly run rewrites it daily; a week of
# misses is not a record of today's OS).
readonly OS_STATE_SCHEMAS="3 4"
readonly MAX_RECORD_AGE_DAYS=8
# One line per fact; every string cleaned of control characters, since unit
# names and reasons come from the recovery OS itself. A runner is said by the
# name the guard would mask: the unit that runs btrbk, or for a cron file
# (a source with a slash) the cron daemon that runs it.
# shellcheck disable=SC2016 # jq's variables, not the shell's
readonly BOOT_RECORD_JQ='def clean: tostring | gsub("[[:cntrl:]]"; "?");
"schema\t\(.schema_version | clean)",
"schematype\t\(.schema_version | type)",
(if .schema_version == 3 or .schema_version == 4 then
   .drives[$label] as $d
   | if $d == null then "entry\tnone"
     else
       "entry\tpresent",
       "checked\t\($d.checked_epoch | clean)",
       "checkedtype\t\($d.checked_epoch | type)",
       "fs\t\(($d.mount_uuid // "") | clean)",
       "fstype\t\($d.mount_uuid | type)",
       (if $d.error != null then "error\t\(($d.error | clean) as $e | if $e == "" then "an error without text" else $e end)"
        elif $d.os == null then "error\tno OS was inspected"
        else empty end),
       (if $d.os == null then empty else
          "verdict\t\(($d.os.btrbk_at_boot.verdict // "") | clean)",
          (($d.os.btrbk_at_boot.reasons // [])[] | "reason\t\(clean)"),
          (($d.os.btrbk_at_boot.runners // [])[]
           | (if ((.source // "") | tostring | contains("/")) then .via else .source end) // ""
           | "runner\t\(clean)"),
          ($d.os.guest_agent as $g
           | if $g == null then "agent\tnot recorded (a record of schema 3, made before it was read)"
             elif $g.state == "read" then "agent\tread \($g.installed == true) \($g.enabled == true)", "agentwhy\t\(($g.why // "") | clean)"
             else "agent\t\(($g.state // "unknown") | clean)", "agentwhy\t\(($g.reason // "") | clean)" end),
          ($d.os.enabled_units as $u
           | if $u == null then "units\tnot recorded"
             elif $u.state == "listed" then "units\tlisted", (($u.units // [])[] | "unit\t\(.name | clean)")
             else "units\t\(($u.state // "unknown") | clean)\(if $u.reason then ": " + ($u.reason | clean) else "" end)" end)
        end)
     end
 else empty end)'

# The session guard (bd DAS-Backup-Manager-0zm): its two units, the drop-in
# that pulls both into the boot, the virtio port its report goes through,
# where btrbk can be (both covered when present), what is always masked, and
# the names a mask is ever given -- the characters unit names are made of,
# starting with a letter or digit, and only units that can run something.
readonly GUARD_UNIT="das-vm-guard.service"
readonly GUARD_REPORT_UNIT="das-vm-guard-report.service"
readonly GUARD_DROPIN="sysinit.target~das-vm-guard"
readonly GUARD_PORT="org.dasbackup.guard"
# Every directory a PATH lookup visits for btrbk on a usr-merged or split
# system; the record names the units that run btrbk, not the binary each one
# resolves to (schema 3), so these are covered whatever the record says.
readonly GUARD_BTRBK_PATHS=(/usr/bin/btrbk /usr/local/bin/btrbk /usr/local/sbin/btrbk /usr/sbin/btrbk /bin/btrbk /sbin/btrbk)
readonly GUARD_DEFAULT_MASKS=(btrbk.service btrbk.timer cronie.service crond.service)
# Two strings a mask: 4 of the guard's own + 2 x 64 = 132, inside the 255
# SMBIOS OEM strings one structure can count.
readonly GUARD_MAX_MASKS=64
readonly GUARD_ISSUE="/run/issue.d/das-vm-guard.issue"
# What runs in place of btrbk, and the credential that carries it.
readonly GUARD_STUB="/run/das-vm-guard/btrbk"
readonly GUARD_STUB_CRED="das-vm-guard.btrbk"
# Each mask's drop-in: named to sort after any an administrator writes
# (systemctl edit writes override.conf), with a condition that can never hold
# -- nothing can exist under /dev/null.
readonly GUARD_MASK_DROPIN="zzzzzzzz-das-vm-guard"
readonly GUARD_NEVER="/dev/null/das-vm-guard"
# Where systemd-debug-generator writes extra units and drop-ins (it runs with
# them ahead of /etc and /usr), and how often the recovery OS reports.
readonly GUARD_EARLY="/run/systemd/generator.early"
readonly GUARD_HEARTBEAT_SECS=60
# Unit names, ASCII spelled out: a range ([A-Z]) follows the locale's
# collation, and systemd refuses ":" in a credential's name.
readonly UNIT_NAME_RE='^[abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789][abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_.@-]*\.(service|timer|socket|path)$'
# One line of the guard's report: what, then " seq " and its number in this
# boot (from 1), then " boot " and the boot's id.
readonly REPORT_LINE_RE='^(.*) seq ([123456789][0123456789]{0,8}) boot ([0123456789abcdef]{8}-[0123456789abcdef]{4}-[0123456789abcdef]{4}-[0123456789abcdef]{4}-[0123456789abcdef]{12})$'
# What libvirt's event stream says when the domain is reset -- a reboot
# inside it, or virsh reset (virsh-domain-event.c, the generic print).
RESET_EVENT=""
# How many rotated files of the report virtlogd keeps (.0 the newest) are
# looked for at most; its max_backups is 3 by default.
readonly REPORT_BACKUPS_MAX=10
# A reason that begins with what runs: "unit ..." or "timer starts unit, which ...".
readonly REASON_UNITS_RE='^([^ ]+)( starts ([^ ]+), which )?'

# How long the holder has to announce its claim (a spun-down disk may take
# seconds to open), and to exit after SIGTERM. In tenths of a second.
readonly HOLDER_START_TICKS=300
readonly HOLDER_STOP_TICKS=100

# Patterns, kept in variables so that =~ treats them as regular expressions.
readonly NAME_RE="<name>([^<]+)</name>"
readonly LOADER_RE="<loader [^>]*>([^<]+)</loader>"
readonly TEMPLATE_RE="<nvram template='([^']+)'"
readonly SOURCE_RE="<source (dev|file)='([^']*)'"
readonly HELD_RE="^held (.+) pid ([[:digit:]]+)$"
# The template's lines each drive's domain makes its own (render_domain_xml).
readonly UUID_LINE_RE="^  <uuid>[^<]+</uuid>$"
readonly NVRAM_LINE_RE="^( +<nvram template=')[^']+('>)[^<]+(</nvram>)$"
readonly LOADER_LINE_RE="^( +<loader [^>]*>)[^<]+(</loader>)$"
readonly MAC_LINE_RE="^( +)<mac address='[^']+'/>$"
# libvirt's network address, and the live domain's VNC socket.
readonly NET_ADDR_RE="address='([^']+)'"
readonly NET_PREFIX_RE="prefix='([[:digit:]]+)'"
readonly NET_MASK_RE="netmask='([^']+)'"
readonly IPV4_RE="^[[:digit:]]{1,3}\\.[[:digit:]]{1,3}\\.[[:digit:]]{1,3}\\.[[:digit:]]{1,3}$"
readonly VNC_SOCKET_RE="socket='([^']+)'"

# ---------------------------------------------------------------------------
# Session state, read by the EXIT trap
# ---------------------------------------------------------------------------
LABEL=""             # the target's config label
LABEL_EXPLICIT=false # given in full, not as a one-letter shorthand
SERIAL=""
DISK=""        # the whole-disk path lent to the VM (by-id, or the test loop)
DISK_DEV=""    # what it resolved to (/dev/sdX) when the session began
HOLDER_FILE="" # record: holder pid, the disk path, the holder's scope
HOLDER_OUT=""  # the holder's stdout (its one `held` line)
HOLDER_ERR=""  # the holder's stderr
DISK_XML_FILE=""
LOCK_FD="" # set while THIS process holds the maintenance lock's descriptor
SLOCK_FD="" # set while THIS process holds the backup singleton (define only)
# The job a lock record names when it is not a drive's session ("define").
LOCK_JOB=""
HOLDER_PID=""
HOLDER_STARTING=false
HOLDER_SIGNALLED=false                                         # stop_holder found it running and sent SIGTERM
HOLDER_FAILURE=""                                              # why start_holder failed
HOLDER_LOSSES=0                                                # holders that died while the VM may have used the disk
HOLDER_STARTS=0                                                # holders started this session (names their scopes)
HOLDER_UNIT=""                                                 # the current holder's scope unit
REENUMERATED=false                                             # the by-id link led elsewhere during the session
CLAIM_GAP=false                                                # the claim was lost and no claim holds yet
HOLDER_RESULT="no holder left to stop"                         # what giving the disk back did with the holder
OS_STATE_FILE="$TEST_ROOT/var/lib/das-backup/recovery-os.json" # the boot record
SESSIONS_FILE=""                                               # the session times, beside the boot record
SESSIONS_FAILURE=""                                            # why they could not be read or written
LAST_SESSION=""                                                # this label's last session time, if one is recorded
ACCEPT_BOOT_RISK=false
BOOT_OVERRIDES=() # what --accept-boot-record-risk let through
VERDICT=""        # the boot record's btrbk-at-boot verdict: will, may or no
REC_UNITS=()      # the record's enabled units, when it lists them
REC_REASONS=()    # what its verdict rests on
REC_RUNNERS=()    # the name each runner it found would be masked by
MASKS=()          # the units the session guard masks
GUARD_ENTRIES=()  # the SMBIOS strings that carry the guard
GUARD_EXPECT=""   # the one line a recovery OS whose guard holds reports
GUARD_EXPECT_C="" # ...in short: the mask list as its digest
GUARD_EXPECT_LIFTED_C=""
GUARD_FILE=""              # where that report lands: the port's file on this host
RESET_FILE=""              # the resets the reset watch saw, with where the report stood
RESET_WATCH_PID=""         # the reset watch: a reader of libvirt's event stream
RESET_VIRSH_PID=""         # the virsh whose event stream it reads: this script's child
RESET_VIRSH_STARTING=false # set just before that virsh starts: on_exit uses $!
RESET_VIRSH_BEFORE=""      # $! before that virsh started
RESET_LINES_READ=0         # lines of RESET_FILE already taken
RESET_WATCH_DOWN=""        # why the reset watch is not running, once it stopped
RESETS=0                   # resets of the VM seen this session
DESTROYED=false            # destroy_never_resumed destroyed the domain
DESTROY_STATE=""           # what destroy_never_resumed read the domain's state as
MAY_HAVE_RUN=false         # ...and found it resumed by something else (not paused, or its vCPUs ran)
GUARD_XML_FILE=""          # the domain definition with the guard, as defined
GUARDED=false              # the guard MAY be in the domain's definition (set before defining)
GUARD_CONFIRMED=false
GUARD_OPTIONAL=""     # provision's live system: it may carry no reporter at all
GUARD_OPTIONAL_NOTE="" # ...and what its guard did not show, said once
HISTORY_MODE=""       # provision or undo; else the session's RUN_MODE
P_ALSO=()             # provision: the @.archive.* names also set aside
INSTALL_USER=""       # provision: the new OS's account, [recovery_os].install_user (load_targets)
INSTALL_TIMEZONE=""   # provision: the new OS's time zone, [recovery_os].timezone; dump-env always gives it: the configured zone, else the host's own, else UTC (load_targets)
REPO_LEVEL=""         # unattended repo-level step: [recovery_os].repo_level (load_targets)
P_DOCS=()             # provision: the installation's own documents, $LOCAL_DOCS_DIR/*.md
LOCAL_DOCS_DIR=""     # provision: where they are, [recovery_os].local_docs_dir as dump-env resolved it (load_targets)
LOCAL_DOCS_ERROR=""   # ...or why dump-env could not resolve it
PROVISION_STAMP=""    # provision: the stamp of every *.replaced.<stamp> name
PROVISION_NEW_STARTED=false # provision: the new OS was started (its first boot)
PAYLOAD_ISO=""        # provision, a session with a package: the payload cdrom image, removed at the end
PACKAGE_FILE=""       # an unattended session: the das-backup-manager package to install
PACKAGE_SHA=""        # ...and the sha256 it must have
PACKAGE_ISO=""        # ...and its cdrom while it may be in the domain's definition
PACKAGE_LEFT=""       # ...and why it could not be taken out again
PACKAGE_CONFIGURED=false # ...and whether the two came from config.toml, not --package
CONFIG_PACKAGE=""     # [recovery_os].package and .package_sha256 (load_targets):
CONFIG_PACKAGE_SHA="" # what an unattended session given no --package installs
SERIES_SUBDIR=""      # the marker's target_subdir=, root_series= and state_series=
SERIES_ROOT=""        # as btrdasd reads them from config.toml (load_targets)
SERIES_STATE=""
CAPTURE_FILE=""       # provision: where the capture step's lines are kept
CAPTURE_LOST=""       # ...and why a line of it could not be written
SLOT_WARNING=""       # why slot B (the previous kernel set) was not refreshed
DESKTOP_PROVEN=false  # this session saw kwin_wayland and plasmashell after its last boot
GUARD_FAILED=false    # it did not confirm (GUARD_RESULT says how)
GUARD_SHUT_DOWN=false # ...and the recovery OS was asked to shut down for it
GUARD_RESULT="not booted"
GUARD_LEFT=""          # why the guard could not be taken out of the definition
GUARD_EXPECT_LIFTED="" # the line of a recovery OS whose guard is lifted for the update
GUARD_STATE_FILE=""    # the session's guard state, for status and session-end
UNMASKABLE=()          # what the record names that the guard cannot mask
# The guard's clock: seconds the recovery OS could run, counted from its
# resume -- not while it is paused, not across a gap between two looks.
GCLOCK=0
G_TICK_AT=0     # SECONDS at the last look
G_LAST_LINE=0   # GCLOCK when the last report line arrived
G_GAPS=0        # gaps between two looks (a host suspend, or this script stopped), unless
G_GAP_SECS=0    # the domain read paused on both sides -- and the time they took
G_TICK_STATE="" # the domain's state at the last look
# What must still prove itself: "start" (the first boot) or "reset" (the boot
# after one), from a boot whose first line comes at or after PROOF_POS in
# the report, before GCLOCK reaches PROOF_DEADLINE. Empty: nothing.
PROOF_WHY=""
PROOF_POS=0
PROOF_DEADLINE=0
PROOF_AT=0        # when the first reset not answered was (seconds since the epoch)
PROOF_ANSWERED="" # what the line just judged answered: start, reset, or nothing
PROOF_LATE_BOOT="" # a boot shown engaged that cannot answer the reset (late_reset_text)
J_UNRESET_BOOT=""  # a boot that began with no reset recorded before it
SILENT=false      # silent past GUARD_SECS now, with no reset since (a warning)
SILENT_NEXT=0     # GCLOCK at which that is said again
SILENCES=0        # how many times it went silent
SILENCE_LONGEST=0
G_WATCH_DOWN_AT=0      # GCLOCK when the reset watch was found stopped
G_LIFTS_SAID=0         # lifts already said
G_OFF_AT=""            # when this session saw the domain off (seconds since the epoch)
REPORT_LOSSES=()       # what of the report was lost (cut, or gone before it was read)
SHUTDOWN_ASKED=0       # how often the recovery OS was asked to shut down
SHUTDOWN_SECS=0        # ...over how long
RESUME_ATTEMPTED=false # `virsh resume` was tried: never destroy from here on
ATTACHED=false         # the disk MAY be in the domain's definition (set before attaching)
STARTED=false          # `virsh start` was attempted, so the guest may have written
DONE=false             # nothing left for the trap to undo
KEEP_REASON=""
RETURN_FAILURE=""
SCAN_RESULT="not needed"
MOUNT_RESULT="not checked"
DRY_RUN=false
TIMEOUT_MIN=""
WAIT_LOCK_MIN="" # session --wait-lock
TARGET_ARG=""
SESSION_START=0
VM_START=0
SESSION_EPOCH=0
UNATTENDED=false # session --unattended
DETACH=false     # session --detach: start it in a transient unit and return
RUN_MODE=single  # single, or a two-drive run's: sequential or parallel
PAIR_MODE=sequential
TARGET_ARG2="" # the second drive of a two-drive run
PAIR_DONE=false PAIR_KEPT=false PAIR_RCS=() PAIR_LABELS=()
# The maintenance lock's descriptor came from a two-drive run that holds it.
LOCK_INHERITED=false
EGRESS_HELD=false  # ...and so does its egress rule
CAUSE_FILE=""      # ...and where a sequential one reads this drive's exit-5 causes
EGRESS_OWNED=false # this process put the egress rule in place (or took one over)
EGRESS_SUBNET="" EGRESS_COUNT=0 EGRESS_FAILURE=""
EGRESS_RESULT="not needed"
HISTORY_FILE=""     # the session history, beside the boot record
GUARD_KEEP_DIR=""   # each drive's last guard report and its times, beside it
HISTORY_ARMED=false # this session took the lock: its end is written there
HOST_MOUNT_LIST=""  # the drive's partitions found mounted on the host, as lsblk lists them
HOST_MOUNT_LINES=() # what clearing them said (history: host_mounts)
HISTORY_FAILURE="" HISTORY_LINES=""
# An attended session of a "will" drive (decision 3 of bd 8249).
WILL_BANNER=false
readonly WILL_BANNER_TEXT="this OS runs btrbk at boot; the guard is stopping it now; disable it in this session (mask the unit the boot record names), then let the next backup run record the drive again"
REC_AGENT="" # the record's guest agent: "read <installed> <enabled>", or why not
REC_AGENT_WHY=""
UNATTENDED_FAILED="" UNATTENDED_STAGE="" UNATTENDED_WHY="" UNATTENDED_DEADLINE=0
UNATTENDED_HALF=""     # said when a step that changes the OS was stopped
PRE_UPDATE_SNAPSHOT="" # the snapshot step's @.pre-update.<stamp>
KERNEL=""              # what an unattended session's reboot came back with
STAGE_N=0 OUT_PART="" OUT_LAST=""
GSH_RC="" GSH_OUT="" GSH_WHY="" AGENT_OUT=""
CONSOLE_FILE="" # the console bridge's record: pid, directory
RENDER_FAILURE=""
FW_CODE="" FW_VARS="" FW_FAILURE=""
D_UUID="" D_MAC=""
LOG_PREFIX=""       # "[label] " in a drive's session of a two-drive run
LOG_TO_STDERR=false # console-socket prints only the socket path on stdout

# ---------------------------------------------------------------------------
# Output
# ---------------------------------------------------------------------------
log() {
    if [[ "$LOG_TO_STDERR" == true ]]; then
        printf '%s%s\n' "$LOG_PREFIX" "$*" >&2
    else
        printf '%s%s\n' "$LOG_PREFIX" "$*"
    fi
    logger -t "$LOG_TAG" -- "$LOG_PREFIX$*" || :
}

warn() {
    printf '%sWARNING: %s\n' "$LOG_PREFIX" "$*" >&2
    logger -p user.warning -t "$LOG_TAG" -- "${LOG_PREFIX}WARNING: $*" || :
}

# The reader's layout (bd DAS-Backup-Manager-eg4j.19): a fact is one row, its
# name in a fixed column, so the eye finds it; a long list is counted and says
# where it is kept in full (the boot record, the history), never repeated
# inline; the line that decides the outcome stands apart from routine ones,
# and every run ends with a RESULT block. Times are the host's local time with
# its zone. Same words in the journal and the GUI: they travel one pipe.
row() { # row <name> <text...>
    local name=$1
    shift
    log "$(printf '%-14s %s' "$name" "$*")"
}
section() { log "━━ $* ━━"; }
subsection() { log "── $* ──"; }

LAST_REFUSAL=""     # the reason of the refusal that ended this run, for its RESULT row
RESULT_CONTEXT=""   # a session, a two-drive run or a provision: refusals end in a RESULT block
RESULT_PRINTED=false
REASON_FILE="${DAS_RECOVERY_VM_REASON_FILE:-}" # a two-drive run's drive: where its status and reason go for the run's RESULT block

refuse() {
    LAST_REFUSAL="$*"
    # Apart from the routine lines above it: a blank line, on the stream the
    # GUI shows with the reason.
    printf '\n%sREFUSED: %s\n' "$LOG_PREFIX" "$*" >&2
    logger -p user.err -t "$LOG_TAG" -- "${LOG_PREFIX}REFUSED: $*" || :
    # Nothing taken: no session end will come, so the run's result is said here.
    if [[ -n "$RESULT_CONTEXT" && -z "$LOCK_FD" && "$HISTORY_ARMED" != true ]]; then
        print_result 1
    fi
    exit 1
}

usage_text() {
    cat <<EOF
Usage: $(basename -- "$SELF") COMMAND   (as root; history and clean-runs read only)

Boot one recovery drive's own OS in a libvirt domain of its own
($DOMAIN_BASE-<label>), with the whole disk passed through, to update it
without rebooting the workstation.

  define                 define or update every recovery drive's domain from
                         $DOMAIN_TEMPLATE,
                         and retire the shared $LEGACY_DOMAIN of before (each
                         shut off, with no disk attached)
  session <A|B|label> [--unattended] [--dry-run] [--timeout <minutes>]
          [--wait-lock <minutes>] [--accept-boot-record-risk] [--detach]
          [--package <path> --package-sha256 <hex>]
                         lend one role = "mirror" drive to its VM, boot it
                         with the session guard (btrbk cannot run in it),
                         wait until it powers off, give the disk back --
                         only when the nightly run's record is of the
                         drive's filesystem (mount_uuid), is fresh, and is
                         newer than the drive's last session (the flag lets
                         an age or a session through, loudly); a record
                         saying its OS will run btrbk at boot goes on with
                         a banner: disable it in the session.
                         --unattended: the update itself, through the
                         recovery OS's guest agent (its record must say the
                         agent runs at boot; never on "will")
                         --package: with --unattended, one drive: also install
                         this das-backup-manager package (an absolute path),
                         which no repository carries; never an older version.
                         Without it, an unattended session -- of both drives
                         too -- installs the one [recovery_os].package and
                         .package_sha256 name in config.toml, if they do
                         --wait-lock: wait up to that many minutes for a
                         running backup or scrub to finish, instead of
                         refusing at once
                         --detach: start the session in a transient unit
                         of its own (das-recovery-os-session-<label>-<time>,
                         SuccessExitStatus=1 3 4 5 6 7, collected when it
                         ends) and print its name -- the way to run one in
                         the background. A session that is the main process
                         of a unit without that line refuses: a warned or
                         failed session would leave the unit failed, and
                         cachyos-sentinel would run it again
  session <A|B|label> <A|B|label> [--mode sequential|parallel] [...]
                         both drives in one run, under one lock: one after
                         the other (the default; the second only after a
                         first that exited 0, or 5 on its own session's
                         warnings alone), or at once
  provision <A|B|label> --iso <path> --package <path> --package-sha256 <hex>
            --authorized-keys <file> [--also-replace <@.archive.name>]...
            [--dry-run] [--detach] [--wait-lock <minutes>]
                         rebuild the drive's OS from the CachyOS live ISO
                         inside its VM: the host writes nothing to the
                         drive; p2 keeps every received backup; the old OS
                         is set aside as *.replaced.<stamp> until the new
                         one has booted. Exit 7 names the step it stopped
                         at. Never while the other recovery drive is not a
                         usable fallback: its last session failed or kept,
                         or its record "will", absent or unreadable
  provision <A|B|label> --undo --iso <path>
                         rename the set-aside OS back (until delete-replaced
                         has started; the new root is set aside, never deleted)
  session-end <A|B|label>
                         finish a session whose driver died (VM shut off);
                         judges the guard's report before removing anything
  status                 each drive's domain, attached disk and guard;
                         holder, lock, egress rule
  screenshot <A|B|label> <file.png>
                         that drive's VM screen as a PNG, while it runs
  console-socket <A|B|label> <uid>
                         for a running session: its VNC through a socket
                         only user <uid> can open, once; prints its path
  history [<A|B|label>]  the session history, one JSON line per session
  clean-runs <A|B|label> consecutive clean unattended sessions of the drive

Exit status: 0 done; 1 refused, failed or interrupted, nothing held;
2 usage; 3 the recovery OS is still running and keeps the disk and the lock;
4 the disk could not be returned completely and is kept (finish 3 and 4 with
session-end); 5 done and given back, but see the summary's warnings (a dry
run that needed --accept-boot-record-risk exits 5 too); 6 the session guard
did not confirm on a "will" or "may" record, so the recovery OS was shut down
(never destroyed) and the disk given back; 7 an unattended update stopped at
a step (named), the recovery OS was powered off and the disk given back.
status and session-end exit 6 (5 on a "no" record) when the guard's report
says it is not engaged, cannot be judged, shows a reset its session saw that
no boot after it answered in time, or -- for a recovery OS not shut off --
has been silent too long. Progress lines (PROGRESS, OUTPUT, RESULT, DRIVE):
see the script's header.
EOF
}

usage() {
    usage_text >&2
    exit 2
}

format_duration() {
    local s=$1
    printf '%dh %02dm %02ds' $((s / 3600)) $((s % 3600 / 60)) $((s % 60))
}

# ---------------------------------------------------------------------------
# Small helpers
# ---------------------------------------------------------------------------
virsh_() {
    virsh --connect "$LIBVIRT_URI" "$@"
}

# captured <variable> <command...>: run the command, put what it printed
# (stdout and stderr, trailing newlines gone) into <variable>, and return its
# status. `if x="$(cmd)"` cannot be trusted for that: bash runs nothing, and
# calls the assignment true with x empty, when it has no descriptor free for
# the substitution's pipe (measured, bash 5.3, `ulimit -n` 3 and 4; bd
# DAS-Backup-Manager-tzwf, uk3v.2). So the command's status comes back inside
# its own capture, on a last line of its own; a capture without that line was
# never made: 125, and the variable says so.
captured() {
    local __var="$1" __out __last
    shift
    __out="$("$@" 2>&1 && printf '\nstatus=0' || printf '\nstatus=%s' "$?")"
    __last="${__out##*$'\n'}"
    if [[ "$__last" != status=* || ! "${__last#status=}" =~ ^[[:digit:]]+$ ]]; then
        printf -v "$__var" '%s' "no answer: the command's output could not be captured (no descriptor free for its pipe?)"
        return 125
    fi
    __out="${__out%"$__last"}"
    while [[ "$__out" == *$'\n' ]]; do
        __out="${__out%$'\n'}"
    done
    printf -v "$__var" '%s' "$__out"
    return "${__last#status=}"
}

require_root() {
    if [[ "$(id -u)" != 0 ]]; then
        refuse "must run as root: sudo $SELF ..."
    fi
}

# A path that goes into a libvirt definition and onto command lines: only the
# characters udev itself uses in /dev/disk/by-id names.
check_path_chars() {
    if [[ ! "$1" =~ ^/[${ASCII_LETTERS}[:digit:]/#+.:=@_-]+$ ]]; then
        refuse "the path '$1' has characters this script will not put in a libvirt definition"
    fi
}

# The first capture of regular expression $1 on a line of file $2.
xml_value() {
    local line
    while IFS= read -r line; do
        if [[ "$line" =~ $1 ]]; then
            printf '%s\n' "${BASH_REMATCH[1]}"
            return 0
        fi
    done <"$2"
    return 1
}

# Every disk's source in a domain definition, one per line ("(no source)"
# for one without). libvirt prints one element per line.
disk_sources() {
    local line in_disk=false src=""
    while IFS= read -r line; do
        if [[ "$line" == *"<disk "* ]]; then
            in_disk=true
            src="(no source)"
        fi
        if [[ "$in_disk" == true && "$line" =~ $SOURCE_RE ]]; then
            src=${BASH_REMATCH[2]}
        fi
        if [[ "$in_disk" == true && "$line" == *"</disk>"* ]]; then
            printf '%s\n' "$src"
            in_disk=false
        fi
    done <<<"$1"
}

# Whether $1 is in the domain's persistent definition. When that cannot be
# read the answer is yes: the cautious one, since "no" lets the lock go.
disk_in_definition() {
    local xml src found=1
    if ! xml="$(virsh_ dumpxml --inactive "$DOMAIN" 2>&1)"; then
        warn "cannot read $DOMAIN's definition: $xml"
        return 0
    fi
    # Read to the end: leaving early breaks the writer's pipe.
    while IFS= read -r src; do
        if [[ "$src" == "$1" ]]; then
            found=0
        fi
    done < <(disk_sources "$xml")
    return "$found"
}

current_state() {
    local s
    if captured s virsh_ domstate "$DOMAIN"; then
        printf '%s\n' "$s"
    else
        printf 'unknown (virsh: %s)\n' "$s"
    fi
}

# "sdj2 on /mnt/x, ..." for every mounted partition of disk $1 (empty when
# none); fails when lsblk does, so nothing unread passes for "unmounted".
mounted_partitions() {
    local out name mps list=""
    out="$(lsblk -nr -o NAME,MOUNTPOINTS -- "$1" 2>&1)" || return 1
    while read -r name mps; do
        if [[ -n "$mps" ]]; then
            list+="${list:+, }$name on ${mps//\\x0a/ and }"
        fi
    done <<<"$out"
    printf '%s' "$list"
}

# Partition $2 of whole disk $1: by-id names take -partN, devices ending in
# a digit (loop0, nvme0n1) take pN, the rest take N.
partition_path() {
    if [[ "$1" == */disk/by-id/* ]]; then
        printf '%s-part%s\n' "$1" "$2"
    elif [[ "$1" =~ [[:digit:]]$ ]]; then
        printf '%sp%s\n' "$1" "$2"
    else
        printf '%s%s\n' "$1" "$2"
    fi
}

# The holder record: line 1 the pid, line 2 the disk, line 3 the holder's
# scope unit (absent in a record of a holder started some other way).
read_record() {
    REC_PID=""
    REC_DEV=""
    REC_UNIT=""
    { IFS= read -r REC_PID && IFS= read -r REC_DEV; } <"$1" 2>/dev/null || return 1
    { IFS= read -r _ && IFS= read -r _ && IFS= read -r REC_UNIT; } <"$1" 2>/dev/null || REC_UNIT=""
    [[ "$REC_PID" =~ ^[[:digit:]]+$ && -n "$REC_DEV" ]]
}

write_record() {
    local tmp="$HOLDER_FILE.tmp"
    (umask 077 && printf '%s\n%s\n%s\n' "$1" "$DISK" "$HOLDER_UNIT" >"$tmp")
    mv -f -- "$tmp" "$HOLDER_FILE"
}

# Whether pid $1 is a running `btrdasd recovery-os hold-disk --device $2`.
# A zombie has an empty command line, so it does not count; neither does a
# recycled pid running something else.
holder_alive() {
    local cmd
    [[ "$1" =~ ^[[:digit:]]+$ ]] || return 1
    # stderr first: a gone pid fails the < redirection, which would print.
    cmd="$(tr '\0' ' ' 2>/dev/null <"/proc/$1/cmdline")" || return 1
    [[ "$cmd" == *" recovery-os hold-disk --device $2 "* ]]
}

# SIGTERM the holder and wait until it has gone; 1 if it will not go.
# HOLDER_SIGNALLED says whether it was still there to be told.
stop_holder() {
    local i
    HOLDER_SIGNALLED=false
    holder_alive "$1" "$2" || return 0
    HOLDER_SIGNALLED=true
    kill -TERM "$1" 2>/dev/null || :
    for ((i = 0; i < HOLDER_STOP_TICKS; i++)); do
        holder_alive "$1" "$2" || return 0
        sleep 0.1
    done
    return 1
}

# The lock, said in one line: free, or held and by whom (its first line,
# which every holder writes). The probe takes the lock for an instant.
lock_report() {
    local first=""
    if [[ ! -e "$MAINTENANCE_LOCK" ]]; then
        printf 'free (not taken since boot)\n'
        return 0
    fi
    first="$(head -n 1 -- "$MAINTENANCE_LOCK" 2>/dev/null)" || first=""
    if (flock -n 9) 9<"$MAINTENANCE_LOCK"; then
        printf 'free%s\n' "${first:+ (last holder: $first)}"
    else
        name_lock_holder "$first"
        printf 'held by: %s\n' "$LOCK_HOLDER"
    fi
}

disk_xml() {
    cat <<EOF
<disk type='block' device='disk'>
  <driver name='qemu' type='raw' cache='none' io='native'/>
  <source dev='$1'/>
  <target dev='sda' bus='sata'/>
  <boot order='${2:-1}'/>
</disk>
EOF
}

# A read-only SATA cdrom: $1 the image, $2 its target dev, $3 its boot order.
cdrom_xml() {
    cat <<EOF
<disk type='file' device='cdrom'>
  <driver name='qemu' type='raw'/>
  <source file='$1'/>
  <target dev='$2' bus='sata'/>
  <readonly/>
  <boot order='$3'/>
</disk>
EOF
}

# ---------------------------------------------------------------------------
# Which drive
# ---------------------------------------------------------------------------

# The targets from config.toml, through the same export backup-run.sh uses.
load_targets() {
    local env_text i label_var role_var serials_var serial_var uuid_var label
    if ! env_text="$("$BTRDASD_BIN" config dump-env --config "$DAS_CONFIG")"; then
        refuse "btrdasd could not read $DAS_CONFIG"
    fi
    # dump-env leaves a key out when it is unset: clear the names first, so an inherited
    # variable of the same name can never stand in for config.toml (review L2).
    unset DAS_RECOVERY_OS_EGRESS_ORG DAS_RECOVERY_OS_INSTALL_USER DAS_RECOVERY_OS_LOCAL_DOCS_DIR DAS_RECOVERY_OS_LOCAL_DOCS_ERROR DAS_RECOVERY_OS_REPO_LEVEL DAS_RECOVERY_OS_TIMEZONE \
        DAS_RECOVERY_OS_PACKAGE DAS_RECOVERY_OS_PACKAGE_SHA256 \
        DAS_RECOVERY_SUBDIR DAS_RECOVERY_ROOT_SERIES DAS_RECOVERY_STATE_SERIES
    eval "$env_text"
    # Checked where they are used (use_configured_package), not here: a
    # mistake in them must not keep session-end from giving a drive back.
    CONFIG_PACKAGE="${DAS_RECOVERY_OS_PACKAGE:-}"
    CONFIG_PACKAGE_SHA="${DAS_RECOVERY_OS_PACKAGE_SHA256:-}"
    # What a drive's marker says of the backups: a session given a package and
    # a provision need them (check_series checks them).
    SERIES_SUBDIR="${DAS_RECOVERY_SUBDIR:-}"
    SERIES_ROOT="${DAS_RECOVERY_ROOT_SERIES:-}"
    SERIES_STATE="${DAS_RECOVERY_STATE_SERIES:-}"
    # The egress org from config.toml, when the environment gave none. Config::load
    # does not validate, so the characters are checked here as for the variable.
    if [[ -z "$EGRESS_ORG" ]]; then
        EGRESS_ORG="${DAS_RECOVERY_OS_EGRESS_ORG:-}"
        if [[ -n "$EGRESS_ORG" && ! "$EGRESS_ORG" =~ ^[${ASCII_LETTERS}[:digit:]][${ASCII_LETTERS}[:digit:]\ ]*$ ]]; then
            refuse "[recovery_os].egress_org in $DAS_CONFIG takes letters, digits and spaces (an AS number: AS64500)"
        fi
    fi
    # The account provision creates on the new OS: config.toml only, no
    # built-in name. Checked here as the installer checks it (a POSIX user
    # name, not root); provision_preflight refuses when it is unset.
    INSTALL_USER="${DAS_RECOVERY_OS_INSTALL_USER:-}"
    if [[ -n "$INSTALL_USER" ]] &&
        { [[ ! "$INSTALL_USER" =~ ^[abcdefghijklmnopqrstuvwxyz_][abcdefghijklmnopqrstuvwxyz0123456789_-]{0,31}$ ]] || [[ "$INSTALL_USER" == root ]]; }; then
        refuse "[recovery_os].install_user in $DAS_CONFIG is not a user name (a lower-case letter or _, then up to 31 of a-z 0-9 _ -; not root)"
    fi
    # The new OS's time zone: dump-env resolves it (config.toml, else the host's own, else UTC); no built-in zone. Absent only from an older btrdasd; then
    # the installer's UTC. Checked here by shape as Config::validate checks it
    # (one unquoted word in the step script); the installer checks the zone
    # file in the new OS (bd cnjc).
    INSTALL_TIMEZONE="${DAS_RECOVERY_OS_TIMEZONE:-}"
    if [[ -n "$INSTALL_TIMEZONE" && ! "$INSTALL_TIMEZONE" =~ ^[${ASCII_LETTERS}[:digit:]_+-]+(/[${ASCII_LETTERS}[:digit:]_+-]+)*$ ]]; then
        refuse "[recovery_os].timezone in $DAS_CONFIG is not a time zone name (an IANA name such as Europe/Berlin, or UTC)"
    fi
    # The repository level the unattended repo-level step sets up: unset (the
    # generic x86-64 repositories) or a level it knows (bd 54f0). Checked
    # here as Config::validate checks it: it goes into a step script.
    REPO_LEVEL="${DAS_RECOVERY_OS_REPO_LEVEL:-}"
    case "$REPO_LEVEL" in
        "" | v3) ;;
        *) refuse "[recovery_os].repo_level in $DAS_CONFIG is not a level the session knows (v3, or unset for the generic x86-64 repositories)" ;;
    esac
    # The local documents' directory, resolved once by btrdasd (bd
    # DAS-Backup-Manager-5237.6) and never derived here; only provision reads it.
    LOCAL_DOCS_DIR="${DAS_RECOVERY_OS_LOCAL_DOCS_DIR:-}"
    LOCAL_DOCS_ERROR="${DAS_RECOVERY_OS_LOCAL_DOCS_ERROR:-}"
    TARGET_LABELS=()
    declare -gA T_ROLE=()
    declare -gA T_SERIALS=()
    declare -gA T_UUIDS=()
    for ((i = 0; i < DAS_TARGET_COUNT; i++)); do
        label_var="DAS_TARGET_${i}_LABEL"
        role_var="DAS_TARGET_${i}_ROLE"
        serials_var="DAS_TARGET_${i}_SERIALS"
        serial_var="DAS_TARGET_${i}_SERIAL"
        uuid_var="DAS_TARGET_${i}_MOUNT_UUID"
        label="${!label_var}"
        TARGET_LABELS+=("$label")
        T_ROLE[$label]="${!role_var:-}"
        T_SERIALS[$label]="${!serials_var:-${!serial_var:-}}"
        T_UUIDS[$label]="${!uuid_var:-}"
    done
}

mirror_labels() {
    local label out=""
    for label in "${TARGET_LABELS[@]}"; do
        if [[ "${T_ROLE[$label]}" == mirror ]]; then
            out+="${out:+, }$label"
        fi
    done
    printf '%s' "${out:-none}"
}

# $1 is a label, or one letter naming the one mirror target whose label has
# it as a dash-separated word. Sets LABEL and LABEL_EXPLICIT.
resolve_label() {
    local arg=$1 label matches=()
    if [[ -n "${T_ROLE[$arg]+set}" ]]; then
        LABEL=$arg
        LABEL_EXPLICIT=true
    elif [[ "$arg" =~ ^[${ASCII_LETTERS}]$ ]]; then
        arg=${arg^^}
        for label in "${TARGET_LABELS[@]}"; do
            if [[ "${T_ROLE[$label]}" == mirror && "-$label-" == *"-$arg-"* ]]; then
                matches+=("$label")
            fi
        done
        if ((${#matches[@]} != 1)); then
            refuse "'$1' matches ${#matches[@]} role = \"mirror\" targets (${matches[*]:-none}) -- give the label (mirror targets: $(mirror_labels))"
        fi
        LABEL=${matches[0]}
        LABEL_EXPLICIT=false
    else
        refuse "no target labelled '$arg' in $DAS_CONFIG (mirror targets: $(mirror_labels))"
    fi
    if [[ "${T_ROLE[$LABEL]}" != mirror ]]; then
        refuse "'$LABEL' is a role = \"${T_ROLE[$LABEL]}\" target -- only a role = \"mirror\" recovery drive is ever lent to the VM"
    fi
    HOLDER_FILE="$STATE_DIR/$LABEL.holder"
    HOLDER_OUT="$STATE_DIR/$LABEL.holder.out"
    HOLDER_ERR="$STATE_DIR/$LABEL.holder.err"
    DISK_XML_FILE="$STATE_DIR/$LABEL.disk.xml"
    GUARD_FILE="$STATE_DIR/$LABEL.guard"
    GUARD_XML_FILE="$STATE_DIR/$LABEL.domain.xml"
    GUARD_STATE_FILE="$STATE_DIR/$LABEL.guard.state"
    RESET_FILE="$STATE_DIR/$LABEL.resets"
    CONSOLE_FILE="$STATE_DIR/$LABEL.console"
    set_domain "$LABEL"
}

# The domain of drive $1: recovery-os-updater-<label>. Its definition is
# rendered from the template into DOMAIN_XML (render_domain_xml) when a
# command needs it.
set_domain() {
    if [[ ! "$1" =~ ^[${ASCII_LETTERS}[:digit:]._-]+$ ]]; then
        refuse "the label '$1' has characters this script will not put in a libvirt domain's name (letters, digits, '.', '_' and '-' only)"
    fi
    DOMAIN="$DOMAIN_BASE-$1"
    DOMAIN_XML="$STATE_DIR/$1.plain.xml"
    DOMAIN_NEW="$STATE_DIR/$1.plain.xml.new" # the render target, before the rename
    # What libvirt's event stream says when the domain is reset -- a reboot
    # inside it, or virsh reset (virsh-domain-event.c, the generic print).
    RESET_EVENT="event 'reboot' for domain '$DOMAIN'"
}

# The fixed identity of drive $1's domain, derived from its label so that
# every define gives the same one (libvirt refuses to redefine a name under
# another UUID; a new MAC is a new network card to the recovery OS): D_UUID
# and D_MAC, from the SHA-256 of the label.
domain_identity() {
    local h
    h="$(printf 'das-backup %s %s' "$DOMAIN_BASE" "$1" | sha256sum)" || refuse "cannot derive the identity of $1's domain"
    h=${h:0:64}
    [[ "$h" =~ ^[0123456789abcdef]{64}$ ]] || refuse "cannot derive the identity of $1's domain"
    D_UUID="${h:0:8}-${h:8:4}-8${h:13:3}-a${h:17:3}-${h:20:12}"
    D_MAC="52:54:00:${h:32:2}:${h:34:2}:${h:36:2}"
}

# The UEFI firmware of the VMs, into FW_CODE and FW_VARS: the pair the
# template names when both files are installed, else the first pair QEMU's
# firmware descriptors offer (docs/interop/firmware.json: read in file-name
# order, one in /etc replacing the packaged one of its name) that fits the
# template's <loader>: x86_64, q35, no Secure Boot, code and variables in two
# raw flash files, both installed (bd DAS-Backup-Manager-vv0). 1 when there is
# none, with FW_FAILURE set; FW_CODE and FW_VARS are then the template's own.
readonly FW_DESCRIPTOR_JQ='
    select((."interface-types" // []) | index("uefi"))
    | select(any(.targets[]?; .architecture == "x86_64" and any(.machines[]?; startswith("pc-q35"))))
    | select(any(.features[]?; . == "secure-boot" or . == "requires-smm" or . == "enrolled-keys") | not)
    | .mapping
    | select(.device == "flash" and ((.mode // "split") == "split"))
    | select(.executable.format == "raw" and ."nvram-template".format == "raw")
    | .executable.filename, ."nvram-template".filename'
readonly FW_PATH_RE='^/[[:alnum:]._/+-]+$'
pick_firmware() {
    local dir file name out code vars names=()
    local -A descriptor=()
    FW_FAILURE=""
    FW_CODE="$(xml_value "$LOADER_RE" "$DOMAIN_TEMPLATE")" || FW_CODE=""
    FW_VARS="$(xml_value "$TEMPLATE_RE" "$DOMAIN_TEMPLATE")" || FW_VARS=""
    if [[ -z "$FW_CODE" || -z "$FW_VARS" ]]; then
        FW_FAILURE="$DOMAIN_TEMPLATE names no firmware loader or no NVRAM template"
        return 1
    fi
    if [[ -r "$TEST_ROOT$FW_CODE" && -r "$TEST_ROOT$FW_VARS" ]]; then
        return 0
    fi
    for dir in "$TEST_ROOT/usr/share/qemu/firmware" "$TEST_ROOT/etc/qemu/firmware"; do
        for file in "$dir"/*.json; do
            [[ ! -e "$file" ]] || descriptor["${file##*/}"]="$file"
        done
    done
    if ((${#descriptor[@]} > 0)); then
        mapfile -t names < <(printf '%s\n' "${!descriptor[@]}" | LC_ALL=C sort)
    fi
    for name in "${names[@]}"; do
        # An empty or broken descriptor offers nothing; the next one may.
        out="$(jq -r "$FW_DESCRIPTOR_JQ" 2>/dev/null <"${descriptor[$name]}")" || continue
        code="${out%%$'\n'*}" vars="${out#*$'\n'}"
        if [[ "$code" =~ $FW_PATH_RE && "$vars" =~ $FW_PATH_RE && -r "$TEST_ROOT$code" && -r "$TEST_ROOT$vars" ]]; then
            FW_CODE="$code" FW_VARS="$vars"
            return 0
        fi
    done
    [[ ! -r "$TEST_ROOT$FW_CODE" ]] || code="$FW_VARS"
    [[ -r "$TEST_ROOT$FW_CODE" ]] || code="$FW_CODE"
    FW_FAILURE="the UEFI firmware $code is not installed (Arch, Fedora: edk2-ovmf; Debian: ovmf) -- $DOMAIN_TEMPLATE names it, and no descriptor in /usr/share/qemu/firmware or /etc/qemu/firmware offers another for x86_64 without Secure Boot (raw code and variable files, both installed; read with jq)"
    return 1
}

# Drive $LABEL's definition, rendered from the template into DOMAIN_XML: its
# name, UUID, NVRAM file and MAC address are its own, and the firmware is the
# installed one (pick_firmware); nothing else differs.
# Each line replaced must be in the template exactly once, and the network
# must be LIBVIRT_NETWORK, or nothing is written: 1, with RENDER_FAILURE set.
# Never a refusal itself: giving a disk back renders it too, and must go on.
render_domain_xml() {
    local line n_name=0 n_uuid=0 n_nvram=0 n_loader=0 n_mac=0 n_net=0 out
    RENDER_FAILURE=""
    if [[ ! -r "$DOMAIN_TEMPLATE" ]]; then
        RENDER_FAILURE="the domain template $DOMAIN_TEMPLATE is missing -- install the project (cmake --install) first"
        return 1
    fi
    domain_identity "$LABEL"
    # None installed is define's refusal, never this one's: the template's own
    # paths stay, as they did before there was a choice.
    pick_firmware || log "$FW_FAILURE"
    out=""
    while IFS= read -r line || [[ -n "$line" ]]; do
        if [[ "$line" == "  <name>$DOMAIN_BASE</name>" ]]; then
            n_name=$((n_name + 1)) line="  <name>$DOMAIN</name>"
        elif [[ "$line" =~ $UUID_LINE_RE ]]; then
            n_uuid=$((n_uuid + 1)) line="  <uuid>$D_UUID</uuid>"
        elif [[ "$line" =~ $NVRAM_LINE_RE ]]; then
            n_nvram=$((n_nvram + 1)) line="${BASH_REMATCH[1]}$FW_VARS${BASH_REMATCH[2]}/var/lib/libvirt/qemu/nvram/${DOMAIN}_VARS.fd${BASH_REMATCH[3]}"
        elif [[ "$line" =~ $LOADER_LINE_RE ]]; then
            n_loader=$((n_loader + 1)) line="${BASH_REMATCH[1]}$FW_CODE${BASH_REMATCH[2]}"
        elif [[ "$line" =~ $MAC_LINE_RE ]]; then
            n_mac=$((n_mac + 1)) line="${BASH_REMATCH[1]}<mac address='$D_MAC'/>"
        elif [[ "$line" == "  <title>DAS recovery OS updater</title>" ]]; then
            line="  <title>DAS recovery OS updater: $LABEL</title>"
        fi
        [[ "$line" != *"<source network='$LIBVIRT_NETWORK'/>"* ]] || n_net=$((n_net + 1))
        out+="$line"$'\n'
    done <"$DOMAIN_TEMPLATE"
    if ((n_name != 1 || n_uuid != 1 || n_nvram != 1 || n_loader != 1 || n_mac != 1 || n_net != 1)); then
        RENDER_FAILURE="$DOMAIN_TEMPLATE is not of the shape this script renders each drive's domain from: <name>$DOMAIN_BASE</name>, <uuid>, <nvram>, <loader>, one <mac> and <source network='$LIBVIRT_NETWORK'/> each once (found $n_name, $n_uuid, $n_nvram, $n_loader, $n_mac, $n_net)"
        return 1
    fi
    if ! make_state_dir || ! (umask 077 && printf '%s' "$out" >"$DOMAIN_XML.new" && mv -f -- "$DOMAIN_XML.new" "$DOMAIN_XML"); then
        rm -f -- "${DOMAIN_NEW:?}"
        RENDER_FAILURE="cannot write $DOMAIN_XML"
        return 1
    fi
}

# The session state directory: root's, 0711 -- nothing in it can be listed
# by anyone else, and every file in it is root's and 0600, but a console
# bridge's own directory in it (console-socket) must be reachable by the user
# it is made for.
make_state_dir() {
    install -d -m 0711 -- "$STATE_DIR" && chmod 0711 -- "$STATE_DIR"
}

# The allow-list is config's, never a list in this script: the serial must
# belong to a role = "mirror" target and to no other kind of target.
require_attachable_serial() {
    local label s serials allowed=false
    for label in "${TARGET_LABELS[@]}"; do
        read -ra serials <<<"${T_SERIALS[$label]}"
        for s in "${serials[@]}"; do
            if [[ "$s" != "$1" ]]; then
                continue
            fi
            if [[ "${T_ROLE[$label]}" == mirror ]]; then
                allowed=true
            else
                refuse "serial $1 belongs to '$label', a role = \"${T_ROLE[$label]}\" target -- a drive of the primary backup is never lent to the VM"
            fi
        done
    done
    if [[ "$allowed" != true ]]; then
        refuse "serial $1 is no role = \"mirror\" target's"
    fi
}

# $2, which $1 names, is a whole loop device over a regular file: LOOP_DEV is
# then the device and LOOP_FILE that file. Refuses anything else.
check_test_loop() {
    local kind out backing_file
    kind="$(stat -L -c '%F:%t' -- "$2" 2>&1)" || refuse "$1=$2: $kind"
    if [[ "$kind" != "block special file:7" ]]; then
        refuse "$1=$2 is not a loop device (stat: $kind) -- the test hatch takes a loop device only"
    fi
    check_path_chars "$2"
    LOOP_DEV="$(readlink -f -- "$2")" || refuse "cannot resolve $2"
    out="$(lsblk -dnr -o TYPE -- "$LOOP_DEV" 2>&1)" || refuse "lsblk cannot read $LOOP_DEV: $out"
    if [[ "$out" != loop ]]; then
        refuse "$LOOP_DEV is a '$out', not a whole loop device"
    fi
    # A loop over a real drive would be that drive under another name.
    backing_file="$SYS_BLOCK/$(basename -- "$LOOP_DEV")/loop/backing_file"
    LOOP_FILE="$(head -n 1 -- "$backing_file" 2>/dev/null)" || LOOP_FILE=""
    if [[ -z "$LOOP_FILE" ]]; then
        refuse "$LOOP_DEV has no backing file ($backing_file) -- the test hatch takes a loop over a regular file only"
    fi
    if [[ ! -f "$LOOP_FILE" ]]; then
        refuse "$LOOP_DEV is backed by $LOOP_FILE, not a regular file -- the test hatch takes a loop over a regular file only"
    fi
}

# DAS_RECOVERY_VM_TEST_LOOPS, checked whole, into LOOP_OF (label -> the loop as
# written) -- all of it whichever drive is asked for, so that one file named
# for two drives is refused by a session of either (bd ofv7). Two loops lead to
# one file when they are one device, or their files are one (-ef: another name
# of it too).
read_test_loops() {
    local var=DAS_RECOVERY_VM_TEST_LOOPS entries=() entry label loop other
    local -A dev_of=() file_of=()
    declare -gA LOOP_OF=()
    read -rd '' -a entries <<<"$TEST_LOOPS" || :
    for entry in "${entries[@]}"; do
        label=${entry%%=*} loop=${entry#*=}
        if [[ "$entry" != ?*=/* ]]; then
            refuse "$var: '$entry' is not <label>=<loop device>"
        fi
        if [[ "${T_ROLE[$label]:-}" != mirror ]]; then
            refuse "$var: '$label' is no role = \"mirror\" target's full label (mirror targets: $(mirror_labels))"
        fi
        if [[ -n "${LOOP_OF[$label]:-}" ]]; then
            refuse "$var names $label twice"
        fi
        check_test_loop "$var: $label" "$loop"
        for other in "${!LOOP_OF[@]}"; do
            if [[ "$LOOP_DEV" == "${dev_of[$other]}" || "$LOOP_FILE" -ef "${file_of[$other]}" ]]; then
                refuse "$var: $other and $label are both $LOOP_FILE ($LOOP_DEV, ${dev_of[$other]}) -- one file is never lent to two drives"
            fi
        done
        LOOP_OF[$label]=$loop dev_of[$label]=$LOOP_DEV file_of[$label]=$LOOP_FILE
    done
}

# The loop the test hatch lends for LABEL, into TEST_LOOP_NOW and the variable
# that named it into TEST_LOOP_VAR. Refuses when it names none.
pick_test_loop() {
    if [[ -n "$TEST_LOOP" && -n "${DAS_RECOVERY_VM_TEST_LOOPS+set}" ]]; then
        refuse "DAS_RECOVERY_VM_TEST_LOOP and DAS_RECOVERY_VM_TEST_LOOPS are both set -- give one"
    fi
    TEST_LOOP_VAR=DAS_RECOVERY_VM_TEST_LOOP TEST_LOOP_NOW=$TEST_LOOP
    if [[ -z "$TEST_LOOP" ]]; then
        TEST_LOOP_VAR=DAS_RECOVERY_VM_TEST_LOOPS
    fi
    if [[ "$LABEL_EXPLICIT" != true ]]; then
        refuse "$TEST_LOOP_VAR needs the target's full label, not a shorthand"
    fi
    if [[ -z "$TEST_LOOP" ]]; then
        read_test_loops
        TEST_LOOP_NOW=${LOOP_OF[$LABEL]:-}
        if [[ -z "$TEST_LOOP_NOW" ]]; then
            refuse "DAS_RECOVERY_VM_TEST_LOOPS names no loop for $LABEL -- with the test hatch set, its real drive is never lent instead"
        fi
    fi
}

resolve_test_loop() {
    pick_test_loop
    check_test_loop "$TEST_LOOP_VAR" "$TEST_LOOP_NOW"
    DISK=$TEST_LOOP_NOW
    DISK_DEV=$LOOP_DEV
    warn "TEST HATCH ($TEST_LOOP_VAR): lending $DISK instead of $LABEL's drive"
}

# Sets DISK (the by-id path) and DISK_DEV, after checking the disk is the
# one config names: by its serial, read back from the disk itself.
resolve_disk() {
    local serials=() matches=() out type serial
    if [[ "$TEST_HATCH" == true ]]; then
        resolve_test_loop
        return 0
    fi
    read -ra serials <<<"${T_SERIALS[$LABEL]}"
    if ((${#serials[@]} != 1)); then
        refuse "'$LABEL' lists ${#serials[@]} drive serials (${serials[*]:-none}) in $DAS_CONFIG -- a recovery drive is one disk"
    fi
    SERIAL=${serials[0]}
    if [[ ! "$SERIAL" =~ ^[${ASCII_LETTERS}[:digit:]._-]+$ ]]; then
        refuse "the serial '$SERIAL' of '$LABEL' has characters a drive serial does not"
    fi
    require_attachable_serial "$SERIAL"
    shopt -s nullglob
    matches=("$BY_ID"/ata-*_"$SERIAL")
    shopt -u nullglob
    case ${#matches[@]} in
        0) refuse "no disk with serial $SERIAL is attached: $BY_ID/ata-*_$SERIAL matches nothing" ;;
        1) DISK=${matches[0]} ;;
        *) refuse "${#matches[@]} disks match $BY_ID/ata-*_$SERIAL (${matches[*]}) -- expected exactly one" ;;
    esac
    check_path_chars "$DISK"
    DISK_DEV="$(readlink -f -- "$DISK")" || refuse "cannot resolve $DISK"
    out="$(lsblk -dnr -o TYPE,SERIAL -- "$DISK_DEV" 2>&1)" || refuse "lsblk cannot read $DISK_DEV: $out"
    read -r type serial <<<"$out"
    if [[ "$type" != disk ]]; then
        refuse "$DISK resolves to $DISK_DEV, a '$type', not a whole disk"
    fi
    if [[ "$serial" != "$SERIAL" ]]; then
        refuse "$DISK_DEV reports serial '${serial:-none}', not $SERIAL -- the by-id link does not lead to $LABEL's drive"
    fi
    check_filesystem_identity
}

# Partition 2 must carry the filesystem config mounts this target by: a
# serial can be copied into the wrong entry by hand, a filesystem UUID read
# off the disk cannot. The boot record was held to the same mount_uuid
# (check_boot_record), so it is then a record of this disk.
check_filesystem_identity() {
    local want=${T_UUIDS[$LABEL]} part part_dev got
    if [[ -z "$want" ]]; then
        refuse "'$LABEL' has no mount_uuid in $DAS_CONFIG, so the filesystem on its drive cannot be checked -- add it (sudo btrdasd setup --check prints the line to add)"
    fi
    part="$(partition_path "$DISK" 2)"
    part_dev="$(readlink -f -- "$part")" || refuse "cannot resolve $part"
    got="$(lsblk -nr -o UUID -- "$part_dev" 2>&1)" || refuse "lsblk cannot read $part_dev: $got"
    if [[ "$got" != "$want" ]]; then
        refuse "partition 2 of $DISK ($part_dev) carries filesystem ${got:-none}, not $want, the mount_uuid of '$LABEL' -- this is not $LABEL's drive"
    fi
}

# ---------------------------------------------------------------------------
# Preflight
# ---------------------------------------------------------------------------
# The target units that are not inactive or failed, "unit is state" joined by
# ", " (empty: none). 1, with systemctl's text on stdout, when its answer does
# not have one line per unit.
busy_units() {
    local out states=() i busy=""
    # is-active exits non-zero whenever a unit is not active; the answer is
    # in its output, one line per unit, which is read strictly instead.
    out="$(systemctl is-active "${TARGET_UNITS[@]}" 2>&1)" || :
    mapfile -t states <<<"$out"
    if ((${#states[@]} != ${#TARGET_UNITS[@]})); then
        printf '%s\n' "$out"
        return 1
    fi
    for i in "${!TARGET_UNITS[@]}"; do
        case "${states[$i]}" in
            inactive | failed) ;;
            *) busy+="${busy:+, }${TARGET_UNITS[$i]} (${states[$i]})" ;;
        esac
    done
    printf '%s\n' "$busy"
}

# --wait-lock: wait for the target units to be inactive and the maintenance
# lock to be free, up to WAIT_LOCK_MIN minutes, looking every POLL_SECS.
# Only looks: the lock is taken by take_lock, non-blocking, as always, so a
# job that slips in between is still refused there, never raced.
wait_for_lock() {
    local deadline busy holder
    [[ -n "$WAIT_LOCK_MIN" ]] || return 0
    deadline=$((SECONDS + WAIT_LOCK_MIN * MINUTE_SECS))
    while :; do
        busy="$(busy_units)" || refuse "cannot tell whether ${TARGET_UNITS[*]} are running (systemctl said: $busy)"
        if [[ -z "$busy" ]]; then
            # A lock file that does not exist yet is free: take_lock creates it.
            if [[ ! -e "$MAINTENANCE_LOCK" ]] || (flock -n 9) 9<"$MAINTENANCE_LOCK"; then
                return 0
            fi
            holder="$(head -n 1 -- "$MAINTENANCE_LOCK" 2>/dev/null)" || holder=""
            name_lock_holder "$holder"
            busy="the DAS maintenance lock (held by: $LOCK_HOLDER)"
        fi
        if ((SECONDS >= deadline)); then
            refuse "waited $WAIT_LOCK_MIN min for $busy -- nothing held; try again, or let it finish"
        fi
        log "waiting for $busy"
        sleep "$POLL_SECS"
    done
}

check_units() {
    local busy
    busy="$(busy_units)" || refuse "cannot tell whether ${TARGET_UNITS[*]} are running (systemctl said: $busy)"
    if [[ -n "$busy" ]]; then
        refuse "$busy -- wait until it has finished"
    fi
}

# The first look, before any lock: lists what is mounted and refuses only
# when lsblk cannot say (nothing unread passes for "unmounted"). A mount is no
# refusal here: clear_host_mounts, under the lock, clears it by the stop
# policy (bd DAS-Backup-Manager-eg4j.19).
check_not_mounted() {
    HOST_MOUNT_LIST="$(mounted_partitions "$DISK_DEV")" || refuse "cannot list the mounts of $DISK_DEV"
    if [[ -n "$HOST_MOUNT_LIST" ]]; then
        log "$DISK_DEV is mounted on this host: $HOST_MOUNT_LIST -- cleared by the stop policy once this run holds the lock; a writer refuses"
    fi
}

# Every mount another program made of the drive's partitions (udisks, a
# `.mount` unit, a hand mount), cleared by the operator's stop policy through
# `btrdasd recovery-os clear-drive` -- the one implementation, never a second
# one here: idle, it is unmounted; readers get SIGTERM, then SIGKILL; a writer
# or a protected process refuses. UNDER THE HELD LOCK, before the holder
# claims the disk (a mounted partition makes the claim fail). What it says is
# logged line by line and kept for the history (host_mounts). A dry run only
# looks (--report-only) and never continues beside a mount.
clear_host_mounts() {
    local mounted out status body line detail="" flags=() now
    mounted="$(mounted_partitions "$DISK_DEV")" || refuse "cannot list the mounts of $DISK_DEV"
    [[ -n "$mounted" ]] || return 0
    [[ "$DRY_RUN" != true ]] || flags+=(--report-only)
    log "DRIVE MOUNTED ON HOST"
    log "    $mounted"
    # The answer and its status in one capture, the status travelling inside it
    # (a capture without the status line is a failure, never a pass).
    out="$(DAS_MAINTENANCE_LOCK_FD=$LOCK_FD "$BTRDASD_BIN" recovery-os clear-drive --label "$LABEL" "${flags[@]}" 2>&1 && printf '\nstatus=0' || printf '\nstatus=%s' "$?")"
    if [[ "$out" != *$'\n'status=* ]]; then
        refuse "cannot clear the drive's host mounts: btrdasd recovery-os clear-drive gave no answer"
    fi
    status=${out##*$'\n'status=}
    body=${out%$'\n'status=*}
    # The answer is the LAST line it printed, and it must be a status line:
    # a text from outside (a file name on the drive) never stands in for it
    # (bd 3gzs.14). Anything else is no answer.
    local trimmed=${body%"${body##*[![:space:]]}"} final
    final=${trimmed##*$'\n'}
    if [[ "$final" =~ ^CLEAR\ DRIVE:\ [[:upper:]-]+\ +\((.*)\)$ ]]; then
        detail=${BASH_REMATCH[1]}
    else
        refuse "cannot clear the drive's host mounts: the last line btrdasd recovery-os clear-drive printed is not a CLEAR DRIVE: status ($(printable "$final"))"
    fi
    while IFS= read -r line; do
        [[ -n "$line" ]] || continue
        line="$(printable "$line")"
        HOST_MOUNT_LINES+=("$line")
        log "    $line"
    done <<<"$body"
    case "$status" in
        0)
            if [[ "$DRY_RUN" == true ]]; then
                refuse "dry run: the drive is mounted on this host, and a real run clears it ($detail) -- nothing was stopped or unmounted"
            fi
            now="$(mounted_partitions "$DISK_DEV")" || refuse "cannot list the mounts of $DISK_DEV after clearing them"
            if [[ -n "$now" ]]; then
                refuse "$DISK_DEV is still mounted after clearing: $now"
            fi
            log "drive clear -- continuing"
            ;;
        3) refuse "drive in use on this host -- ${detail:-no detail}" ;;
        *) refuse "cannot clear the drive's host mounts: ${detail:-clear-drive exited $status}" ;;
    esac
}

# A managed-save image is the memory of a recovery OS that was RUNNING when
# it was saved (virsh managedsave, virt-manager's Save, libvirt-guests at a
# host shutdown); the domain then reads "shut off", and a start resumes that
# OS where it stopped instead of booting it -- and a domain started paused
# would then not be one that never ran. Refused, with what it is; this
# script never discards it: that is the operator's decision. So is a domain
# whose image cannot be told (dominfo says "unknown", or nothing).
check_no_managed_save() {
    local out line saved=""
    out="$(virsh_ dominfo "$DOMAIN" 2>&1)" || refuse "cannot read $DOMAIN's information (whether it has a managed-save image): $out"
    while IFS= read -r line; do
        if [[ "$line" =~ ^Managed\ save:[[:space:]]+([^[:space:]].*)$ ]]; then
            saved=${BASH_REMATCH[1]}
        fi
    done <<<"$out"
    case "$saved" in
        no) return 0 ;;
        yes) refuse "$DOMAIN has a managed-save image: the saved memory of a recovery OS that was RUNNING when it was saved (virsh managedsave, virt-manager's Save, or libvirt-guests at a host shutdown). A start would resume that OS where it stopped -- its disk included, against a partition 2 this host may have written since -- instead of booting it afresh. This script never discards it: the decision is yours. To throw that state away (whatever that OS had not written to its disk is lost): virsh --connect $LIBVIRT_URI managedsave-remove $DOMAIN -- then run the session again" ;;
        *) refuse "cannot tell whether $DOMAIN has a managed-save image (virsh dominfo says '$(printable "${saved:-nothing of it}")') -- a session never starts a domain that may resume a saved OS" ;;
    esac
}

check_domain_idle() {
    local state xml sources
    state="$(virsh_ domstate "$DOMAIN" 2>&1)" || refuse "cannot read the state of $DOMAIN: $state -- is it defined? $SELF define"
    if [[ "$state" != "shut off" ]]; then
        refuse "$DOMAIN is $state -- it must be shut off"
    fi
    check_no_managed_save
    xml="$(virsh_ dumpxml --inactive "$DOMAIN" 2>&1)" || refuse "cannot read $DOMAIN's definition: $xml"
    sources="$(disk_sources "$xml")"
    if [[ -n "$sources" ]]; then
        refuse "$DOMAIN already has a disk attached (${sources//$'\n'/, }) -- a session was not ended: $SELF session-end <label>"
    fi
}

check_no_live_holder() {
    local f
    shopt -s nullglob
    for f in "$STATE_DIR"/*.holder; do
        # In a two-drive run the other drive's holder is the run's own.
        if [[ -n "${DAS_RECOVERY_VM_LOCK_FD:-}" && "$f" != "$HOLDER_FILE" ]]; then
            continue
        fi
        if ! read_record "$f"; then
            refuse "unreadable holder record $f -- check '$SELF status', then remove it"
        fi
        if holder_alive "$REC_PID" "$REC_DEV"; then
            refuse "a previous session's disk holder is still running (pid $REC_PID, holding $REC_DEV) -- finish it: $SELF session-end $(basename -- "$f" .holder)"
        fi
        warn "removing the stale record $f (pid $REC_PID no longer holds $REC_DEV)"
        rm -f -- "${f:?}"
    done
    shopt -u nullglob
}

# ---------------------------------------------------------------------------
# The boot record (bd DAS-Backup-Manager-1yg)
# ---------------------------------------------------------------------------
age_text() {
    local s=$1
    if ((s < 0)); then
        printf 'in the future'
    elif ((s >= 86400)); then
        printf '%dd %dh ago' $((s / 86400)) $((s % 86400 / 3600))
    else
        printf '%dh %02dm ago' $((s / 3600)) $((s % 3600 / 60))
    fi
}

# A time as the operator reads it: the host's local time and its zone.
local_time() {
    date -d "@$1" '+%Y-%m-%d %H:%M %Z'
}

# This label's last session time from SESSIONS_FILE into LAST_SESSION (empty
# when none is recorded). 1, with SESSIONS_FAILURE set, when that cannot be
# told: not a regular file, unreadable, or no time on this label's line.
last_session_time() {
    local lines label t
    LAST_SESSION=""
    SESSIONS_FAILURE=""
    if [[ ! -e "$SESSIONS_FILE" && ! -L "$SESSIONS_FILE" ]]; then
        return 0
    fi
    if [[ -L "$SESSIONS_FILE" || ! -f "$SESSIONS_FILE" ]]; then
        SESSIONS_FAILURE="$SESSIONS_FILE is not a regular file"
        return 1
    fi
    if ! lines="$(cat -- "$SESSIONS_FILE" 2>&1)"; then
        SESSIONS_FAILURE="cannot read $SESSIONS_FILE: $lines"
        return 1
    fi
    # Never empty when this script wrote it: an empty one was cut short.
    if [[ -z "$lines" ]]; then
        SESSIONS_FAILURE="$SESSIONS_FILE is empty"
        return 1
    fi
    local n=0 line
    while IFS= read -r line; do
        n=$((n + 1))
        if [[ ! "$line" =~ ^([^[:space:]]+)\ ([123456789][[:digit:]]{0,17})$ ]]; then
            SESSIONS_FAILURE="line $n of $SESSIONS_FILE is not '<label> <seconds>': '$line'"
            return 1
        fi
        label=${BASH_REMATCH[1]}
        t=${BASH_REMATCH[2]}
        if [[ "$label" == "$LABEL" ]]; then
            LAST_SESSION=$t
        fi
    done <<<"$lines"
}

is_target_label() {
    local l
    for l in "${TARGET_LABELS[@]}"; do
        [[ "$l" != "$1" ]] || return 0
    done
    return 1
}

# Record $1 (seconds since the epoch) as this label's session time: one line
# per label, the file replaced whole, readable by all and written by its
# owner (root) only. Only well-formed lines go back, and none silently:
# another target's line whose time cannot be read is written back at $1, so
# that drive's next session waits for a new record too; any other bad line
# is dropped. 1, with SESSIONS_FAILURE set, when it cannot be written.
#
# Two sessions may run at once and share the file, so its read and its
# replacement are one step under a lock (bd DAS-Backup-Manager-uk3v.12), on a
# file beside it: the times' own file is another one after each rename. The
# lock is opened in a subshell only, so no holder, domain or job this shell
# starts can carry it off, and a signal's cleanup, which records the
# session's end, waits for that subshell and never meets a lock of its own.
# Interrupts are ignored in there: the wait is bounded, the write short. The
# status travels in the capture: without it the write did not happen.
record_session_time() {
    local out lock="$SESSIONS_FILE.lock"
    out="$(
        trap '' INT TERM HUP
        SESSIONS_FAILURE=""
        if ! { exec 9<>"$lock"; } 2>/dev/null; then
            SESSIONS_FAILURE="cannot open $lock"
        elif ! chmod 600 -- "$lock"; then
            # Root's alone: a lock file anyone can open is one anyone can hold.
            SESSIONS_FAILURE="cannot make $lock root's alone (0600)"
        elif ! flock -w "$SESSIONS_LOCK_SECS" 9; then
            SESSIONS_FAILURE="cannot lock $lock within ${SESSIONS_LOCK_SECS}s: another session has it"
        elif replace_session_time "$1"; then
            printf 'status=0'
            exit 0
        fi
        printf '%s\nstatus=1' "$SESSIONS_FAILURE"
    )" || :
    SESSIONS_FAILURE=""
    [[ "$out" != status=0 ]] || return 0
    SESSIONS_FAILURE=${out%$'\nstatus=1'}
    [[ -n "$SESSIONS_FAILURE" ]] || SESSIONS_FAILURE="the update of $SESSIONS_FILE did not run"
    return 1
}

# record_session_time's read and replace, under its lock.
replace_session_time() {
    local lines="" line label tmp out="" n=0
    SESSIONS_FAILURE=""
    if [[ -L "$SESSIONS_FILE" ]] || [[ -e "$SESSIONS_FILE" && ! -f "$SESSIONS_FILE" ]]; then
        SESSIONS_FAILURE="$SESSIONS_FILE is not a regular file"
        return 1
    fi
    if [[ -e "$SESSIONS_FILE" ]] && ! lines="$(cat -- "$SESSIONS_FILE" 2>&1)"; then
        SESSIONS_FAILURE="cannot read $SESSIONS_FILE: $lines"
        return 1
    fi
    if [[ -n "$lines" ]]; then
        while IFS= read -r line; do
            n=$((n + 1))
            label=${line%%[[:space:]]*}
            if [[ "$line" =~ ^([^[:space:]]+)\ ([123456789][[:digit:]]{0,17})$ ]]; then
                [[ "${BASH_REMATCH[1]}" == "$LABEL" ]] || out+="$line"$'\n'
            elif [[ "$label" == "$LABEL" ]]; then
                : # this drive's own line: replaced below
            elif [[ -n "$label" ]] && is_target_label "$label"; then
                out+="$label $1"$'\n'
                warn "rewrote line $n of $SESSIONS_FILE ('$line') as '$label $1': its time could not be read, so that drive's next session waits for a new boot record"
            else
                warn "dropped line $n of $SESSIONS_FILE ('$line'): not '<label> <seconds>' for any target"
            fi
        done <<<"$lines"
    fi
    out+="$LABEL $1"$'\n'
    tmp="$SESSIONS_FILE.new.$$"
    if ! printf '%s' "$out" >"$tmp"; then
        rm -f -- "${tmp:?}"
        SESSIONS_FAILURE="cannot write $tmp"
        return 1
    fi
    # On disk before it replaces the old one, and the rename on disk too: the
    # start of a session must survive the host crashing during it.
    if ! chmod 0644 -- "$tmp" || ! sync -- "$tmp" || ! mv -f -- "$tmp" "$SESSIONS_FILE"; then
        rm -f -- "${tmp:?}"
        SESSIONS_FAILURE="cannot put $tmp in place as $SESSIONS_FILE"
        return 1
    fi
    if ! sync -- "$(dirname -- "$SESSIONS_FILE")"; then
        SESSIONS_FAILURE="cannot flush the directory of $SESSIONS_FILE"
        return 1
    fi
}

# Which boot record, and where the session times beside it are kept. The test
# hatch and DAS_RECOVERY_OS_STATE come together or not at all: the record is
# what keeps a real drive's backups safe from its own OS, and a session on the
# hatch's loop file must never read, or write the session times of, the real
# drive its label names.
resolve_os_state() {
    if [[ -n "${DAS_RECOVERY_OS_STATE:-}" && "$TEST_HATCH" != true ]]; then
        refuse "DAS_RECOVERY_OS_STATE is set: it points the boot-record check at another file, and is honoured only with the test hatch (DAS_RECOVERY_VM_TEST_LOOP or _LOOPS), which lends a loop file -- the record is what keeps a real drive's backups safe from its own OS"
    fi
    if [[ "$TEST_HATCH" == true && -z "${DAS_RECOVERY_OS_STATE:-}" ]]; then
        refuse "the test hatch needs DAS_RECOVERY_OS_STATE: a session on a loop file must not read, or write the session times of, the record of the real drive its label names"
    fi
    if [[ -n "${DAS_RECOVERY_OS_STATE:-}" ]]; then
        OS_STATE_FILE=$DAS_RECOVERY_OS_STATE
        warn "TEST: the boot record is read from $OS_STATE_FILE (DAS_RECOVERY_OS_STATE)"
    fi
    SESSIONS_FILE="$(dirname -- "$OS_STATE_FILE")/recovery-os-vm-sessions"
    HISTORY_FILE="$(dirname -- "$OS_STATE_FILE")/recovery-os-vm-history.jsonl"
    GUARD_KEEP_DIR="$(dirname -- "$OS_STATE_FILE")/recovery-os-vm-guard"
}

# The record's reasons, each once, those that differ only by the paths they
# say they go "via" joined into one line per head: "<head> via <path>, <path>".
# Everything they say stays in the record.
group_reasons() {
    local r head paths rorder=() i seen
    local -a parts
    local -A via=()
    local -A plain=()
    for r in "$@"; do
        if [[ "$r" =~ ^(.+)\ via\ (.+)$ ]]; then
            head=${BASH_REMATCH[1]}
            paths=${BASH_REMATCH[2]}
            if [[ -z "${via[$head]+set}" ]]; then
                via[$head]=$paths
                rorder+=("via:$head")
            else
                seen=", ${via[$head]}, "
                IFS=',' read -r -a parts <<<"$paths"
                for i in "${parts[@]}"; do
                    i=${i# }
                    [[ "$seen" == *", $i, "* ]] || { via[$head]+=", $i"; seen+="$i, "; }
                done
            fi
        elif [[ -z "${plain[$r]+set}" ]]; then
            plain[$r]=1
            rorder+=("plain:$r")
        fi
    done
    for r in "${rorder[@]}"; do
        case "$r" in
            via:*) log "              ${r#via:} via ${via[${r#via:}]}" ;;
            plain:*) log "              ${r#plain:}" ;;
        esac
    done
}

# The guest agent's reading in words ("read <installed> <enabled>").
agent_words() { # agent_words <reading> <why>
    local reading=$1 why=$2
    case "$reading" in
        "read true true") printf 'installed, starts at boot%s' "${why:+ ($why)}" ;;
        "read true false") printf 'installed, not enabled at boot%s' "${why:+ ($why)}" ;;
        "read false"*) printf 'not installed%s' "${why:+ ($why)}" ;;
        "") printf 'not recorded' ;;
        *) printf '%s%s' "$reading" "${why:+ ($why)}" ;;
    esac
}

# Read this drive's boot record and go on only when it does not say btrbk
# will run when its OS boots -- before anything is taken. "may" goes on: the
# session guard is what keeps btrbk from running, and what the record names
# is masked by it. The record's own facts are shown whatever they say.
check_boot_record() {
    local file out rc=0 key value schemas=0 schema="" schematype="" entry="" checked="" checkedtype="" error=""
    local verdict="" units_state="" when now age p problems=() hints=() reasons=() units=() runners=() hint=""
    local fs="" fstype="" want
    # Every backup run with the drive attached records it again, the GUI's and
    # `btrdasd backup run` as well as the nightly one; `recovery-os record`
    # does it without a backup (bd DAS-Backup-Manager-58c8).
    local now_cmd="sudo btrdasd recovery-os record $LABEL"
    local again="let the next backup run, with this drive attached, record it again, or record it now, without a backup: $now_cmd"
    resolve_os_state
    file=$OS_STATE_FILE
    if [[ ! -e "$file" ]]; then
        refuse "no boot record: $file does not exist. A backup run writes it when it checks the recovery OSes -- let one run with this drive attached, or record it now, without a backup ($now_cmd), then start again"
    fi
    # stderr first: a file that cannot be opened fails the < redirection.
    out="$(jq -r --arg label "$LABEL" "$BOOT_RECORD_JQ" 2>&1 <"$file")" || rc=$?
    if ((rc != 0)); then
        refuse "the boot record $file cannot be read: ${out:-jq exit $rc}"
    fi
    while IFS=$'\t' read -r key value; do
        case "$key" in
            schema)
                schemas=$((schemas + 1))
                schema=$value
                ;;
            schematype) schematype=$value ;;
            entry) entry=$value ;;
            checked) checked=$value ;;
            checkedtype) checkedtype=$value ;;
            fs) fs=$value ;;
            fstype) fstype=$value ;;
            error) error=$value ;;
            verdict) verdict=$value ;;
            reason) reasons+=("$value") ;;
            runner) runners+=("$value") ;;
            units) units_state=$value ;;
            unit) units+=("$value") ;;
            agent) REC_AGENT=$value ;;
            agentwhy) REC_AGENT_WHY=$value ;;
        esac
    done <<<"$out"
    if ((schemas != 1)); then
        refuse "the boot record $file is not one JSON document ($schemas found)"
    fi
    # One document (above); a key named twice in it (a hand-edited or damaged file): plain jq keeps the
    # last, so a drive's 'will' could read as a later 'no'. --stream sees every
    # leaf, the repeated ones too; a path seen twice is refused, never
    # overridable (bd DAS-Backup-Manager-pc0).
    local dup="" drc=0
    dup="$(jq -nr --stream '[inputs | select(length == 2) | .[0]] | group_by(.) | map(select(length > 1)) | .[0][0] // empty | map(tostring) | join(".")' 2>&1 <"$file")" || drc=$?
    if ((drc != 0)); then
        refuse "the boot record $file cannot be read: ${dup:-jq exit $drc}"
    fi
    if [[ -n "$dup" ]]; then
        refuse "the boot record $file names a key twice ($dup): jq would keep the last one, so what it says about '$LABEL' cannot be trusted -- $again"
    fi
    if [[ "$schematype" != number ]]; then
        refuse "the boot record $file is not one this script can read: its schema_version is not a number ('$schema', a $schematype)"
    fi
    if [[ " $OS_STATE_SCHEMAS " != *" $schema "* ]]; then
        refuse "the boot record $file is schema $schema -- this script reads schemas ${OS_STATE_SCHEMAS// / and } only (an older record has no btrbk-at-boot verdict); the next backup run writes it again"
    fi
    if [[ "$entry" != present ]]; then
        refuse "the boot record $file has no entry for '$LABEL' -- a backup run writes one when it checks this drive; let one run with it attached, or record it now, without a backup: $now_cmd"
    fi
    # A JSON number of whole seconds above 0: a string -- "015260430204" --
    # would reach bash arithmetic as octal, and 0 is no time at all.
    if [[ "$checkedtype" != number || ! "$checked" =~ ^[123456789][[:digit:]]{0,17}$ ]]; then
        refuse "the boot record for '$LABEL' has no check time ('$checked', a $checkedtype) -- a whole number of seconds above 0 is needed"
    fi
    when="$(local_time "$checked" 2>&1)" ||
        refuse "the boot record for '$LABEL' has a check time this host cannot read as a date ($checked: $when) -- not a time in seconds"
    now=$(date +%s)
    age=$((now - checked))
    # Minutes ahead is a clock out of step (below, and overridable); more than
    # a day ahead is a record that is wrong -- a time in milliseconds, say.
    if ((checked > now + 86400)); then
        refuse "the boot record for '$LABEL' is dated more than a day in the future ($when) -- not a clock out of step but a wrong record (a time in milliseconds?)"
    fi
    if [[ -n "$error" ]]; then
        refuse "the boot record for '$LABEL' (checked $when, $(age_text "$age")) has no inspected OS ($error)"
    fi
    if [[ "$verdict" != no && "$verdict" != will && "$verdict" != may ]]; then
        refuse "the boot record for '$LABEL' (checked $when, $(age_text "$age")) has no btrbk-at-boot verdict ('$verdict')"
    fi
    # The record must be of the filesystem config mounts this drive by (bd
    # DAS-Backup-Manager-df0): a label pointed at another drive, or a
    # filesystem made again, must never inherit the old one's verdict. Never
    # overridable. Partition 2 is held to config's mount_uuid when the disk
    # is resolved (check_filesystem_identity), so a record that passes here is
    # of the disk that is lent -- the test hatch's loop file excepted.
    want=${T_UUIDS[$LABEL]}
    if [[ -z "$want" ]]; then
        refuse "'$LABEL' has no mount_uuid in $DAS_CONFIG, so neither its drive nor its boot record can be tied to a filesystem -- add it (sudo btrdasd setup --check prints the line to add)"
    fi
    if [[ "$fstype" != string || -z "$fs" || "$fs" == unknown ]]; then
        refuse "the boot record for '$LABEL' (checked $when, $(age_text "$age")) does not name the filesystem it was read from (a btrdasd older than this script wrote it, or the filesystem could not be told) -- a record not tied to the drive's filesystem is never trusted, whatever the options: $again"
    fi
    if [[ "$fs" != "$want" ]]; then
        refuse "the boot record for '$LABEL' (checked $when, $(age_text "$age")) was read from filesystem $(printable "$fs"), not $want, the mount_uuid of '$LABEL' in $DAS_CONFIG -- the label names another drive now, or its filesystem was made again since; never overridable: $again"
    fi
    row "boot record" "checked $when ($(age_text "$age")), schema $schema, from $file"
    row "  filesystem" "$fs (the mount_uuid of $LABEL)"
    if [[ "$units_state" == listed ]]; then
        # Names inline only while they fit a glance; the whole list is in the record.
        if ((${#units[@]} <= 8)); then
            p="${units[*]}"
            row "  units" "${p// /, } (${#units[@]})"
        else
            row "  units" "${#units[@]} enabled (full list: $file)"
        fi
    else
        row "  units" "$units_state"
    fi
    case "$verdict" in
        no) row "  btrbk" "will not run at boot" ;;
        may) row "  btrbk" "may run at boot -- the session guard is what keeps it from running" ;;
        will) row "  btrbk" "will run at boot -- the session guard stops it now" ;;
        *) row "  btrbk" "$verdict" ;;
    esac
    group_reasons "${reasons[@]}"
    row "  guest agent" "$(agent_words "$REC_AGENT" "$REC_AGENT_WHY")"
    VERDICT=$verdict
    REC_REASONS=("${reasons[@]}")
    REC_RUNNERS=("${runners[@]}")
    REC_UNITS=()
    if [[ "$units_state" == listed ]]; then
        REC_UNITS=("${units[@]}")
    fi

    # Unattended (decisions 1 and 3): only through an agent the record says
    # runs at boot, and never on "will" -- that is for an operator at the
    # console. Neither is for --accept-boot-record-risk to let through.
    if [[ "$UNATTENDED" == true ]]; then
        if [[ "$verdict" == will ]]; then
            refuse "the boot record says btrbk will run when this OS boots: a \"will\" drive is updated attended only, never --unattended (its operator disables that in the session) -- whatever the options"
        fi
        if [[ "$REC_AGENT" != "read true true" ]]; then
            refuse "an unattended session needs the recovery OS's QEMU guest agent installed and started at boot, and its boot record says: ${REC_AGENT:-nothing}${REC_AGENT_WHY:+ ($REC_AGENT_WHY)} -- run one attended session and install it there (pacman -S qemu-guest-agent), then let a backup run record the drive again"
        fi
    fi
    # Attended, a "will" drive goes on (decision 3 of bd 8249, 2026-10-04):
    # the guard masks what the record names and binds a refusing btrbk, and
    # the operator at the console disables it for good. Said before the boot
    # and again once the guard confirms. A "will" whose guard does not
    # confirm is shut down (exit 6), as a "may" is.
    # (--unattended on "will" was refused above.)
    if [[ "$verdict" == will ]]; then
        WILL_BANNER=true
        warn "$WILL_BANNER_TEXT"
    fi
    if ((checked > now + 300)); then
        problems+=("the record is dated in the future ($when): the clock of the run that wrote it, or this one, is wrong")
        hints+=("$again")
    elif ((age > MAX_RECORD_AGE_DAYS * 86400)); then
        problems+=("the record is $(age_text "$age" | sed 's/ ago$//') old, older than $MAX_RECORD_AGE_DAYS days: it no longer describes the drive")
        hints+=("$again")
    fi
    if ! last_session_time; then
        problems+=("cannot tell when this drive's last VM session ended ($SESSIONS_FAILURE)")
        hints+=("remove the bad line, or the whole file, at $SESSIONS_FILE, then run a backup with the drive attached")
    elif [[ -n "$LAST_SESSION" ]] && ((checked <= LAST_SESSION)); then
        problems+=("the record was made before this drive's last VM session ended ($(local_time "$LAST_SESSION")): the OS may have changed in it")
        hints+=("$again")
    fi
    if ((${#problems[@]} == 0)); then
        return 0
    fi
    if [[ "$ACCEPT_BOOT_RISK" == true ]]; then
        for p in "${problems[@]}"; do
            warn "OVERRIDDEN (--accept-boot-record-risk): $p"
            BOOT_OVERRIDES+=("$p")
        done
        return 0
    fi
    # Each piece of advice once, in the order the problems were found.
    for p in "${hints[@]}"; do
        [[ "; $hint; " == *"; $p; "* ]] || hint+="${hint:+; }$p"
    done
    refuse "$(
        IFS=';'
        printf '%s' "${problems[*]}" | sed 's/;/; /g'
    ) (the record was checked $when, $(age_text "$age")) -- $hint"
}

# ---------------------------------------------------------------------------
# The session guard (bd DAS-Backup-Manager-0zm)
# ---------------------------------------------------------------------------

# A string from the recovery OS (a record, or its report) as it may be shown:
# printable characters only, and not without end.
printable() {
    local s=${1//[^[:print:]]/?}
    printf '%s' "${s:0:300}"
}

# Words joined as a list is read: "a, b and c".
join_and() {
    local out="" i
    for ((i = 1; i <= $#; i++)); do
        if ((i == 1)); then
            out=${!i}
        elif ((i == $#)); then
            out+=" and ${!i}"
        else
            out+=", ${!i}"
        fi
    done
    printf '%s' "$out"
}

# 1 boot, 2 boots: $1 the count, $2 the word.
count_of() {
    if (($1 == 1)); then printf '1 %s' "$2"; else printf '%s %ss' "$1" "$2"; fi
}

# Whether $1 is a name this script puts into a credential: the ASCII
# characters unit names are made of -- no ":", which systemd refuses in a
# credential's name -- a unit that can run something, never one of the
# guard's own, and no template (name@.service): `systemctl show` refuses a
# template's name, so the report could never vouch for one; an instance is
# named in full.
guard_maskable() {
    [[ ${#1} -le 200 && "$1" =~ $UNIT_NAME_RE && "$1" != das-vm-guard* && ! "$1" =~ @\.[${ASCII_LOWER}]+$ ]]
}

# $1 a name the boot record gives ($2 says where): into MASKS once, or, when
# it cannot be masked, said and kept in UNMASKABLE.
guard_candidate() {
    local m shown
    if ! guard_maskable "$1"; then
        shown="'$(printable "$1")'"
        warn "session guard: not masked: $shown ($2): only a service, timer, socket or path unit of a plain ASCII name -- no ':', no template -- is ever masked, and never the guard's own"
        for m in "${UNMASKABLE[@]}"; do
            [[ "$m" != "$shown" ]] || return 0
        done
        UNMASKABLE+=("$shown")
        return 0
    fi
    for m in "${MASKS[@]}"; do
        [[ "$m" != "$1" ]] || return 0
    done
    MASKS+=("$1")
}

# What the guard masks: btrbk's units and the cron daemons always; every
# cron daemon the record lists among the enabled units; every runner it found
# (the unit, or the cron daemon running a cron file); and the unit each
# reason begins with ("unit may run btrbk: ...", "timer starts unit, which
# ..."). The defaults first, the rest in order, at most GUARD_MAX_MASKS; a
# name past that, or one that cannot be masked, is in UNMASKABLE. Each mask is
# two strings: an empty unit, and a drop-in sorting last whose condition can
# never hold (a drop-in of the OS's own can make the empty unit whole again,
# but not undo a condition applied after it). Then the strings that carry it
# all, and the lines its report must be.
build_guard() {
    local u r w extra=() sorted=() over=() unit_b64 report_b64 dropin_b64 stub_b64 never_b64 list digest
    MASKS=("${GUARD_DEFAULT_MASKS[@]}")
    UNMASKABLE=()
    for u in "${REC_UNITS[@]}"; do
        [[ "$u" != *cron* ]] || guard_candidate "$u" "a cron daemon the boot record lists as enabled"
    done
    for r in "${REC_RUNNERS[@]}"; do
        [[ -z "$r" ]] || guard_candidate "$r" "the boot record found it running btrbk"
    done
    for r in "${REC_REASONS[@]}"; do
        [[ "$r" =~ $REASON_UNITS_RE ]] || continue
        for w in "${BASH_REMATCH[1]}" "${BASH_REMATCH[3]}"; do
            w=${w%[:,]}
            if [[ "$w" =~ \.(service|timer|socket|path)$ ]]; then
                guard_candidate "$w" "a reason in the boot record begins with it"
            fi
        done
    done
    extra=("${MASKS[@]:${#GUARD_DEFAULT_MASKS[@]}}")
    if ((${#extra[@]} > 0)); then
        mapfile -t sorted < <(printf '%s\n' "${extra[@]}" | sort)
        u=$((GUARD_MAX_MASKS - ${#GUARD_DEFAULT_MASKS[@]}))
        if ((${#sorted[@]} > u)); then
            over=("${sorted[@]:$u}")
            sorted=("${sorted[@]:0:$u}")
            warn "session guard: not masked: ${over[*]} -- the guard masks at most $GUARD_MAX_MASKS units"
            UNMASKABLE+=("${over[*]} (it masks at most $GUARD_MAX_MASKS)")
        fi
    fi
    MASKS=("${GUARD_DEFAULT_MASKS[@]}" "${sorted[@]}")
    list="$(
        IFS=,
        printf '%s' "${MASKS[*]}"
    )"
    # A heartbeat names the masks by a digest of their list: the first 16
    # hex digits of its SHA-256. Computed here and given to the reporter, so
    # the recovery OS needs no tool for it.
    digest="$(printf '%s' "$list" | sha256sum)" || refuse "cannot compute the digest of the session guard's masks"
    digest=${digest:0:16}
    [[ "$digest" =~ ^[0123456789abcdef]{16}$ ]] || refuse "cannot compute the digest of the session guard's masks"
    GUARD_EXPECT="das-vm-guard engaged ${#MASKS[@]} masks $list"
    GUARD_EXPECT_LIFTED="das-vm-guard lifted ${#MASKS[@]} masks $list"
    GUARD_EXPECT_C="das-vm-guard engaged ${#MASKS[@]} masks sha256:$digest"
    GUARD_EXPECT_LIFTED_C="das-vm-guard lifted ${#MASKS[@]} masks sha256:$digest"
    unit_b64="$(guard_unit_text | base64 -w0)" || refuse "cannot encode the session guard's unit"
    report_b64="$(guard_report_text | base64 -w0)" || refuse "cannot encode the session guard's report unit"
    dropin_b64="$(printf '[Unit]\nWants=%s %s\n' "$GUARD_UNIT" "$GUARD_REPORT_UNIT" | base64 -w0)" ||
        refuse "cannot encode the session guard's drop-in"
    stub_b64="$(guard_stub_text | base64 -w0)" || refuse "cannot encode the refusing btrbk"
    never_b64="$(printf '[Unit]\nConditionPathExists=%s\n' "$GUARD_NEVER" | base64 -w0)" ||
        refuse "cannot encode the masks' condition"
    GUARD_ENTRIES=(
        "io.systemd.credential.binary:systemd.extra-unit.$GUARD_UNIT=$unit_b64"
        "io.systemd.credential.binary:systemd.extra-unit.$GUARD_REPORT_UNIT=$report_b64"
        "io.systemd.credential.binary:systemd.unit-dropin.$GUARD_DROPIN=$dropin_b64"
        "io.systemd.credential.binary:$GUARD_STUB_CRED=$stub_b64"
    )
    for u in "${MASKS[@]}"; do
        GUARD_ENTRIES+=("io.systemd.credential:systemd.extra-unit.$u=")
        GUARD_ENTRIES+=("io.systemd.credential.binary:systemd.unit-dropin.$u~$GUARD_MASK_DROPIN=$never_b64")
    done
    row "session guard" "a refusing btrbk bound over ${#GUARD_BTRBK_PATHS[@]} paths where present ($(join_and "${GUARD_BTRBK_PATHS[@]}")); masks $(
        IFS=,
        p="${MASKS[*]}"
        printf '%s' "${p//,/, }"
    )"
}

# What the recovery OS reads at its console and above every login prompt
# while the guard holds (agetty >= 2.41 reads /run/issue.d always): the
# guide's order, condensed. No $, %, quotes or backslashes: it goes through
# systemd's command-line parsing and sh. A guard that failed halfway has no
# stop to run, so step 1 names each place it binds, exactly (an umount of
# one not mounted only says so).
guard_message_lines() {
    printf '%s\n' \
        "das-vm-guard: btrbk cannot run in this VM session (DAS recovery OS updater)." \
        "  To update, follow the first update in the disaster recovery guide. In short:" \
        "  1. lift it:    systemctl stop das-vm-guard   (if it failed: umount ${GUARD_BTRBK_PATHS[*]})" \
        "  2. keyrings:   pacman -Sy archlinux-keyring cachyos-keyring" \
        "  3. drivers:    pin both worlds into the initramfs first (the guide, step 2)" \
        "  4. upgrade:    pacman -Su" \
        "  5. check:      pacman -Qkk btrbk   must find 0 altered files" \
        "  6. re-engage:  systemctl start das-vm-guard   (lifted, pacman hooks and units not masked can run btrbk)" \
        "  7. reboot, check uname -r, then systemctl poweroff"
}

# What runs in place of btrbk while the guard holds: it refuses, and says so
# on the kernel log -- the evidence that something tried. A credential of its
# own, so no line of it passes through systemd's parsing. 2>/dev/null comes
# before > /dev/kmsg: redirections apply left to right, and a caller who
# cannot write the kernel log (not root) would otherwise see that failure
# instead of only the refusal (bd DAS-Backup-Manager-uo39).
guard_stub_text() {
    cat <<'EOF'
#!/bin/sh
# das-vm-guard (DAS recovery OS updater): btrbk cannot run in this VM session.
echo "das-vm-guard: refused: btrbk $* (pid $$, parent $PPID $(cat /proc/$PPID/comm 2>/dev/null))" 2>/dev/null > /dev/kmsg
echo "das-vm-guard: btrbk cannot run in this VM session -- lift the guard first: systemctl stop das-vm-guard" >&2
exit 1
EOF
}

# The guard: the refusing btrbk bound over each btrbk present -- after the
# root is remounted, before udev's coldplug (whose rules can run programs),
# local-fs-pre.target and sysinit.target, so before every unit with default
# dependencies. Not before: systemd's own earliest units, and anything
# ordered before systemd-remount-fs.service. A path that already leads to the
# refusing btrbk (a symlink to a bound one) is not bound twice. Lifted again by
# `systemctl stop das-vm-guard`. Skipped in the initrd, which loads extra
# units too. $$ is a literal $ to systemd; nothing in it may contain %.
guard_unit_text() {
    local p echoes="" line paths
    paths="${GUARD_BTRBK_PATHS[*]}"
    while IFS= read -r line; do
        echoes+="echo \"$line\"; "
    done < <(guard_message_lines)
    cat <<EOF
[Unit]
Description=DAS VM session guard: btrbk cannot run in this VM session
DefaultDependencies=no
ConditionPathExists=!/etc/initrd-release
After=systemd-remount-fs.service
Before=systemd-udev-trigger.service local-fs-pre.target sysinit.target

[Service]
Type=oneshot
RemainAfterExit=yes
TimeoutStartSec=60
ImportCredential=$GUARD_STUB_CRED
ExecStart=/usr/bin/sh -c 'install -D -m 0755 "\$\$CREDENTIALS_DIRECTORY/$GUARD_STUB_CRED" $GUARD_STUB'
ExecStart=/usr/bin/sh -c 'for p in $paths; do if [ -e "\$\$p" ] && ! [ "\$\$p" -ef $GUARD_STUB ]; then /usr/bin/mount --bind $GUARD_STUB "\$\$p" || exit 1; fi; done'
ExecStart=-/usr/bin/sh -c 'echo "das-vm-guard: btrbk cannot run in this VM session; before pacman: systemctl stop das-vm-guard; after it: pacman -Qkk btrbk must find 0 altered files" > /dev/kmsg'
ExecStart=-/usr/bin/sh -c 'mkdir -p ${GUARD_ISSUE%/*} && { ${echoes}echo; } > $GUARD_ISSUE'
ExecStart=-/usr/bin/timeout 5 /usr/bin/sh -c '{ echo; ${echoes}echo; } > /dev/console'
EOF
    for ((p = ${#GUARD_BTRBK_PATHS[@]} - 1; p >= 0; p--)); do
        printf 'ExecStop=-/usr/bin/umount %s\n' "${GUARD_BTRBK_PATHS[$p]}"
    done
    printf 'ExecStop=-/usr/bin/rm -f %s\n' "$GUARD_ISSUE"
    printf '%s\n' "ExecStop=-/usr/bin/sh -c 'echo \"das-vm-guard: lifted: btrbk can run again; its units and cron stay masked until the VM powers off\" > /dev/kmsg'"
}

# The report: at the start of every boot and then every minute for as long as
# the VM runs, one line through the virtio port with this boot's id and the
# line's number in this boot (from 1) -- the host notices a boot that came
# without the guard by its silence after a reset. A boot's first line needs
# the guard active ("engaged"); once one was sent, an inactive guard was
# stopped for the update ("lifted"), its masks still checked. That "once"
# lives in /run (with the boot's id and the count), so a reporter restarted
# while the guard is lifted (Restart=, a few times an hour) goes on with
# "lifted", never a first-line NOT engaged. A unit masked is one that cannot
# be started: masked outright, or this guard's empty unit (which systemd 262
# loads as "bad-setting": the generator writes an empty credential as one
# newline) or that unit made whole by a drop-in of the OS's own ("loaded")
# -- in both cases only with the guard's never-true condition as the LAST
# drop-in. What cannot be checked this round -- systemd not answering (a
# re-exec during an upgrade), a unit between states, findmnt or readlink
# failing -- sends nothing and looks again in 5 s: never "not covered". A
# line names its masks in full when the reporter starts or its state
# changes, by their digest otherwise. Waits for the port at most two
# minutes; ordered before nothing.
guard_report_text() {
    local script n=${#MASKS[@]} list digest
    list="$(
        IFS=,
        printf '%s' "${MASKS[*]}"
    )"
    digest=${GUARD_EXPECT_C##*sha256:}
    script="port=/dev/virtio-ports/$GUARD_PORT; st=/run/das-vm-guard/report.state; "
    script+="boot=\$\$(cat /proc/sys/kernel/random/boot_id) || exit 1; n=0; "
    script+="while [ ! -e \"\$\$port\" ] && [ \"\$\$n\" -lt 120 ]; do sleep 1; n=\$\$((n + 1)); done; "
    script+="if [ ! -e \"\$\$port\" ]; then echo \"das-vm-guard: no port to the host\"; exit 0; fi; "
    script+="mkdir -p /run/das-vm-guard; seq=0; eng=0; last=; "
    script+="if { read -r b s e < \"\$\$st\"; } 2>/dev/null && [ \"\$\$b\" = \"\$\$boot\" ]; then case \"\$\$s\" in *[!0-9]*) ;; [0-9]*) seq=\$\$s ;; esac; if [ \"\$\$e\" = 1 ]; then eng=1; fi; fi; "
    script+="while :; do bad=; mode=; "
    script+="a=\$\$(systemctl show -P ActiveState $GUARD_UNIT) || { sleep 5; continue; }; "
    script+="case \"\$\$a\" in active) mode=engaged ;; inactive) if [ \"\$\$eng\" = 1 ]; then mode=lifted; else bad=\"\$\$bad $GUARD_UNIT is inactive;\"; fi ;; activating|deactivating|reloading|refreshing) sleep 5; continue ;; *) bad=\"\$\$bad $GUARD_UNIT is \$\$a;\" ;; esac; "
    script+="ok=1; for u in ${MASKS[*]}; do s=\$\$(systemctl show -P LoadState \"\$\$u\") || { ok=0; break; }; "
    script+="case \"\$\$s\" in masked) ;; bad-setting|loaded) f=\$\$(systemctl show -P FragmentPath \"\$\$u\") || { ok=0; break; }; d=\$\$(systemctl show -P DropInPaths \"\$\$u\") || { ok=0; break; }; z=; for x in \$\$d; do z=\$\$x; done; "
    script+="if [ \"\$\$f\" != \"$GUARD_EARLY/\$\$u\" ] || [ \"\$\$z\" != \"$GUARD_EARLY/\$\$u.d/$GUARD_MASK_DROPIN.conf\" ]; then bad=\"\$\$bad \$\$u is not masked (\$\$s);\"; fi ;; "
    script+="*) bad=\"\$\$bad \$\$u is not masked (\$\$s);\" ;; esac; done; "
    script+="if [ \"\$\$ok\" = 1 ] && [ \"\$\$mode\" = engaged ]; then m=\$\$(findmnt -rn -o TARGET) || ok=0; set -f; "
    script+="for p in ${GUARD_BTRBK_PATHS[*]}; do if [ \"\$\$ok\" = 1 ] && [ -e \"\$\$p\" ]; then t=\$\$(readlink -f \"\$\$p\") || { ok=0; break; }; c=; for x in \$\$m; do if [ \"\$\$x\" = \"\$\$t\" ]; then c=1; fi; done; "
    script+="if ! [ \"\$\$p\" -ef $GUARD_STUB ] || [ -z \"\$\$c\" ]; then bad=\"\$\$bad \$\$p is not covered;\"; fi; fi; done; set +f; fi; "
    script+="if [ \"\$\$ok\" = 0 ]; then sleep 5; continue; fi; "
    script+="if [ -n \"\$\$bad\" ]; then body=\"das-vm-guard NOT engaged:\$\$bad\"; elif [ \"\$\$mode\" = \"\$\$last\" ]; then body=\"das-vm-guard \$\$mode $n masks sha256:$digest\"; else body=\"das-vm-guard \$\$mode $n masks $list\"; fi; "
    script+="line=\"\$\$body seq \$\$((seq + 1)) boot \$\$boot\"; echo \"\$\$line\"; "
    script+="if echo \"\$\$line\" >> \"\$\$port\"; then seq=\$\$((seq + 1)); last=; if [ -z \"\$\$bad\" ]; then last=\$\$mode; if [ \"\$\$mode\" = engaged ]; then eng=1; fi; fi; "
    script+="echo \"\$\$boot \$\$seq \$\$eng\" > \"\$\$st.new\" && mv -f \"\$\$st.new\" \"\$\$st\"; fi; "
    script+="sleep $GUARD_HEARTBEAT_SECS; done"
    cat <<EOF
[Unit]
Description=DAS VM session guard: report to the host
ConditionPathExists=!/etc/initrd-release
After=$GUARD_UNIT
StartLimitIntervalSec=1h
StartLimitBurst=4

[Service]
Type=simple
Restart=on-failure
RestartSec=5
TimeoutStopSec=5
ExecStart=/usr/bin/sh -c '$script'
EOF
}

# The template with the guard: SMBIOS strings read from sysinfo, and the
# virtio port whose host side is a file in this script's root-only directory.
# 1 when the template is not of the shape this expects (each anchor once, no
# SMBIOS of its own, no such port).
guarded_domain_xml() {
    local line os=0 devices=0 e
    if grep -q -e '<sysinfo' -e '<smbios' -e '<oemStrings' -e "name='$GUARD_PORT'" -- "$DOMAIN_XML"; then
        return 1
    fi
    while IFS= read -r line || [[ -n "$line" ]]; do
        case "$line" in
            "  </os>")
                os=$((os + 1))
                printf "    <smbios mode='sysinfo'/>\n%s\n" "$line"
                printf "  <sysinfo type='smbios'>\n    <oemStrings>\n"
                for e in "${GUARD_ENTRIES[@]}"; do
                    printf '      <entry>%s</entry>\n' "$e"
                done
                printf "    </oemStrings>\n  </sysinfo>\n"
                ;;
            "  </devices>")
                devices=$((devices + 1))
                printf "    <channel type='file'>\n      <source path='%s'/>\n      <target type='virtio' name='%s'/>\n    </channel>\n%s\n" \
                    "$GUARD_FILE" "$GUARD_PORT" "$line"
                ;;
            *) printf '%s\n' "$line" ;;
        esac
    done <"$DOMAIN_XML"
    ((os == 1 && devices == 1))
}

# What of the guard a domain definition ($1) lacks, as a list; empty when it
# carries all of it.
guard_missing() {
    local e missing=""
    for e in "${GUARD_ENTRIES[@]}"; do
        [[ "$1" == *">$e<"* ]] || missing+="${missing:+, }${e%%=*}"
    done
    [[ "$1" == *"<smbios mode='sysinfo'/>"* ]] || missing+="${missing:+, }<smbios mode='sysinfo'/>"
    if [[ "$1" != *"name='$GUARD_PORT'"* || "$1" != *"<source path='$GUARD_FILE'"* ]]; then
        missing+="${missing:+, }the $GUARD_PORT port to $GUARD_FILE"
    fi
    printf '%s' "$missing"
}

# Whether a domain definition ($1) carries any of a session guard.
guard_in() {
    [[ "$1" == *"name='$GUARD_PORT'"* || "$1" == *io.systemd.credential* ]]
}

# The session's guard state, beside its report: what the record said and the
# lines a guarded recovery OS writes; then when the domain was started and
# resumed. Key=value lines, the last of a key counting. status and
# session-end judge the report by it after this script is gone.
write_guard_state() {
    if ! (umask 077 && printf '%s\n' "$@" >>"$GUARD_STATE_FILE"); then
        refuse "cannot record the session guard's state in $GUARD_STATE_FILE -- nothing was booted"
    fi
}

# Read a guard state file ($1) into GS_VERDICT, GS_ENGAGED, GS_LIFTED (and
# their short forms GS_ENGAGED_C, GS_LIFTED_C), GS_STARTED, GS_RESUMED and
# GS_STOPPED (when the session saw the domain off; empty when it did not). 1
# when it is missing, unreadable, or incomplete.
read_guard_state() {
    local k v
    GS_VERDICT="" GS_ENGAGED="" GS_LIFTED="" GS_ENGAGED_C="" GS_LIFTED_C="" GS_STARTED="" GS_RESUMED="" GS_STOPPED=""
    [[ -f "$1" && ! -L "$1" ]] || return 1
    while IFS='=' read -r k v; do
        case "$k" in
            verdict) GS_VERDICT=$v ;;
            engaged) GS_ENGAGED=$v ;;
            lifted) GS_LIFTED=$v ;;
            engaged_short) GS_ENGAGED_C=$v ;;
            lifted_short) GS_LIFTED_C=$v ;;
            started) GS_STARTED=$v ;;
            resumed) GS_RESUMED=$v ;;
            stopped) GS_STOPPED=$v ;;
        esac
    done 2>/dev/null <"$1" || return 1
    [[ "$GS_VERDICT" =~ ^(will|may|no)$ && "$GS_ENGAGED" == "das-vm-guard engaged "* && "$GS_LIFTED" == "das-vm-guard lifted "* &&
        "$GS_ENGAGED_C" == "das-vm-guard engaged "* && "$GS_LIFTED_C" == "das-vm-guard lifted "* ]]
}

# The guard file'"'"'s numbered rotations ($GUARD_FILE.0, .1, ...): removed by a find on the state
# directory, since a glob cannot sit behind a guarded expansion. Same files the old
# rm of "$GUARD_FILE".[0-9]* matched; a state directory that does not exist yet has none.
rm_guard_rotations() {
    [[ -d "${STATE_DIR:?}" ]] || return 0
    find "${STATE_DIR:?}" -maxdepth 1 ! -type d -name "${LABEL:?}.guard.[0-9]*" -delete
}

# When the domain last powered off, from libvirt's log of it: LIBVIRT_STOP_AT
# (seconds since the epoch), only when that last stop is at or after $1 (this
# session's resume) -- an older one is another run's. 1 when the log is not
# there, says nothing of a stop, or its last stop is older.
libvirt_stop_epoch() {
    local f="$QEMU_LOG_DIR/$DOMAIN.log" log_lines=() i t
    LIBVIRT_STOP_AT=""
    [[ -f "$f" && ! -L "$f" && "$1" =~ ^[[:digit:]]+$ ]] || return 1
    mapfile -t log_lines <"$f" 2>/dev/null || return 1
    for ((i = ${#log_lines[@]} - 1; i >= 0; i--)); do
        [[ "${log_lines[$i]}" =~ $LIBVIRT_STOP_RE ]] || continue
        t="$(date -u -d "${BASH_REMATCH[1]}" +%s 2>/dev/null)" || return 1
        [[ "$t" =~ ^[[:digit:]]+$ ]] && ((t >= $1)) || return 1
        LIBVIRT_STOP_AT=$t
        return 0
    done
    return 1
}

# For a recovery OS that ran and never reported: how long it ran before it
# powered off, from GS_RESUMED and the stop -- the session's own sighting
# (GS_STOPPED), else libvirt's log of the domain -- so that a shutdown in the
# middle of a boot (seconds, a few minutes) can be told from an OS that ran
# long enough to be up. Said as not known, never computed, without a stop.
ran_before_off_text() {
    local stop how
    [[ "$GS_RESUMED" =~ ^[[:digit:]]+$ ]] || return 0
    if [[ "$GS_STOPPED" =~ ^[[:digit:]]+$ ]] && ((GS_STOPPED >= GS_RESUMED)); then
        stop=$GS_STOPPED how="seen by its session"
    elif libvirt_stop_epoch "$GS_RESUMED"; then
        stop=$LIBVIRT_STOP_AT how="libvirt's log of $DOMAIN"
    else
        printf "; how long it ran before it powered off is not known: its session had ended, and libvirt's log of %s has no shutdown after its start %s ago" "$DOMAIN" "$(format_duration $(($(date +%s) - GS_RESUMED)))"
        return 0
    fi
    printf '; it ran %s from its start before it powered off (%s)' "$(format_duration $((stop - GS_RESUMED)))" "$how"
}

# The last value of key $2 in the guard state file $1; nothing when there is
# none (or the file cannot be read: then nothing is known of it).
guard_state_value() {
    sed -n "s/^$2=//p" -- "$1" 2>/dev/null | tail -n 1
}

# Keep the session guard's last report beside the session history, before
# the session's own copy in /run goes (bd DAS-Backup-Manager-yvcs): a report
# that is wrong or never came would otherwise leave the host nothing to
# explain it. GUARD_KEEP_DIR/<label>.report is the report as one file
# (virtlogd's rotations first, the oldest first; empty when nothing came),
# and <label>.state the session's guard state -- when the domain was started
# and resumed, and when it powered off where that is known (the session's
# sighting, else libvirt's log of it) -- and when it was kept. Each session's
# end replaces the last. Best effort: a failure is said, and changes nothing
# else.
keep_guard_report() {
    local base f n rot=() sorted=() resumed stop_lines=""
    [[ -n "$GUARD_KEEP_DIR" ]] || return 0
    [[ -e "$GUARD_STATE_FILE" || -e "$GUARD_FILE" ]] || return 0
    base="$GUARD_KEEP_DIR/$LABEL"
    for f in "$GUARD_FILE".*; do
        n=${f##*.}
        if [[ -f "$f" && "$n" =~ ^[[:digit:]]+$ ]]; then
            rot+=("$n")
        fi
    done
    if ((${#rot[@]} > 0)); then
        mapfile -t sorted < <(printf '%s\n' "${rot[@]}" | sort -rn)
    fi
    if [[ -z "$(guard_state_value "$GUARD_STATE_FILE" stopped)" ]]; then
        resumed="$(guard_state_value "$GUARD_STATE_FILE" resumed)"
        if libvirt_stop_epoch "$resumed"; then
            stop_lines="stopped=$LIBVIRT_STOP_AT"$'\n'"stopped_from=libvirt's log of $DOMAIN"$'\n'
        fi
    fi
    if ! (
        umask 077 && mkdir -p -- "$GUARD_KEEP_DIR" &&
            {
                for n in "${sorted[@]}"; do cat -- "$GUARD_FILE.$n"; done
                if [[ -f "$GUARD_FILE" ]]; then cat -- "$GUARD_FILE"; fi
            } >"$base.report.new" &&
            {
                if [[ -f "$GUARD_STATE_FILE" ]]; then cat -- "$GUARD_STATE_FILE"; fi
                printf '%s' "$stop_lines"
                printf 'kept=%(%s)T\n' -1
            } >"$base.state.new" &&
            mv -f -- "$base.report.new" "$base.report" && mv -f -- "$base.state.new" "$base.state"
    ) 2>/dev/null; then
        rm -f -- "${base:?}.report.new" "${base:?}.state.new"
        warn "could not keep the session guard's last report in $GUARD_KEEP_DIR (its copy in $STATE_DIR goes with the session)"
        return 0
    fi
    log "the session guard's last report is kept in $base.report (when the domain ran, in $base.state)"
}

# Define the domain with the guard, and prove the definition carries it.
# Fail closed: without it, nothing boots.
define_guard() {
    local out xml missing
    check_path_chars "$GUARD_FILE"
    rm -f -- "${GUARD_FILE:?}" "${GUARD_STATE_FILE:?}" "${RESET_FILE:?}"
    rm_guard_rotations
    if [[ -e "$GUARD_FILE" || -e "$GUARD_FILE.0" || -e "$GUARD_STATE_FILE" || -e "$RESET_FILE" ]]; then
        refuse "cannot remove an old $GUARD_FILE, its state or its resets: a stale report could pass for this session's -- nothing was booted"
    fi
    render_domain_xml || refuse "$RENDER_FAILURE -- nothing was booted"
    if ! (umask 077 && guarded_domain_xml >"$GUARD_XML_FILE"); then
        rm -f -- "${GUARD_XML_FILE:?}" "${DOMAIN_XML:?}"
        refuse "cannot add the session guard to $DOMAIN_XML (each of '  </os>' and '  </devices>' once, and no SMBIOS strings or $GUARD_PORT port of its own, are needed) -- nothing was booted"
    fi
    rm -f -- "${DOMAIN_XML:?}"
    write_guard_state "verdict=$VERDICT" "engaged=$GUARD_EXPECT" "lifted=$GUARD_EXPECT_LIFTED" \
        "engaged_short=$GUARD_EXPECT_C" "lifted_short=$GUARD_EXPECT_LIFTED_C"
    # Set first: if the define half-happens, the cleanup must look.
    GUARDED=true
    if ! out="$(virsh_ define --validate "$GUARD_XML_FILE" 2>&1)"; then
        refuse "cannot define the session guard into $DOMAIN: $out -- nothing was booted"
    fi
    xml="$(virsh_ dumpxml --inactive "$DOMAIN" 2>&1)" || refuse "cannot read $DOMAIN's definition back: $xml -- nothing was booted"
    missing="$(guard_missing "$xml")"
    if [[ -n "$missing" ]]; then
        refuse "$DOMAIN's definition does not carry the session guard after defining it (missing: $missing) -- nothing was booted"
    fi
    log "defined $DOMAIN with the session guard (${#MASKS[@]} masks; its report goes to $GUARD_FILE)"
}

# Define the domain from the template again: no guard. 1, with GUARD_LEFT
# set, when that cannot be proven. Never a reason to keep the disk: the guard
# only keeps btrbk from running in that VM.
remove_guard() {
    local out xml
    if ! render_domain_xml; then
        GUARD_LEFT="$RENDER_FAILURE"
    elif ! out="$(virsh_ define --validate "$DOMAIN_XML" 2>&1)"; then
        GUARD_LEFT="virsh define $DOMAIN_XML failed: $out"
    elif ! xml="$(virsh_ dumpxml --inactive "$DOMAIN" 2>&1)"; then
        GUARD_LEFT="cannot read $DOMAIN's definition back: $xml"
    elif guard_in "$xml"; then
        GUARD_LEFT="$DOMAIN's definition still carries it after defining $DOMAIN_XML"
    else
        rm -f -- "${DOMAIN_XML:?}"
        GUARDED=false
        # The reset watch goes before its file: it writes there, and a line
        # it wrote after this would leave the file behind (bd lorz).
        stop_reset_watch
        keep_guard_report
        rm -f -- "${GUARD_XML_FILE:?}" "${GUARD_FILE:?}" "${GUARD_STATE_FILE:?}" "${RESET_FILE:?}"
        rm_guard_rotations
        log "took the session guard out of $DOMAIN's definition (defined from $DOMAIN_TEMPLATE again)"
        return 0
    fi
    rm -f -- "${DOMAIN_XML:?}"
    warn "the session guard is still in $DOMAIN's definition: $GUARD_LEFT. It only keeps btrbk from running in that VM; once it is shut off, run: $SELF define"
    return 1
}

# The reader's place in a report (report_read): R_INO the file being read,
# R_OFF how much of it was read, R_STREAM how much of the whole report,
# R_BASES[inode] where each file read begins in it, R_PART an unfinished
# last line, R_POLL_START where this round's reading began.
R_INO="" R_OFF=0 R_STREAM=0 R_PART="" R_POLL_START=0
declare -A R_BASES=()

report_reader_start() {
    R_INO="" R_OFF=0 R_STREAM=0 R_PART="" R_POLL_START=0
    R_BASES=()
}

# Whether a report's path ($1) is one that cannot be read: a symlink, not a
# regular file, or a file that will not open. Absent is not that.
report_unreadable() {
    [[ -L "$1" ]] || { [[ -e "$1" ]] && { [[ ! -f "$1" ]] || ! head -c 0 -- "$1" 2>/dev/null; }; }
}

# Read what is new in the report $1: each complete line into NEW_LINES, and
# where it begins in the whole report into NEW_POS. The report is followed
# across virtlogd's rotation -- once the file reaches max_size, virtlogd
# renames it to .0 (.0 to .1, and so on: virrotatingfile.c) and starts a new
# one, cutting a line in two when none ends near the limit -- by inode: what
# is left of the file being read is read where it is now, then each newer
# file. Rotation loses nothing. A file cut in place (not virtlogd's way) is
# read again from its start. What cannot be read -- the file being read gone,
# or cut -- is said in R_LOST. A file renamed while it is read is read at the
# next look.
report_read() {
    local base=$1 k i f st data off cut start=-1 files=() inos=() sizes=() parts=() pos
    NEW_LINES=() NEW_POS=() R_LOST=""
    R_POLL_START=$R_STREAM
    for ((k = 0; k < REPORT_BACKUPS_MAX; k++)); do
        [[ -e "$base.$k" ]] || break
    done
    # Oldest first: .N ... .0, then the file itself.
    for ((i = k - 1; i >= 0; i--)); do
        files+=("$base.$i")
    done
    files+=("$base")
    for f in "${files[@]}"; do
        st="$(stat -c '%i %s' -- "$f" 2>/dev/null)" || st=" "
        inos+=("${st% *}")
        sizes+=("${st#* }")
    done
    if [[ -n "$R_INO" ]]; then
        for i in "${!inos[@]}"; do
            [[ "${inos[$i]}" != "$R_INO" ]] || start=$i
        done
    fi
    if ((start < 0)); then
        # Nothing read yet, or the file being read is gone: the oldest file
        # not read yet.
        for i in "${!inos[@]}"; do
            if [[ -n "${inos[$i]}" && -z "${R_BASES[${inos[$i]}]:-}" ]]; then
                start=$i
                break
            fi
        done
        ((start >= 0)) || return 0
        if [[ -n "$R_INO" ]]; then
            R_LOST="the rest of the file being read (inode $R_INO) was gone before it could be read; lines in it would never be seen"
            R_INO="" R_OFF=0 R_PART=""
        fi
    fi
    for ((i = start; i < ${#files[@]}; i++)); do
        f=${files[$i]} off=0 cut=false
        [[ -n "${inos[$i]}" ]] || continue
        if [[ "${inos[$i]}" == "$R_INO" ]]; then
            off=$R_OFF
            if ((${sizes[$i]} < R_OFF)); then
                cut=true off=0
            fi
        elif [[ -n "${R_BASES[${inos[$i]}]:-}" ]]; then
            continue
        fi
        # Kept whole even when it ends in newlines; and still the same file.
        data="$(tail -c "+$((off + 1))" -- "$f" 2>/dev/null && printf x)" || data=""
        if [[ "$data" != *x || "$(stat -c %i -- "$f" 2>/dev/null)" != "${inos[$i]}" ]]; then
            break
        fi
        data=${data%x}
        if [[ "${inos[$i]}" != "$R_INO" ]]; then
            R_INO=${inos[$i]}
            R_BASES[$R_INO]=$R_STREAM
        elif [[ "$cut" == true ]]; then
            R_LOST="the report was cut in place, from $R_OFF bytes to ${sizes[$i]}: whatever it held past that, unread, would never be seen"
            R_BASES[$R_INO]=$R_STREAM
            R_PART=""
        fi
        R_OFF=$((off + ${#data}))
        R_STREAM=$((R_BASES[$R_INO] + R_OFF))
        data=$R_PART$data
        pos=$((R_STREAM - ${#data}))
        # The last of the parts is what follows the last newline.
        mapfile -t parts <<<"$data"
        for ((k = 0; k < ${#parts[@]} - 1; k++)); do
            NEW_LINES+=("${parts[$k]}")
            NEW_POS+=("$pos")
            pos=$((pos + ${#parts[$k]} + 1))
        done
        R_PART=${parts[${#parts[@]} - 1]}
    done
}

# Begin judging a report: $1..$4 the lines a guarded recovery OS writes --
# engaged, engaged in short, lifted, lifted in short. The judgement so far:
# J_RESULT none (no line yet), ok, or failed (final; J_WHY says why); J_LINES,
# J_BOOTS, J_LIFTS (times lifted); the boot the last line came from (J_BOOT),
# its last number (J_SEQ) and state (J_MODE); J_LOST (lines of a boot that
# never arrived), J_RESTARTS (its reporter started again), J_ODD (lines out of
# order). J_UNRESET_BOOT: a boot that began with no reset recorded before it
# (judge_stream); PROOF_LATE_BOOT: such a boot, or one that began before the
# place of the reset waiting for its proof -- engaged, and still no answer.
judge_start() {
    J_E=$1 J_EC=$2 J_L=$3 J_LC=$4
    J_RESULT=none J_WHY="" J_LINES=0 J_BOOTS=0 J_LIFTS=0 J_SEEN=" " J_BOOT="" J_SEQ=0 J_MODE=""
    J_LOST=0 J_RESTARTS=0 J_ODD=0 J_PARTIAL="" J_NEW_BOOT=false J_NOTE=""
    J_UNRESET_BOOT="" PROOF_LATE_BOOT=""
}

# Judge one line of the report ($1). A line is "<what> seq <n> boot <id>".
# Each boot must begin with its line 1, engaged; its later lines, engaged or
# lifted. A NOT engaged line, or a line of any other shape, fails -- final.
# So does a boot first seen past its line 1: that line was lost, and whether
# the boot began guarded cannot be known. Within a boot, lines that never
# arrived, came twice or out of order are noted in J_NOTE, never a failure:
# the boot was seen to begin engaged. J_NEW_BOOT: this line began a boot.
judge_line() {
    local line=$1 body seq boot mode full
    J_NEW_BOOT=false J_NOTE=""
    [[ "$J_RESULT" != failed ]] || return 0
    J_LINES=$((J_LINES + 1))
    if [[ ! "$line" =~ $REPORT_LINE_RE ]]; then
        J_RESULT=failed J_WHY="a report line that is no report: '$(printable "$line")'"
        return 0
    fi
    body=${BASH_REMATCH[1]} seq=${BASH_REMATCH[2]} boot=${BASH_REMATCH[3]}
    case "$body" in
        "das-vm-guard NOT engaged:"*)
            J_RESULT=failed J_WHY="the recovery OS reports it NOT engaged:$(printable "${body#das-vm-guard NOT engaged:}") (boot $boot)"
            return 0
            ;;
        "$J_E") mode=engaged full=true ;;
        "$J_EC") mode=engaged full=false ;;
        "$J_L") mode=lifted full=true ;;
        "$J_LC") mode=lifted full=false ;;
        *)
            J_RESULT=failed J_WHY="a report line that is no report: '$(printable "$line")'"
            return 0
            ;;
    esac
    if [[ "$boot" != "$J_BOOT" && "$J_SEEN" == *" $boot "* ]]; then
        J_ODD=$((J_ODD + 1))
        J_NOTE="a line of boot $boot came after boot $J_BOOT began"
    elif [[ "$boot" != "$J_BOOT" ]]; then
        if ((seq != 1)); then
            J_RESULT=failed J_WHY="boot $boot: its first report was not seen (this is its line $seq) -- lines of the report were lost, so whether that boot began with the guard engaged cannot be known"
            return 0
        fi
        if [[ "$mode" != engaged ]]; then
            J_RESULT=failed J_WHY="boot $boot began without the guard engaged: '$(printable "$body")'"
            return 0
        fi
        J_SEEN+="$boot "
        J_BOOT=$boot J_SEQ=1 J_MODE=engaged J_NEW_BOOT=true
        J_BOOTS=$((J_BOOTS + 1))
    else
        if ((seq > J_SEQ + 1)); then
            J_LOST=$((J_LOST + seq - J_SEQ - 1))
            J_NOTE="$(count_of $((seq - J_SEQ - 1)) line) of boot $boot never arrived (its $((J_SEQ + 1)) to $((seq - 1))): a NOT engaged one among them would not have been seen"
        elif ((seq < J_SEQ)); then
            J_ODD=$((J_ODD + 1))
            J_NOTE="a line of boot $boot came out of order (its $seq after its $J_SEQ)"
        elif [[ "$full" == true && "$mode" == "$J_MODE" ]]; then
            # A reporter names the masks in full when it starts.
            J_RESTARTS=$((J_RESTARTS + 1))
            J_NOTE=restarted
        fi
        if [[ "$mode" == lifted && "$J_MODE" != lifted ]]; then
            J_LIFTS=$((J_LIFTS + 1))
        fi
        ((seq <= J_SEQ)) || J_SEQ=$seq
        J_MODE=$mode
    fi
    J_RESULT=ok
}

# Judge a saved report ($1) from its beginning -- every file of it, oldest
# first -- with the resets its session's reset watch recorded ($6), as a
# session judges them (judge_stream); $2..$5 as judge_start's. A reset whose
# place in the report is not one read (its file is gone) is placed at the
# report's end: only a boot after everything there can answer it. J_LAST_AT:
# when its newest file was last written (seconds since the epoch), empty when
# none is there.
judge_report_files() {
    local f
    J_LAST_AT=""
    judge_start "$2" "$3" "$4" "$5"
    report_reader_start
    RESETS=0 RESET_LINES_READ=0 PROOF_WHY=start PROOF_POS=0 PROOF_AT=0 PROOF_DEADLINE=0 GCLOCK=0
    if report_unreadable "$1"; then
        J_RESULT=failed J_WHY="the report $1 cannot be read"
        return 0
    fi
    report_read "$1"
    read_resets "$6" "$R_STREAM"
    judge_stream saved
    [[ "$J_RESULT" != failed ]] || return 0
    J_PARTIAL="$(printable "$R_PART")"
    for f in "$1" "$1.0"; do
        if [[ -f "$f" ]]; then
            J_LAST_AT="$(stat -c %Y -- "$f" 2>/dev/null)" || J_LAST_AT=""
            break
        fi
    done
}

# "engaged (2 boots; lifted 1 time)", from the last judgement.
judged_engaged() {
    printf 'engaged (%s; lifted %s)' "$(count_of "$J_BOOTS" boot)" "$(count_of "$J_LIFTS" time)"
}

# The guard did not hold, for $1. On a "will" or "may" record a running
# recovery OS ($2) is asked to shut down; on "no" it is said.
guard_failed() {
    if [[ -n "$GUARD_OPTIONAL" ]]; then
        # provision's live system: the CachyOS ISO may have no das-vm-guard
        # unit, and nothing there can run btrbk (none is installed, no backup
        # is mounted). What it did not show is said, once; the first boot of
        # the new OS must prove its guard, as any session's.
        if [[ -z "$GUARD_OPTIONAL_NOTE" ]]; then
            GUARD_OPTIONAL_NOTE=$1
            log "the live system's guard: $1 -- not a stop: the live system runs no btrbk"
        fi
        return 0
    fi
    GUARD_FAILED=true
    GUARD_RESULT="NOT confirmed: $1"
    if [[ "$VERDICT" == no ]]; then
        warn "the session guard did not confirm: $1. The boot record says btrbk will not run when this OS boots, so the session goes on -- see the summary"
        return 0
    fi
    warn "the session guard did not confirm: $1. The boot record says btrbk $VERDICT run when this OS boots, and nothing now vouches that it cannot"
    if [[ "$2" == running ]]; then
        GUARD_SHUT_DOWN=true
        request_shutdown "the session guard did not confirm" guard
    fi
}

# What is wrong with the report, said once each: lines lost or out of order.
# Never a failure -- every boot was seen to begin engaged -- but the summary
# carries it.
report_trouble() {
    REPORT_LOSSES+=("$1")
    warn "the session guard's report: $1"
}

# "THE SESSION GUARD'S REPORTER IS SILENT ...", $1 seconds of it.
silence_text() {
    printf '%s' "THE SESSION GUARD'S REPORTER IS SILENT: nothing from the recovery OS for $(format_duration "$1") (its last report from boot ${J_BOOT:-unknown}), and the VM has not been reset since. Either its reporter stopped -- the guard itself, the bind mount and the masks, does not depend on it -- or the recovery OS has hung: this script cannot tell which, and does not stop it for that. Look: virt-viewer --connect $LIBVIRT_URI --attach $DOMAIN (inside it: systemctl status das-vm-guard-report das-vm-guard)"
}

# Advance the guard's clock to now ($1: the domain's state now) -- by none
# of the time it is paused, and none of a gap between two looks far longer
# than a look takes: a host suspend (the recovery OS did not run either), or
# this script stopped. A gap is said, and -- unless the domain read paused
# at the looks on both sides of it -- counted for the summary (G_GAP_SECS):
# this script cannot tell a host suspend from its own stop (a Ctrl-Z), and
# in the second the recovery OS ran that long unwatched.
guard_clock_tick() {
    local now=$SECONDS d before=$G_TICK_STATE
    d=$((now - G_TICK_AT))
    G_TICK_AT=$now G_TICK_STATE=$1
    ((d > 0)) || return 0
    if ((d > CLOCK_GAP_SECS)); then
        if [[ "$before" != paused || "$1" != paused ]]; then
            G_GAPS=$((G_GAPS + 1)) G_GAP_SECS=$((G_GAP_SECS + d))
        fi
        log "$(format_duration "$d") passed between two looks at the recovery OS (a host suspend, or this script was stopped): the guard's deadlines and its silence do not count that time"
        return 0
    fi
    [[ "$1" == paused ]] || GCLOCK=$((GCLOCK + d))
}

# Begin watching the guard: just before the domain is resumed. The first
# boot must report within GUARD_SECS.
guard_watch_begin() {
    judge_start "$GUARD_EXPECT" "$GUARD_EXPECT_C" "$GUARD_EXPECT_LIFTED" "$GUARD_EXPECT_LIFTED_C"
    report_reader_start
    GCLOCK=0 G_TICK_AT=$SECONDS G_LAST_LINE=0 G_LIFTS_SAID=0 G_OFF_AT=""
    # A new reset file starts at its first line (provision's second start).
    RESETS=0 RESET_LINES_READ=0
    PROOF_WHY=start PROOF_POS=0 PROOF_DEADLINE=$GUARD_SECS
}

# The guard's judgement of what is new -- the report's lines (NEW_LINES,
# NEW_POS) and the resets the reset watch recorded (NEW_RESETS, NEW_RESET_AT)
# -- in the order they happened: a reset recorded where the report stood
# comes before every line that begins there or later. The one judgement of
# the guard: a session's looks (check_guard, $1 "live": each reset and line is
# said, and timed on the guard's clock) and status and session-end
# (judge_report_files, $1 "saved") both make it, and read the outcome the same
# way. Stops at a line that fails (J_RESULT failed, J_WHY). Afterwards
# PROOF_WHY says what has still to prove itself: "start" (the first boot),
# "reset" (a boot whose first line begins at or after PROOF_POS, the place of
# the last reset; the first reset not answered was at PROOF_AT, seconds since
# the epoch, and PROOF_DEADLINE on the guard's clock), or nothing. A boot
# loop of resets does not push that deadline out.
# A new boot whose first line lies before the place a reset was recorded at
# cannot answer it -- a reset read late is recorded where the report stood
# when it was read (the cautious side) -- and PROOF_LATE_BOOT names it, so a
# failure can say why that engaged boot, shown in the log above, does not
# count (bd DAS-Backup-Manager-cc8h).
judge_stream() {
    local i=0 j=0
    while ((i < ${#NEW_LINES[@]} || j < ${#NEW_RESETS[@]})); do
        if ((j < ${#NEW_RESETS[@]})) && { ((i >= ${#NEW_LINES[@]})) || ((NEW_RESETS[j] <= NEW_POS[i])); }; then
            RESETS=$((RESETS + 1))
            if [[ -z "$PROOF_WHY" ]]; then
                PROOF_WHY=reset PROOF_AT=${NEW_RESET_AT[$j]} PROOF_DEADLINE=$((GCLOCK + GUARD_SECS))
                PROOF_LATE_BOOT=$J_UNRESET_BOOT
            fi
            J_UNRESET_BOOT=""
            PROOF_POS=${NEW_RESETS[$j]}
            if [[ "$1" == live ]]; then
                guard_reset_seen
            fi
            j=$((j + 1))
            continue
        fi
        judge_line "${NEW_LINES[$i]}"
        [[ "$J_RESULT" != failed ]] || return 0
        PROOF_ANSWERED=""
        if [[ "$J_NEW_BOOT" == true && -n "$PROOF_WHY" ]] && ((NEW_POS[i] >= PROOF_POS)); then
            PROOF_ANSWERED=$PROOF_WHY PROOF_WHY="" PROOF_LATE_BOOT=""
        elif [[ "$J_NEW_BOOT" == true && "$PROOF_WHY" == reset ]]; then
            PROOF_LATE_BOOT=$J_BOOT
        elif [[ "$J_NEW_BOOT" == true && -z "$PROOF_WHY" ]]; then
            J_UNRESET_BOOT=$J_BOOT
        fi
        if [[ "$1" == live ]]; then
            guard_line_seen
        fi
        i=$((i + 1))
    done
}

# A line that judge_line found good, in a session.
guard_line_seen() {
    local silent=$((GCLOCK - G_LAST_LINE))
    G_LAST_LINE=$GCLOCK
    if [[ "$SILENT" == true ]]; then
        SILENT=false
        log "the recovery OS reports again, after $(format_duration "$silent") of silence"
    fi
    if [[ "$PROOF_ANSWERED" == reset ]]; then
        log "the boot after the reset reports its guard engaged (boot $J_BOOT)"
    fi
    if [[ "$GUARD_CONFIRMED" != true ]]; then
        GUARD_CONFIRMED=true
        log "the session guard is engaged: $GUARD_EXPECT"
        if [[ "$WILL_BANNER" == true ]]; then
            warn "$WILL_BANNER_TEXT"
        fi
    elif [[ "$J_NEW_BOOT" == true ]]; then
        log "the recovery OS booted again (boot $J_BOOT), and its guard is engaged ($(count_of "$J_BOOTS" boot) so far)"
    fi
    if ((J_LIFTS > G_LIFTS_SAID)); then
        G_LIFTS_SAID=$J_LIFTS
        log "the session guard is lifted for the update (its masks hold); btrbk can run there by hand until it is engaged again"
    fi
    case "$J_NOTE" in
        "") ;;
        restarted) log "the guard's reporter in the recovery OS started again (boot $J_BOOT); the guard does not depend on it" ;;
        *) report_trouble "$J_NOTE" ;;
    esac
}

# Why a boot shown engaged does not answer the reset (PROOF_LATE_BOOT): its
# first line came before the place the reset was recorded at. Nothing when
# there is no such boot.
late_reset_text() {
    [[ -n "$PROOF_LATE_BOOT" ]] || return 0
    printf ' (boot %s reported engaged, but its first line came before the place this reset was recorded at: a reset read late -- the reset watch stopped or starved -- is recorded where the report stood when it was read, so that line cannot be shown to come after the reset)' "$PROOF_LATE_BOOT"
}

# A reset of the VM, in a session (judge_stream has set what must prove
# itself): said; the silence before it is over.
guard_reset_seen() {
    SILENT=false
    log "the recovery OS was reset (a reboot inside it, or virsh reset): a boot after that must report its guard engaged within $(format_duration $((PROOF_DEADLINE - GCLOCK)))"
}

# Judge what is new: the report's lines and the resets the reset watch saw,
# in the order they happened -- a reset recorded where the report stood comes
# before every line that begins there or later. $1: "running" (the domain
# runs, and may be asked to shut down), "off" (it is off: the last look), or
# "final" (this script is leaving: judge, never act). $2: its state now.
#   - A line that fails is final (guard_failed).
#   - The first boot must report within GUARD_SECS of the start, and after a
#     reset, a boot that begins after it within GUARD_SECS of the reset --
#     by the guard's clock. Otherwise guard_failed: a boot that came without
#     the guard says nothing.
#   - Silence past GUARD_SECS with no reset since: the guard's enforcement
#     does not depend on its reporter, so a warning, said again every
#     GUARD_SECS -- never a stop. Unless the reset watch is down: a reset
#     cannot be ruled out then, and silence past GUARD_SECS from the later of
#     the last line and the watch's end fails as above.
#   - Off: no line at all, or a reset no boot answered, fails; so does a last
#     line left unfinished that can only be a NOT engaged one, and any other
#     unfinished last line is said (report_trouble).
#   - Final: a deadline already passed fails (guard_failed never acts then).
check_guard() {
    local mode=$1 state=${2:-} partial="" silent resets
    # When it was seen off, for the guard's state and the report kept after
    # the session (keep_guard_report). Not recorded is not known, which is
    # what status and session-end then say: nothing is decided by it.
    if [[ "$mode" == off && -z "$G_OFF_AT" ]]; then
        printf -v G_OFF_AT '%(%s)T' -1
        printf 'stopped=%s\n' "$G_OFF_AT" 2>/dev/null >>"$GUARD_STATE_FILE" || :
    fi
    if [[ "$GUARD_FAILED" == true ]]; then
        return 0
    fi
    guard_clock_tick "$state"
    if report_unreadable "$GUARD_FILE"; then
        guard_failed "the report $GUARD_FILE cannot be read" "$mode"
        return 0
    fi
    report_read "$GUARD_FILE"
    if [[ -n "$R_LOST" ]]; then
        report_trouble "$R_LOST"
    fi
    if [[ "$mode" == running ]]; then
        reset_watch_check
    fi
    read_resets "$RESET_FILE" "$R_POLL_START"
    judge_stream live
    if [[ "$J_RESULT" == failed ]]; then
        guard_failed "$J_WHY" "$mode"
        return 0
    fi
    J_PARTIAL="$(printable "$R_PART")"
    if [[ -n "$J_PARTIAL" ]]; then
        partial=" (an unfinished line: '$J_PARTIAL')"
    fi
    if ((J_LINES > 0)); then
        resets=""
        # Not inside the assignment: there a false test would be its status.
        if ((RESETS > 0)); then
            resets="; $(count_of "$RESETS" reset)"
        fi
        GUARD_RESULT="engaged -- $GUARD_EXPECT ($(count_of "$J_BOOTS" boot); lifted $(count_of "$J_LIFTS" time)$resets)"
    fi
    case "$mode" in
        off)
            if ((J_LINES == 0)); then
                guard_failed "the recovery OS powered off without reporting, $(format_duration "$GCLOCK") after its start$partial" off
            elif [[ "$PROOF_WHY" == reset ]]; then
                guard_failed "the recovery OS was reset, and powered off before a boot after that reported its guard engaged$(late_reset_text)$partial -- a boot that came without the guard says nothing (or it never got as far as its OS)" off
            elif [[ "$R_PART" == "das-vm-guard N"* ]]; then
                # Only a NOT engaged line begins so; cut short, it is still one.
                guard_failed "the recovery OS powered off in the middle of a line that reports it NOT engaged: '$J_PARTIAL'" off
            elif [[ -n "$J_PARTIAL" ]]; then
                report_trouble "the recovery OS powered off in the middle of a line, never finished: '$J_PARTIAL' -- whatever the rest of it said was never seen"
            fi
            return 0
            ;;
    esac
    # A deadline passed is judged at the last look too ("final"), never acted on.
    if [[ -n "$PROOF_WHY" ]] && ((GCLOCK >= PROOF_DEADLINE)); then
        if [[ "$PROOF_WHY" == start ]]; then
            guard_failed "no report from the recovery OS within $(format_duration "$GUARD_SECS") of its start$partial -- an OS whose systemd is older than 256 does not even see the guard" "$mode"
        else
            guard_failed "the recovery OS was reset, and no boot after that reported its guard engaged within $(format_duration "$GUARD_SECS")$(late_reset_text)$partial -- a boot that came without the guard says nothing" "$mode"
        fi
        return 0
    fi
    if [[ -n "$PROOF_WHY" || "$mode" == final ]]; then
        return 0
    fi
    if [[ -n "$RESET_WATCH_DOWN" ]]; then
        silent=$((GCLOCK - (G_LAST_LINE > G_WATCH_DOWN_AT ? G_LAST_LINE : G_WATCH_DOWN_AT)))
        if ((silent >= GUARD_SECS)); then
            guard_failed "the recovery OS stopped reporting: nothing for $(format_duration "$silent"), and with the reset watch down ($RESET_WATCH_DOWN) a boot that came without the guard cannot be told from a reporter that stopped" running
        fi
        return 0
    fi
    silent=$((GCLOCK - G_LAST_LINE))
    if ((silent < GUARD_SECS)); then
        return 0
    fi
    if [[ "$SILENT" != true ]]; then
        SILENT=true SILENCES=$((SILENCES + 1)) SILENT_NEXT=$GCLOCK
    fi
    ((silent <= SILENCE_LONGEST)) || SILENCE_LONGEST=$silent
    if ((GCLOCK >= SILENT_NEXT)); then
        warn "$(silence_text "$silent")"
        SILENT_NEXT=$((GCLOCK + GUARD_SECS))
    fi
}

# The judgement of a session's guard for status and session-end, from its
# state ($1, the state file), report ($2) and the resets its reset watch
# recorded ($4): GJ_TEXT, and GJ_STATUS -- 0, or 6 (5 on a "no" record) when
# it is not engaged or cannot be judged. $3 is the domain's state. The resets
# are judged as the session judges them (judge_stream): a reset that no boot
# after it answered is NOT confirmed once the domain is shut off, or once
# GUARD_SECS have passed since it (by the wall clock; never while paused) --
# and pending before that. With no driver left to watch for later resets,
# silence counts here as it cannot in a session: a recovery OS not shut off
# (nor paused) whose report was last written GUARD_SECS ago or more is NOT
# confirmed. An unfinished last line of one shut off is said (5), and is NOT
# engaged when only a NOT engaged line begins so. Information only: nothing
# here stops anything.
judge_saved_guard() {
    local partial="" age before
    GJ_STATUS=0
    if ! read_guard_state "$1"; then
        GJ_TEXT="cannot be judged: its session state ($1) is gone or unreadable -- a host restart clears /run"
        GJ_STATUS=6
        return 0
    fi
    judge_report_files "$2" "$GS_ENGAGED" "$GS_ENGAGED_C" "$GS_LIFTED" "$GS_LIFTED_C" "$4"
    if [[ -n "$J_PARTIAL" ]]; then
        partial=" (an unfinished line: '$J_PARTIAL')"
    fi
    if [[ "$J_RESULT" == failed ]]; then
        GJ_TEXT="NOT engaged: $J_WHY"
    elif [[ "$J_RESULT" == ok && "$PROOF_WHY" == reset ]]; then
        before="$(judged_engaged)"
        if [[ "$3" == "shut off" ]]; then
            GJ_TEXT="NOT confirmed: the recovery OS was reset, and was shut off before a boot after that reported its guard engaged$(late_reset_text)$partial -- a boot that came without the guard says nothing (before the reset: $before)"
        elif [[ "$3" == paused ]]; then
            GJ_TEXT="pending: the recovery OS was reset, and no boot after that has reported its guard engaged yet; it is paused, and time paused does not count -- until a boot after the reset reports engaged, treat it as unguarded (before the reset: $before)"
            return 0
        else
            age=$(($(date +%s) - PROOF_AT))
            if ((age < GUARD_SECS)); then
                GJ_TEXT="pending: the recovery OS was reset $(format_duration "$age") ago, and no boot after that has reported its guard engaged yet; one must within $(format_duration "$GUARD_SECS") of the reset -- until it does, treat it as unguarded (before the reset: $before)"
                return 0
            fi
            GJ_TEXT="NOT confirmed: the recovery OS was reset $(format_duration "$age") ago, and no boot after that reported its guard engaged within $(format_duration "$GUARD_SECS")$(late_reset_text)$partial -- a boot that came without the guard says nothing (before the reset: $before). Look: virt-viewer --connect $LIBVIRT_URI --attach $DOMAIN"
        fi
    elif [[ "$J_RESULT" == ok && "$3" == "shut off" && "$R_PART" == "das-vm-guard N"* ]]; then
        GJ_TEXT="NOT engaged: the recovery OS was shut off in the middle of a line that reports it NOT engaged: '$J_PARTIAL'"
    elif [[ "$J_RESULT" == ok ]]; then
        GJ_TEXT="$(judged_engaged)"
        if ((RESETS > 0)); then
            GJ_TEXT+="; each of its $(count_of "$RESETS" reset) answered by a boot reporting engaged"
        fi
        if ((J_LOST > 0)); then
            GJ_TEXT+="; $(count_of "$J_LOST" line) of its report never arrived"
        fi
        if [[ "$3" == "shut off" && -n "$J_PARTIAL" ]]; then
            GJ_TEXT+="; it was shut off in the middle of a line, never finished: '$J_PARTIAL'"
            GJ_STATUS=5
            return 0
        fi
        if [[ "$3" == "shut off" || "$3" == paused || ! "$J_LAST_AT" =~ ^[[:digit:]]+$ ]]; then
            return 0
        fi
        age=$(($(date +%s) - J_LAST_AT))
        if ((age < GUARD_SECS)); then
            GJ_TEXT+="; its last report $(format_duration "$age") ago"
            return 0
        fi
        GJ_TEXT="NOT confirmed: silent for $(format_duration "$age") -- the reporter stopped, or a boot came without the guard (status cannot see a reset made after the session's driver ended; before the silence: $GJ_TEXT). Look: virt-viewer --connect $LIBVIRT_URI --attach $DOMAIN"
    elif [[ -z "$GS_RESUMED" ]]; then
        if [[ -n "$GS_STARTED" ]]; then
            GJ_TEXT="never ran (started paused, never resumed): nothing to judge"
        else
            GJ_TEXT="never ran (never started): nothing to judge"
        fi
        return 0
    elif [[ "$3" != "shut off" && "$GS_RESUMED" =~ ^[[:digit:]]+$ ]] && (($(date +%s) - GS_RESUMED < GUARD_SECS)); then
        GJ_TEXT="no report yet ($(format_duration $(($(date +%s) - GS_RESUMED))) since it started; it has $(format_duration "$GUARD_SECS"))"
        return 0
    else
        GJ_TEXT="NOT engaged: no report from a recovery OS that ran$partial"
        if [[ "$3" == "shut off" ]]; then
            GJ_TEXT+="$(ran_before_off_text)"
        fi
    fi
    GJ_STATUS=6
    if [[ "$GS_VERDICT" == no ]]; then
        GJ_STATUS=5
    fi
}

# PERMITTED ONLY HERE -- the operator-approved exception in the header -- and
# the only `virsh destroy` this script ever runs: a domain started with
# --paused --force-boot and never resumed has not executed a single guest
# instruction -- no firmware, no boot loader, no OS, no write to the disk. It
# is not a running recovery OS, and tearing it down interrupts nothing. Once
# `virsh resume` has been tried, never: a resumed recovery OS may be in the
# middle of anything, and only ACPI may ask it to stop. And only when one
# read, right here, says both that it is paused and that its vCPUs have never
# run (`virsh domstats --state --vcpu`: state.state 3, and every online vCPU's
# vcpu.N.time 0). Paused alone is not enough: something else may have resumed
# it and paused it again (virsh suspend, or an I/O error under
# error_policy=stop), and domstate cannot tell that from a start --paused;
# the vCPUs' time can. A read that fails, or lacks a vCPU's time (libvirt
# leaves the vCPU fields out when it cannot read them), destroys nothing --
# nor one that is not one time for each vCPU: a vCPU's time counts once, by
# its id, and an id twice, or a time key under anything but an id, is a read
# this cannot trust (bd DAS-Backup-Manager-cc8h).
# What is left (bd DAS-Backup-Manager-ir5c): libvirt counts a vCPU's time
# from its thread's utime + stime (/proc/<pid>/task/<tid>/stat, whole clock
# ticks: 10 ms), so a resume and pause by someone else with less than 10 ms
# of vCPU time in between reads 0, and so does a thread whose stat libvirt
# could not parse (it warns, and reports 0); and a resume landing between
# the read and the destroy -- two virsh calls, milliseconds.
#   0 destroyed; 1 a resume was tried; 2 not paused (DESTROY_STATE says what
#   it is); 3 virsh destroy failed; 4 its state or its vCPUs' time could not
#   be read (DESTROY_STATE says why); 5 paused, but its vCPUs have run.
# 2 and 5 set MAY_HAVE_RUN: something other than this script resumed it.
destroy_never_resumed() {
    local out stats line n=0 ran=0 state="" current="" bad="" id
    local -A vcpu_seen=()
    if [[ "$RESUME_ATTEMPTED" != false ]]; then
        warn "not destroying $DOMAIN: it was resumed, so it may have run"
        return 1
    fi
    if ! stats="$(virsh_ domstats --state --vcpu "$DOMAIN" 2>&1)"; then
        DESTROY_STATE="unknown (virsh domstats: $(printable "$stats"))"
        warn "not destroying $DOMAIN: whether it ever ran cannot be read -- $DESTROY_STATE"
        return 4
    fi
    while IFS= read -r line; do
        line=${line#"${line%%[![:space:]]*}"}
        case "$line" in
            state.state=*) state=${line#state.state=} ;;
            vcpu.current=*) current=${line#vcpu.current=} ;;
            vcpu.*.time=*)
                id=${line#vcpu.}
                id=${id%%.time=*}
                if [[ ! "$id" =~ ^[[:digit:]]+$ ]]; then
                    bad+=", a time not of one vCPU ('$(printable "${line%%=*}")')"
                elif [[ -n "${vcpu_seen[$id]:-}" ]]; then
                    bad+=", vcpu.$id's time twice"
                else
                    vcpu_seen[$id]=1
                    n=$((n + 1))
                    if [[ ! "${line#*=}" =~ ^[[:digit:]]+$ ]]; then
                        bad+=", one not a number"
                    elif [[ "${line#*=}" != 0 ]]; then
                        ran=$((ran + 1))
                    fi
                fi
                ;;
        esac
    done <<<"$stats"
    case "$state" in
        0) DESTROY_STATE="no state" ;;
        1) DESTROY_STATE=running ;;
        2) DESTROY_STATE=idle ;;
        3) DESTROY_STATE=paused ;;
        4) DESTROY_STATE="in shutdown" ;;
        5) DESTROY_STATE="shut off" ;;
        6) DESTROY_STATE=crashed ;;
        7) DESTROY_STATE=pmsuspended ;;
        *)
            DESTROY_STATE="unknown (virsh domstats gave no state: '$(printable "$state")')"
            warn "not destroying $DOMAIN: whether it ever ran cannot be read -- $DESTROY_STATE"
            return 4
            ;;
    esac
    if [[ "$DESTROY_STATE" != paused ]]; then
        MAY_HAVE_RUN=true
        warn "not destroying $DOMAIN: it is $DESTROY_STATE, not paused -- this script never resumed it, so something else did (or it stopped), and it may have run"
        return 2
    fi
    if [[ -n "$bad" || ! "$current" =~ ^[123456789][0123456789]*$ ]] || ((n != current)); then
        DESTROY_STATE="paused, its vCPUs' time unknown (virsh domstats gave $n vCPU time(s) for vcpu.current '$(printable "$current")'$bad)"
        warn "not destroying $DOMAIN: whether it ever ran cannot be read -- $DESTROY_STATE"
        return 4
    fi
    if ((ran > 0)); then
        MAY_HAVE_RUN=true
        DESTROY_STATE="paused, but its vCPUs have run ($ran of $n with CPU time)"
        warn "not destroying $DOMAIN: it is $DESTROY_STATE -- this script never resumed it, so something else resumed it and paused it again, and it may have run"
        return 5
    fi
    if ! out="$(virsh_ destroy "$DOMAIN" 2>&1)"; then
        warn "virsh destroy (of the paused, never resumed domain): $out"
        return 3
    fi
    DESTROYED=true
    log "destroyed $DOMAIN while still paused, its vCPUs never run, before it ran a single instruction"
}

# What the operator is told when destroy_never_resumed has destroyed the
# domain: that nothing ran, that a retry is safe, and what a repeat means.
never_ran_text() {
    printf '%s' "Nothing ran in $DOMAIN: it was destroyed while still paused, before it ran a single instruction -- no firmware, no OS, no write to the disk. A retry is safe: run the session again. If it fails the same way again, the cause is persistent -- libvirt not applying the session guard's SMBIOS strings to the started domain, for one -- and needs a fix before any session can boot"
}

# Whether process $1 (a child of this script) has ended: gone, or a zombie.
child_gone() {
    local s
    s="$(cat "/proc/$1/stat" 2>/dev/null)" || return 0
    s=${s##*) }
    [[ "${s%% *}" == Z ]]
}

# The reset watch: libvirt's event stream of this domain's resets (a reboot
# inside it, or virsh reset), read by a process of this script's own. At each
# reset it records where the report stood -- its file's inode and size -- so
# the boot after it is told by where its first line begins, not by when this
# script looked. Started before the domain; ended on every way out
# (stop_reset_watch). It ends by itself when the stream does (a libvirt
# restart; the reason is in RESET_FILE) or this script is gone.
#
# A line is taken whole: `read -t` that times out mid-line (this process
# stopped, or starved, while an event waited in the pipe) keeps what it read
# so far, and the rest is joined to it -- never filed apart, where neither
# half would be the event. And output not recognised that names a reboot at
# all is taken as a reset too: a proof is asked for rather than a reset lost.
# Each reset is recorded as "reset <inode> <size> <seconds since the epoch>".
#
# The virsh is started by this script, not by the watch (start_reset_watch),
# and the watch reads it on descriptor $1: so its pid is this script's from
# the moment it exists, and stop_reset_watch can always find and end it. A
# watch that started it itself held its pid alone until it wrote it down, and
# a signal in between left that virsh running with no one to end it (bd lorz).
reset_watch() {
    local line st wfd=$1 buf="" rc
    set +e
    # Ended by stop_reset_watch, which then ends the virsh itself.
    trap 'exit 0' TERM INT HUP
    # The maintenance lock is held by this script and the disk holder, never
    # by the watch or its virsh: inherited, its descriptor would keep the lock
    # held after this script let it go, for as long as the watch lived.
    if [[ -n "$LOCK_FD" ]]; then
        exec {LOCK_FD}>&-
    fi
    while :; do
        line=""
        IFS= read -r -t "$POLL_SECS" -u "$wfd" line
        rc=$?
        if ((rc > 128)); then
            # Timed out: what it read of an unfinished line is kept.
            buf+=$line
        else
            # A whole line -- or, at the stream's end (rc 1), what was left.
            line=$buf$line buf=""
            if [[ "$line" == *"$RESET_EVENT"* || "$line" == *reboot* ]]; then
                st="$(stat -c '%i %s' -- "$GUARD_FILE" 2>/dev/null)" || st="- 0"
                printf 'reset %s %(%s)T\n' "$st" -1 >>"$RESET_FILE"
            fi
            if [[ -n "$line" && "$line" != *"$RESET_EVENT"* ]]; then
                printf 'said %s\n' "$(printable "$line")" >>"$RESET_FILE"
            fi
            ((rc == 0)) || break
        fi
        if ! kill -0 "$$" 2>/dev/null; then
            # This script is gone without ending the virsh: no one else will.
            kill "$RESET_VIRSH_PID" 2>/dev/null
            break
        fi
    done
    # Else the stream ended: its virsh is gone, and this script reaps it.
    exit 0
}

# Start the virsh, then the watch that reads it. The virsh's pid is taken
# from $! at once; an interrupt between its start and that (the traps run
# between commands) reaches on_exit with RESET_VIRSH_STARTING still true, and
# stop_reset_watch takes it from $! there -- as on_exit does for the holder --
# if $! has moved from what it was before (RESET_VIRSH_BEFORE).
# Its pid goes in RESET_FILE too, before the domain starts: the file then
# exists for the whole session, and says which virsh it was.
start_reset_watch() {
    local wfd
    (umask 077 && : >>"$RESET_FILE") || refuse "cannot create $RESET_FILE -- nothing was booted"
    RESET_VIRSH_BEFORE=${!:-}
    RESET_VIRSH_STARTING=true
    exec {wfd}< <(
        # The maintenance lock is never the virsh's to hold (see reset_watch).
        if [[ -n "$LOCK_FD" ]]; then
            exec {LOCK_FD}>&-
        fi
        exec virsh --connect "$LIBVIRT_URI" event --domain "$DOMAIN" --event reboot --loop 2>&1
    )
    RESET_VIRSH_PID=$!
    RESET_VIRSH_STARTING=false
    # Information only: the pid this script needs is the one it holds.
    printf 'virsh %s\n' "$RESET_VIRSH_PID" >>"$RESET_FILE" || :
    reset_watch "$wfd" &
    RESET_WATCH_PID=$!
    # The watch's copy is the one read; this script's, closed, is not passed
    # on to anything it starts later.
    exec {wfd}<&-
    log "watching $DOMAIN for resets (libvirt's reboot event): a boot after one must report its guard engaged within $(format_duration "$GUARD_SECS")"
}

# Whether process $1, the reset watch's virsh, still runs: there, not a
# zombie, and still this script's child -- a pid freed once bash reaped it
# and taken by another process is not. Not by its command line: forked but
# not yet become virsh (an interrupt in that instant), it still reads as
# this script, and will run all the same.
reset_virsh_runs() {
    local st ppid
    [[ -n "$1" ]] || return 1
    { read -r st <"/proc/$1/stat"; } 2>/dev/null || return 1
    st=${st##*) }
    [[ "${st%% *}" != Z ]] || return 1
    read -r _ ppid _ <<<"$st"
    [[ "$ppid" == "$$" ]]
}

# End the reset watch, then the virsh it reads, and wait until each has --
# five seconds each at most, then killed, and waited for again. The virsh is
# this script's own child (start_reset_watch): SIGTERM from here, its time to
# end on it, then SIGKILL, and reaped. Before bd lorz the virsh was the
# watch's child, its pid known here only from RESET_FILE: killed at once, cut
# short while still ending on a loaded host; not found at all where
# remove_guard had already taken that file, or where a signal reached the
# watch before it wrote the pid down. Either way the driver went on before it
# had gone, or left it running. The watch still goes before its file
# (remove_guard): it writes there.
stop_reset_watch() {
    local i
    if [[ "$RESET_VIRSH_STARTING" == true && -z "$RESET_VIRSH_PID" && "${!:-}" != "$RESET_VIRSH_BEFORE" ]]; then
        # Interrupted between the virsh's start and taking its pid: $! is
        # it, since $! moved. Interrupted before its start, $! did not move,
        # and there is no virsh.
        RESET_VIRSH_PID=$!
    fi
    RESET_VIRSH_STARTING=false
    if [[ -n "$RESET_WATCH_PID" ]]; then
        kill "$RESET_WATCH_PID" 2>/dev/null
        for ((i = 0; i < 50; i++)); do
            child_gone "$RESET_WATCH_PID" && break
            sleep 0.1
        done
        if ! child_gone "$RESET_WATCH_PID"; then
            kill -KILL "$RESET_WATCH_PID" 2>/dev/null
        fi
        wait "$RESET_WATCH_PID" 2>/dev/null || :
        RESET_WATCH_PID=""
    fi
    [[ -n "$RESET_VIRSH_PID" ]] || return 0
    if reset_virsh_runs "$RESET_VIRSH_PID"; then
        kill "$RESET_VIRSH_PID" 2>/dev/null
        for ((i = 0; i < 50; i++)); do
            reset_virsh_runs "$RESET_VIRSH_PID" || break
            sleep 0.1
        done
        if reset_virsh_runs "$RESET_VIRSH_PID"; then
            kill -KILL "$RESET_VIRSH_PID" 2>/dev/null
            for ((i = 0; i < 50; i++)); do
                reset_virsh_runs "$RESET_VIRSH_PID" || break
                sleep 0.1
            done
        fi
    fi
    # Reaped once it has ended; never waited for while it may still run.
    if ! reset_virsh_runs "$RESET_VIRSH_PID"; then
        wait "$RESET_VIRSH_PID" 2>/dev/null || :
    fi
    RESET_VIRSH_PID=""
}

# Has the reset watch stopped? Then a reset can no longer be seen: said once,
# loudly, with what virsh last said; from here silence counts as it did
# before the watch existed (check_guard).
reset_watch_check() {
    local said
    if [[ -z "$RESET_WATCH_PID" || -n "$RESET_WATCH_DOWN" ]] || ! child_gone "$RESET_WATCH_PID"; then
        return 0
    fi
    wait "$RESET_WATCH_PID" 2>/dev/null
    RESET_WATCH_PID=""
    said="$(sed -n 's/^said //p' -- "$RESET_FILE" 2>/dev/null | tail -n 1)" || said=""
    RESET_WATCH_DOWN="libvirt's event stream ended${said:+: $said}"
    G_WATCH_DOWN_AT=$GCLOCK
    warn "THE RESET WATCH HAS STOPPED ($RESET_WATCH_DOWN): a reset of the VM can no longer be seen, so from here $(format_duration "$GUARD_SECS") without a report is taken as a boot that came without the guard"
}

# The resets the reset watch recorded ($1, its file) since the last look:
# NEW_RESETS, each as the place in the report it stood at -- or, where that
# place is not one read (the report's file was being rotated, or not there
# yet, or is gone), $2 -- and NEW_RESET_AT, when (seconds since the epoch; 0
# when not recorded: long ago, the cautious reading). A "reset" line that
# cannot be parsed is still a reset, at $2.
read_resets() {
    local rlines=() i ino size
    NEW_RESETS=() NEW_RESET_AT=()
    [[ -f "$1" ]] || return 0
    mapfile -t rlines <"$1" 2>/dev/null || return 0
    for ((i = RESET_LINES_READ; i < ${#rlines[@]}; i++)); do
        [[ "${rlines[$i]}" == reset* ]] || continue
        if [[ "${rlines[$i]}" =~ ^reset\ ([0123456789]+|-)\ ([0123456789]+)(\ ([0123456789]+))?$ ]]; then
            ino=${BASH_REMATCH[1]} size=${BASH_REMATCH[2]}
            NEW_RESET_AT+=("${BASH_REMATCH[4]:-0}")
        else
            ino=- size=0
            NEW_RESET_AT+=(0)
        fi
        if [[ "$ino" != - && -n "${R_BASES[$ino]:-}" ]]; then
            NEW_RESETS+=("$((R_BASES[$ino] + size))")
        else
            NEW_RESETS+=("$2")
        fi
    done
    RESET_LINES_READ=${#rlines[@]}
}

# The domain was started paused (afresh: --force-boot, and only once no
# managed-save image is there): read its live definition and resume it only
# if it carries the guard. Without the guard there (another define or
# session-end ran between this session's check and its start), or with no
# definition to read, it is destroyed paused -- it never ran -- and nothing
# boots. Found running instead (something else resumed it), it is never
# destroyed: an OS without its guard, it fails closed like any other.
start_guarded() {
    local out xml missing rc=0
    check_no_managed_save
    start_reset_watch
    write_guard_state "started=$(date +%s)"
    STARTED=true
    if ! out="$(virsh_ start --paused --force-boot "$DOMAIN" 2>&1)"; then
        refuse "virsh start failed: $out"
    fi
    if ! xml="$(virsh_ dumpxml "$DOMAIN" 2>&1)"; then
        missing="cannot read the started domain's definition ($xml)"
    else
        missing="$(guard_missing "$xml")"
        [[ -z "$missing" ]] || missing="the started domain does not carry the session guard (missing: $missing)"
    fi
    # From the resume on the OS may change, so a record made before it no
    # longer describes it: the time is recorded now, or nothing is resumed
    # (the domain, paused, is torn down -- it ran nothing). Not before: a
    # session that ends before this point never ran the OS, so its record
    # still describes it and a retry is admitted (bd DAS-Backup-Manager-dmxt).
    if [[ -z "$missing" ]] && ! record_session_time "$(date +%s)"; then
        missing="cannot record the start of this session ($SESSIONS_FAILURE): without it, the next session could trust a boot record made before this one"
    fi
    if [[ -n "$missing" ]]; then
        destroy_never_resumed || rc=$?
        case "$rc" in
            0) refuse "$missing -- it was destroyed while still paused, before it ran a single instruction; nothing was booted" ;;
            2 | 5)
                guard_failed "$missing, and it is $DESTROY_STATE: something other than this script resumed it" "$DESTROY_STATE"
                refuse "$missing -- it is $DESTROY_STATE: something other than this script resumed it, so it was not destroyed"
                ;;
            4) refuse "$missing -- and it was not destroyed: whether it ever ran could not be read ($DESTROY_STATE). This script never resumes it" ;;
            *) refuse "$missing -- and it could not be destroyed: it is still paused, and has run nothing (it is never resumed)" ;;
        esac
    fi
    write_guard_state "resumed=$(date +%s)"
    RESUME_ATTEMPTED=true
    VM_START=$SECONDS
    guard_watch_begin
    if ! out="$(virsh_ resume "$DOMAIN" 2>&1)"; then
        refuse "virsh resume failed: $out"
    fi
}

# ---------------------------------------------------------------------------
# Taking and giving back
# ---------------------------------------------------------------------------
take_lock() {
    local holder fd=${DAS_RECOVERY_VM_LOCK_FD:-}
    # A drive's session in a two-drive run: the run holds the lock, once,
    # and this session holds it through the run's descriptor -- which must
    # be that lock file, and held.
    if [[ -n "$fd" ]]; then
        if [[ ! "$fd" =~ ^[[:digit:]]+$ || "$(readlink -f -- "/proc/$$/fd/$fd" 2>/dev/null)" != "$(readlink -f -- "$MAINTENANCE_LOCK" 2>/dev/null)" ]]; then
            refuse "DAS_RECOVERY_VM_LOCK_FD=$fd is not an open descriptor of $MAINTENANCE_LOCK"
        fi
        if ! flock -n "$fd"; then
            refuse "DAS_RECOVERY_VM_LOCK_FD=$fd does not hold $MAINTENANCE_LOCK"
        fi
        LOCK_FD=$fd
        LOCK_INHERITED=true
        row lock "held through the two-drive run that took it ($MAINTENANCE_LOCK)"
        return 0
    fi
    if ! exec {LOCK_FD}<>"$MAINTENANCE_LOCK"; then
        LOCK_FD=""
        refuse "cannot open $MAINTENANCE_LOCK"
    fi
    # Root's alone: a lock file anyone can open is one anyone can hold (bd qab).
    if [[ -f "$MAINTENANCE_LOCK" && ! -L "$MAINTENANCE_LOCK" ]] && ! chmod 600 -- "$MAINTENANCE_LOCK"; then
        warn "cannot make $MAINTENANCE_LOCK root's alone (0600): any local user can hold it"
    fi
    if ! flock -n "$LOCK_FD"; then
        holder="$(head -n 1 -- "$MAINTENANCE_LOCK" 2>/dev/null)" || holder=""
        exec {LOCK_FD}>&-
        LOCK_FD=""
        name_lock_holder "$holder"
        refuse "the DAS maintenance lock $MAINTENANCE_LOCK is held by: $LOCK_HOLDER -- ${LOCK_HOLDER_LABEL:+end that session first ($SELF session-end $LOCK_HOLDER_LABEL), then }try again when it is free"
    fi
    write_lock_record "$$"
    row lock "held: $MAINTENANCE_LOCK -- backups and scrubs wait for this ${LOCK_JOB:-session}"
}

# The backup singleton, as take_lock takes the maintenance lock: opened <>
# (a job that does not get it must not empty the holder's record), root's
# alone, non-blocking; held -> refused naming the holder. Its record names
# this job ("<who> pid <pid>", as every holder writes it). define only.
take_singleton_lock() {
    local holder
    if ! exec {SLOCK_FD}<>"$BACKUP_LOCK"; then
        SLOCK_FD=""
        refuse "cannot open $BACKUP_LOCK"
    fi
    if [[ -f "$BACKUP_LOCK" && ! -L "$BACKUP_LOCK" ]] && ! chmod 600 -- "$BACKUP_LOCK"; then
        warn "cannot make $BACKUP_LOCK root's alone (0600): any local user can hold it"
    fi
    if ! flock -n "$SLOCK_FD"; then
        holder="$(head -n 1 -- "$BACKUP_LOCK" 2>/dev/null)" || holder=""
        exec {SLOCK_FD}>&-
        SLOCK_FD=""
        refuse "the DAS backup lock $BACKUP_LOCK is held by: ${holder:-(no holder line)} -- try again when it is free"
    fi
    if ! printf 'recovery-os VM %s pid %s\n' "${LOCK_JOB:-define}" "$$" >"$BACKUP_LOCK"; then
        warn "could not record pid $$ as the holder of $BACKUP_LOCK"
    fi
    log "took the DAS backup lock $BACKUP_LOCK: no backup starts while this ${LOCK_JOB:-define} runs"
}

# Its record emptied while still held (the next holder may write its own the
# moment it is let go), then the descriptor closed.
release_singleton_lock() {
    [[ -n "$SLOCK_FD" ]] || return 0
    if ! : >"$BACKUP_LOCK"; then
        warn "could not empty the holder record in $BACKUP_LOCK"
    fi
    exec {SLOCK_FD}>&-
    SLOCK_FD=""
    log "released the DAS backup lock"
}

# The lock's record: one line naming the session and the process that holds
# the lock (pid $1), as every holder of this lock writes it
# (indexer/src/maintenance.rs); a refused job prints it. Only while the lock
# is provably this session's. Display only: a record that cannot be written
# costs the name, never the lock.
write_lock_record() {
    # A two-drive run's record is the run's.
    [[ "$LOCK_INHERITED" != true ]] || return 0
    # $2: the session named, when it is another drive's (hand_on_lock_record);
    # a job that is no drive's session (define) names itself.
    local who="session ${2:-$LABEL}"
    [[ -n "${2:-}" || -z "$LOCK_JOB" ]] || who=$LOCK_JOB
    if ! printf 'recovery-os VM %s pid %s\n' "$who" "$1" >"$MAINTENANCE_LOCK"; then
        warn "could not record pid $1 as the holder of $MAINTENANCE_LOCK"
    fi
}

# Whether pid $1 has the maintenance lock open: a kept two-drive run's
# holders each hold it through the run's descriptor (bd qld5).
holds_lock_open() {
    local fd want
    want="$(readlink -f -- "$MAINTENANCE_LOCK")" || return 1
    for fd in "/proc/$1/fd/"*; do
        [[ "$(readlink -f -- "$fd" 2>/dev/null)" == "$want" ]] && return 0
    done
    return 1
}

# The first drive whose recorded disk holder lives and has the maintenance
# lock open, into LIVE_LABEL and LIVE_PID; 1 when there is none. $1: a holder
# record to pass over.
live_lock_holder() {
    local f REC_PID REC_DEV REC_UNIT
    LIVE_LABEL="" LIVE_PID=""
    for f in "$STATE_DIR"/*.holder; do
        [[ -e "$f" && "$f" != "${1:-}" ]] || continue
        if read_record "$f" && holder_alive "$REC_PID" "$REC_DEV" && holds_lock_open "$REC_PID"; then
            LIVE_LABEL="$(basename -- "$f" .holder)" LIVE_PID=$REC_PID
            return 0
        fi
    done
    return 1
}

# Who holds the held maintenance lock, in words, into LOCK_HOLDER: its record
# ($1, the lock file's first line) -- unless the process it names does not
# have the lock open and a kept session's disk holder does (two sessions
# kept, the recorded one's holder killed): then that session, LOCK_HOLDER_LABEL
# its drive, and what the record says beside it (bd 56lh).
name_lock_holder() {
    LOCK_HOLDER=${1:-(no holder line)} LOCK_HOLDER_LABEL=""
    if [[ "$1" =~ \ pid\ ([[:digit:]]+)$ ]] && holds_lock_open "${BASH_REMATCH[1]}"; then
        return 0
    fi
    if live_lock_holder; then
        LOCK_HOLDER_LABEL=$LIVE_LABEL
        LOCK_HOLDER="recovery-os VM session $LIVE_LABEL pid $LIVE_PID"
        if [[ -n "$1" ]]; then
            LOCK_HOLDER+=" (its record names '$1', which does not hold it)"
        else
            LOCK_HOLDER+=" (its record is empty)"
        fi
    fi
}

# The record as this session's holder is about to let the lock go: another
# drive's live holder that has it open holds it on, so the record names that
# session; with none, it is emptied (bd qld5: two kept sessions, the first
# one ended left an empty record on a lock still held). Same rule as
# clear_lock_record: only while the lock is provably this session's.
hand_on_lock_record() {
    [[ "$LOCK_INHERITED" != true ]] || return 0
    if live_lock_holder "$HOLDER_FILE"; then
        write_lock_record "$LIVE_PID" "$LIVE_LABEL"
        return 0
    fi
    clear_lock_record
}

# Empty the lock's holder record. Only while the lock is provably this
# session's -- this script holds it, or this session's holder still runs --
# so the record of whoever takes it next is never erased.
clear_lock_record() {
    [[ "$LOCK_INHERITED" != true ]] || return 0
    if ! : >"$MAINTENANCE_LOCK"; then
        warn "could not empty the holder record in $MAINTENANCE_LOCK"
    fi
}

release_lock() {
    if [[ -n "$LOCK_FD" ]]; then
        # Emptied while still held: once released, the next holder may
        # already have written its own.
        clear_lock_record
        exec {LOCK_FD}>&-
        LOCK_FD=""
        if [[ "$LOCK_INHERITED" == true ]]; then
            log "let go of this drive's hold on the DAS maintenance lock (the two-drive run still holds it)"
        else
            log "released the DAS maintenance lock"
        fi
    fi
}

# Start the holder. 0 once it has announced its claim -- HOLDER_PID is then
# the pid its held line names; 1 with HOLDER_FAILURE set when it has not --
# then nothing of it is left running, unless it will not even stop
# (HOLDER_PID still set).
start_holder() {
    local i line="" why rc=0 started held_pid="" unit
    unit="$HOLDER_UNIT_PREFIX-$LABEL"
    HOLDER_STARTS=$((HOLDER_STARTS + 1))
    if ((HOLDER_STARTS > 1)); then
        # A replacement: the scope of the holder it replaces may linger a moment.
        unit+="-$HOLDER_STARTS"
    fi
    HOLDER_UNIT="$unit.scope"
    (umask 077 && : >"$HOLDER_OUT" && : >"$HOLDER_ERR")
    HOLDER_STARTING=true
    # A session of its own (setsid): Ctrl-C or a hangup in this terminal must
    # not end the claim. A scope of its own (systemd-run --scope, in
    # system.slice): ending the operator's login session or user manager
    # must not end it either. --scope runs the command in place -- the same
    # process, so it inherits LOCK_FD, on purpose: the lock lives as long as
    # the claim does. --expand-environment=no: the command line is used as
    # written. Started in /, so a long-lived holder pins no directory.
    (cd / && exec setsid systemd-run --scope --unit="$unit" --quiet --expand-environment=no \
        -- "$BTRDASD_BIN" recovery-os hold-disk --device "$DISK") \
        </dev/null >"$HOLDER_OUT" 2>"$HOLDER_ERR" &
    started=$!
    HOLDER_PID=$started
    HOLDER_STARTING=false
    write_record "$HOLDER_PID"
    for ((i = 0; i < HOLDER_START_TICKS; i++)); do
        if IFS= read -r line <"$HOLDER_OUT" && [[ -n "$line" ]]; then
            break
        fi
        if ! kill -0 "$started" 2>/dev/null; then
            # One more look: it may have announced just before it ended.
            IFS= read -r line <"$HOLDER_OUT" || :
            break
        fi
        sleep 0.1
    done
    # The holder is the process its line names -- with --scope the pid
    # started, but nothing is assumed: a runner that forks leaves its own.
    if [[ "$line" =~ $HELD_RE && "${BASH_REMATCH[1]}" == "$DISK" ]]; then
        held_pid=${BASH_REMATCH[2]}
    fi
    if [[ -n "$held_pid" ]] && holder_alive "$held_pid" "$DISK"; then
        HOLDER_PID=$held_pid
        write_record "$HOLDER_PID"
        record_lock_holder
        log "holding $DISK exclusively (holder pid $HOLDER_PID, $HOLDER_UNIT): nothing on this host can mount it now"
        return 0
    fi
    stop_holder "$started" "$DISK" || :
    if kill -0 "$started" 2>/dev/null; then
        HOLDER_FAILURE="it did not announce a hold within $((HOLDER_START_TICKS / 10))s and will not stop (pid $started)"
        return 1
    fi
    wait "$started" 2>/dev/null || rc=$?
    why="$(cat -- "$HOLDER_ERR" 2>/dev/null)" || why=""
    HOLDER_PID=""
    rm -f -- "${HOLDER_FILE:?}"
    HOLDER_FAILURE="holder exit $rc: ${why:-${line:-no answer}}"
    return 1
}

# Point the lock's record at the holder: it holds the lock for as long as
# the claim lasts and outlives this script, so it is the process a reader
# must find running -- frb's readers name a holder whose recorded pid has
# gone "no longer running". Only while this script holds the lock.
record_lock_holder() {
    if [[ -n "$LOCK_FD" ]]; then
        write_lock_record "$HOLDER_PID"
    fi
}

# The claim must last as long as the VM may use the disk. A holder that died
# (killed, out of memory) is replaced at once: the VM's own open is not
# exclusive, so a new claim succeeds -- unless something on the host has
# mounted the drive meanwhile, which is then said as loudly as it deserves.
keep_claim() {
    local old=$HOLDER_PID rc=0 now
    # A USB disk that re-enumerated is another device now: the claim, and
    # the VM's own open, are on the old one, which is gone.
    now="$(readlink -f -- "$DISK" 2>/dev/null)" || now=""
    [[ -e "$DISK" ]] || now=""
    if [[ "$REENUMERATED" != true && "$now" != "$DISK_DEV" ]]; then
        REENUMERATED=true
        warn "$DISK now leads to ${now:-nothing}, not $DISK_DEV: the drive re-enumerated during the session, and the claim is on the old device. The recovery OS has most likely lost its disk; the maintenance lock still keeps this project's jobs off the drive"
    fi
    if holder_alive "$HOLDER_PID" "$DISK"; then
        return 0
    fi
    # A holder found gone is one loss; trying again after a failed claim is not.
    if [[ -n "$old" ]]; then
        wait "$old" 2>/dev/null || rc=$?
        HOLDER_LOSSES=$((HOLDER_LOSSES + 1))
        HOLDER_PID=""
        warn "the disk holder (pid $old, status $rc) is gone while the recovery OS may use $DISK -- claiming it again"
    fi
    if start_holder; then
        if [[ "$CLAIM_GAP" == true ]]; then
            warn "claimed $DISK again (holder pid $HOLDER_PID); until now nothing kept this host off it"
        fi
        CLAIM_GAP=false
        return 0
    fi
    # No holder: this process alone holds the lock now, so the record names it.
    if [[ -n "$LOCK_FD" ]]; then
        write_lock_record "$$"
    fi
    if [[ "$CLAIM_GAP" != true ]]; then
        CLAIM_GAP=true
        warn "COULD NOT CLAIM $DISK AGAIN ($HOLDER_FAILURE). If that is 'in use', something on this host has mounted the drive WHILE THE VM USES IT: unmount it at once. Until the recovery OS is off, only this script (pid $$) still holds the maintenance lock -- do not stop it. It tries again at every check."
    fi
    return 1
}

attach_disk() {
    local out order=${1:-1}
    (umask 077 && disk_xml "$DISK" "$order" >"$DISK_XML_FILE")
    # Set first: if the attach half-happens, the cleanup must look.
    ATTACHED=true
    if ! out="$(virsh_ attach-device "$DOMAIN" "$DISK_XML_FILE" --config 2>&1)"; then
        refuse "attaching $DISK to $DOMAIN failed: $out"
    fi
    if ! disk_in_definition "$DISK"; then
        refuse "virsh attached $DISK, but $DOMAIN's definition does not list it"
    fi
    log "attached $DISK to $DOMAIN: SATA disk sda, boot order $order, cache=none"
}

# Give the disk back: detach, stop the holder, rescan, check, release. Each
# step only once the one before it is proven. Returns 1, with
# RETURN_FAILURE set, leaving the claim and the lock in place, when the disk
# cannot be proven out of the domain or the holder will not stop.
return_disk() {
    local out rc=0 said cleared=false
    # Before the guard goes: that defines the domain again.
    detach_package
    if [[ "$ATTACHED" == true ]]; then
        if ! out="$(virsh_ detach-disk "$DOMAIN" "$DISK" --config 2>&1)"; then
            warn "virsh detach-disk: $out"
        fi
        # The definition decides, not virsh's exit status.
        if disk_in_definition "$DISK"; then
            RETURN_FAILURE="$DISK is still in $DOMAIN's definition after detaching it"
            return 1
        fi
        ATTACHED=false
        log "detached $DISK from $DOMAIN"
    fi
    # The disk is out, so the definition can be the template's again. While
    # the claim and the lock still hold: no other session defines meanwhile.
    if [[ "$GUARDED" == true ]]; then
        remove_guard || :
    fi
    detach_package last
    if [[ -n "$HOLDER_PID" ]]; then
        # session-end: this script holds no lock of its own, but a live
        # holder holds this session's, so the record in it is this session's.
        # Handed on (or emptied) before the holder goes: once it has, the
        # lock may be someone else's.
        if [[ -z "$LOCK_FD" ]] && holder_alive "$HOLDER_PID" "$DISK"; then
            hand_on_lock_record
            cleared=true
        fi
        if ! stop_holder "$HOLDER_PID" "$DISK"; then
            # It stays, and so does the lock it holds: name it again.
            if [[ "$cleared" == true ]]; then
                write_lock_record "$HOLDER_PID"
            fi
            RETURN_FAILURE="the disk holder (pid $HOLDER_PID) did not exit within $((HOLDER_STOP_TICKS / 10))s of SIGTERM"
            return 1
        fi
        # Its exit status, when this shell started it (127 when it did not).
        wait "$HOLDER_PID" 2>/dev/null || rc=$?
        said="$(cat -- "$HOLDER_ERR" 2>/dev/null)" || said=""
        if [[ "$HOLDER_SIGNALLED" != true ]]; then
            warn "the disk holder (pid $HOLDER_PID) had already exited${said:+: $said}"
            HOLDER_RESULT="the holder had already exited"
        elif ((rc == 0 || rc == 127)); then
            log "stopped the disk holder (pid $HOLDER_PID)${said:+: $said}"
            HOLDER_RESULT="holder stopped"
        else
            warn "the disk holder (pid $HOLDER_PID) exited with status $rc${said:+: $said}"
            HOLDER_RESULT="holder stopped (exit status $rc)"
        fi
        HOLDER_PID=""
    fi
    if [[ "$STARTED" == true ]]; then
        rescan_disk
        check_left_unmounted
    fi
    # Only an OS that was resumed can have changed (bd DAS-Backup-Manager-dmxt):
    # one started paused and torn down, or never started, ran nothing, and its
    # record still describes it.
    if [[ "$RESUME_ATTEMPTED" == true ]]; then
        if [[ -z "$SESSIONS_FILE" ]]; then
            warn "no place to record the end of this session (the boot record was never resolved)"
        elif ! record_session_time "$(date +%s)"; then
            warn "could not record the end of this session ($SESSIONS_FAILURE); its start is recorded, so the next session waits for a new boot record all the same"
        fi
    fi
    stop_console_bridge
    if [[ "$EGRESS_OWNED" == true ]]; then
        egress_remove
    fi
    release_lock
    check_lock_let_go
    # Each of these is "" until a drive's label is resolved; an unset one has nothing to remove.
    local rec
    for rec in "$HOLDER_FILE" "$HOLDER_OUT" "$HOLDER_ERR" "$DISK_XML_FILE"; do
        [[ -z "$rec" ]] || rm -f -- "${rec:?}"
    done
    return 0
}

# After a holder start that failed, whatever that start left running has the
# lock's descriptor and would hold the lock with it -- and backups and scrubs
# would wait for a process nobody knows about. So once the lock is let go,
# look: a job that names itself in the record is a legitimate taker (given a
# moment to write it); anything else is said as loudly as it deserves.
check_lock_let_go() {
    local i first
    if [[ -z "$HOLDER_FAILURE" || -n "$LOCK_FD" || "$LOCK_INHERITED" == true ]]; then
        return 0
    fi
    for ((i = 0; i < 10; i++)); do
        if (flock -n 9) 9<"$MAINTENANCE_LOCK"; then
            return 0
        fi
        first="$(head -n 1 -- "$MAINTENANCE_LOCK" 2>/dev/null)" || first=""
        if [[ -n "$first" && "$first" != "recovery-os VM session $LABEL pid "* ]]; then
            log "the DAS maintenance lock was taken at once by: $first"
            return 0
        fi
        sleep 0.1
    done
    warn "THE MAINTENANCE LOCK IS STILL HELD after this session let it go, by no job that names itself: something left behind by the failed holder start may hold it, and backups and scrubs will wait for it. See who has it open: fuser -v $MAINTENANCE_LOCK"
}

# Another kernel wrote this filesystem: have the host's btrfs read it anew.
rescan_disk() {
    local part out
    part="$(partition_path "$DISK" 2)"
    if [[ ! -e "$part" ]]; then
        warn "$part does not exist -- no btrfs device scan"
        SCAN_RESULT="not done: $part does not exist"
        return 0
    fi
    if captured out btrfs device scan "$part"; then
        log "btrfs device scan $part: ${out:-done}"
        SCAN_RESULT="done ($part)"
    else
        warn "btrfs device scan $part failed: $out"
        SCAN_RESULT="FAILED: $out"
    fi
}

# One device's mount state as the summary says it. Prints only that: the
# warnings go to stderr.
mount_state_of() {
    local mounted
    if ! mounted="$(mounted_partitions "$1")"; then
        warn "cannot list the mounts of $1"
        printf 'unknown: lsblk failed\n'
    elif [[ -n "$mounted" ]]; then
        warn "after the session $1 is mounted: $mounted"
        printf 'MOUNTED: %s\n' "$mounted"
    else
        printf 'no partition mounted\n'
    fi
}

check_left_unmounted() {
    local now
    if [[ "$REENUMERATED" != true ]]; then
        MOUNT_RESULT="$(mount_state_of "$DISK_DEV")"
        return 0
    fi
    # The drive came back under another name, and its old one may be another
    # drive's by now: look at both, and say which is which.
    MOUNT_RESULT="$(mount_state_of "$DISK_DEV") (old device $DISK_DEV)"
    now="$(readlink -f -- "$DISK" 2>/dev/null)" || now=""
    [[ -e "$DISK" ]] || now=""
    if [[ -z "$now" ]]; then
        MOUNT_RESULT+="; $DISK leads nowhere now"
    elif [[ "$now" != "$DISK_DEV" ]]; then
        MOUNT_RESULT+="; $(mount_state_of "$now") (current device $now)"
    fi
}

# The one place a recovery OS that may have run is offered a `virsh destroy`
# (bd DAS-Backup-Manager-0zm, the operator's ruling): the facts, the
# trade-off, and the command as the operator's own choice -- never on a clock,
# never by this script. $1: what running on means here.
force_off_choice() {
    local asked=""
    if ((SHUTDOWN_ASKED > 0)); then
        asked="It was asked to shut down $(count_of "$SHUTDOWN_ASKED" time) over $(format_duration "$SHUTDOWN_SECS") (ACPI), and has not gone. "
    fi
    cat >&2 <<EOF
     ${asked}Forcing it off is your choice to make, and this script never
     makes it: on one side, $1; on the other, an update in it cut short
     (whatever it was writing, half written). If you choose to:
       virsh --connect $LIBVIRT_URI destroy $DOMAIN
EOF
}

# The session is left running ($1 why, $2 the domain's state): what the
# guard is, first, then what keeps the disk, then how to finish.
keep_session() {
    local never_ran=false paused_tried=false last="" how
    # Paused, never resumed by this script, and not found resumed by anything
    # else: it has run nothing.
    if [[ "$RESUME_ATTEMPTED" == false && "$MAY_HAVE_RUN" != true && "$2" == paused ]]; then
        never_ran=true
    elif [[ "$2" == paused ]]; then
        paused_tried=true
    fi
    warn "leaving the session in place: $1"
    # What is left must be a live holder: it is what keeps both the claim and
    # the lock once this script has exited.
    if ! keep_claim; then
        warn "ONCE THIS SCRIPT EXITS NOTHING KEEPS THE HOST OFF $DISK: end the recovery OS now (see below), then run $SELF session-end $LABEL"
    fi
    # What the guard is, first: whether this OS may run btrbk decides what
    # the operator does next.
    if [[ "$never_ran" == true ]]; then
        warn "$DOMAIN was started paused and never resumed: it has not run a single instruction, so nothing -- guarded or not -- has booted"
    elif [[ "$GUARD_FAILED" == true ]]; then
        warn "THE RECOVERY OS IS RUNNING WITHOUT A CONFIRMED SESSION GUARD (${GUARD_RESULT#NOT confirmed: }): btrbk may run in it, against the backups on $DISK"
    elif [[ "$PROOF_WHY" == reset ]]; then
        # The live rule's own answer: a boot after a reset has to prove itself,
        # and this one has not yet -- whatever the boots before it said.
        warn "THE BOOT AFTER THE RESET HAS NOT BEEN JUDGED: the recovery OS was reset, and no boot after that has reported its guard engaged yet (it has until $(format_duration "$GUARD_SECS") after the reset, not counting time paused). Judge it first: $SELF status -- it reads the resets this script saw -- and until it says engaged, treat the recovery OS as unguarded"
    elif [[ "$GUARD_CONFIRMED" == true ]]; then
        if ((G_LAST_LINE <= GCLOCK)); then
            last="; its last report $(format_duration $((GCLOCK - G_LAST_LINE))) ago, it reports every minute"
        fi
        log "the session guard is engaged ($GUARD_EXPECT$last): btrbk cannot run in the recovery OS. From here nothing watches it but $SELF status, which judges its report again -- NOT engaged means a boot came without it -- and which also counts $(format_duration "$GUARD_SECS") of silence as NOT confirmed, since it cannot see a reset made after this script ended: it cannot tell a reporter that stopped from a boot that came without the guard"
        if [[ "$SILENT" == true ]]; then
            warn "$(silence_text $((GCLOCK - G_LAST_LINE)))"
        fi
    else
        warn "THE SESSION GUARD HAS NOT BEEN JUDGED: its report lands in $GUARD_FILE. Judge it first: $SELF status -- until it says engaged, treat the recovery OS as unguarded"
    fi
    cat >&2 <<EOF
The recovery OS keeps $DISK:
  - the disk holder (pid ${HOLDER_PID:-unknown}) still claims it, so nothing on
    this host can mount any partition of it;
  - it still holds $MAINTENANCE_LOCK, so backups and scrubs wait
    and the other jobs that mount targets defer.
Never 'systemctl stop' ${HOLDER_UNIT:-the scope of the holder}: that ends the claim and the lock
at once, and with this script gone nothing takes them again.
The egress rule (if one is in place) and a console bridge stay too:
session-end takes them out.
Nothing was detached and nothing was destroyed. To finish:
EOF
    if [[ "$never_ran" == true ]]; then
        cat >&2 <<EOF
  1. Check it is still paused, and that its vCPUs have never run -- only then
     has it run nothing:
       virsh --connect $LIBVIRT_URI domstats --state --vcpu $DOMAIN
     (must say state.state=3, and vcpu.N.time=0 for every vCPU)
     So: tear it down, nothing is cut short:
       virsh --connect $LIBVIRT_URI destroy $DOMAIN
     Anything else: something other than this script resumed it, and it may
     be running (or have run) without the guard -- judge it: $SELF status
  2. Then run:          $SELF session-end $LABEL
EOF
    elif [[ "$paused_tried" == true ]]; then
        how="after a resume was tried"
        if [[ "$RESUME_ATTEMPTED" != true ]]; then
            how="and its vCPUs have run: something other than this script resumed it"
        fi
        cat >&2 <<EOF
  It is paused, $how: it may have run, and a paused guest
  runs nothing -- not even a power-off asked from its console. Either:
  1. Resume it, judge the guard, and shut it down from inside its VM (the drive stays on):
       virsh --connect $LIBVIRT_URI resume $DOMAIN
       $SELF status
       virt-viewer --connect $LIBVIRT_URI --attach $DOMAIN
  2. Or end it where it stands:
EOF
        force_off_choice "a paused recovery OS that may have run, holding $DISK and the lock"
        cat >&2 <<EOF
  3. Then run:          $SELF session-end $LABEL
EOF
    elif [[ "$GUARD_CONFIRMED" == true && "$GUARD_FAILED" != true && -z "$PROOF_WHY" ]]; then
        cat >&2 <<EOF
  1. Open the console:  virt-viewer --connect $LIBVIRT_URI --attach $DOMAIN
     Let the update finish, then shut the recovery OS down from inside its VM
     (Shut Down in its menu, or systemctl poweroff there); the drive stays on.
  2. Then run:          $SELF session-end $LABEL
  Only if it has hung:
EOF
        force_off_choice "a hung recovery OS that keeps $DISK and the lock"
    else
        if [[ "$GUARD_FAILED" != true ]]; then
            cat >&2 <<EOF
  0. Judge the guard first:  $SELF status
     engaged: let the update finish, shut it down from inside its VM, then step 3.
     Anything else: steps 1 to 3.
EOF
        fi
        cat >&2 <<EOF
  1. Shut it down now: open the console (virt-viewer --connect $LIBVIRT_URI
     --attach $DOMAIN) and run systemctl poweroff there (the drive stays on).
  2. If it does not go:
EOF
        force_off_choice "a recovery OS without a confirmed session guard, running beside the backups on $DISK"
        cat >&2 <<EOF
  3. Then run:          $SELF session-end $LABEL
     It reads the guard's report before anything is removed, and says what it found.
EOF
    fi
}

keep_after_failure() {
    warn "could not give $DISK back completely: $RETURN_FAILURE"
    if [[ -n "$HOLDER_PID" ]] && holder_alive "$HOLDER_PID" "$DISK"; then
        cat >&2 <<EOF
For safety the claim and the lock stay where they are: the disk holder
(pid $HOLDER_PID) still claims $DISK and still holds
$MAINTENANCE_LOCK. Check '$SELF status', put right what failed, then run:
  $SELF session-end $LABEL
EOF
    elif [[ -n "$LOCK_FD" ]]; then
        cat >&2 <<EOF
Nothing more is undone, but the claim is gone: no disk holder runs. This
process still holds $MAINTENANCE_LOCK, and the lock ends with it.
Do not mount $DISK. Check '$SELF status', put right what failed, then run:
  $SELF session-end $LABEL
EOF
    else
        cat >&2 <<EOF
Nothing more is undone, but the claim is gone: no disk holder runs, and with
it went this session's hold on $MAINTENANCE_LOCK. Do not mount $DISK.
Check '$SELF status', put right what failed, then run this again.
EOF
    fi
}

# ---------------------------------------------------------------------------
# The egress rule (decision 5 of 2026-10-07, bd DAS-Backup-Manager-8249)
# ---------------------------------------------------------------------------
# The VM's traffic leaves through libvirt's NAT, and so follows the host's
# default route: through a VPN exit node when one is up (Tailscale's
# `lookup 52` at priority 5270), where a full update crawled at ~0.1 MB/s on
# 2026-10-07. A policy rule above it sends the VM's subnet -- and nothing
# else -- by the main table, direct. It is put in place before the domain
# starts and taken out when the disk is given back, on every way out that
# gives it back; a session left running (exit 3) leaves it, and session-end
# takes it out. Its subnet is in EGRESS_FILE while it is this script's.

# The subnet of libvirt's network LIBVIRT_NETWORK ("192.168.122.0/24") into
# EGRESS_SUBNET; 1, with EGRESS_FAILURE set, when it cannot be read: exactly
# one IPv4 address with a netmask or prefix is required.
network_subnet() {
    local xml line addr="" bits="" n=0 mask o a b c d m i net=""
    EGRESS_FAILURE=""
    if ! xml="$(virsh_ net-dumpxml "$LIBVIRT_NETWORK" 2>&1)"; then
        EGRESS_FAILURE="cannot read libvirt's network '$LIBVIRT_NETWORK': $(printable "$xml")"
        return 1
    fi
    while IFS= read -r line; do
        [[ "$line" == *"<ip "* ]] || continue
        [[ "$line" != *"family='ipv6'"* && "$line" != *'family="ipv6"'* ]] || continue
        n=$((n + 1))
        if [[ "$line" =~ $NET_ADDR_RE ]]; then addr=${BASH_REMATCH[1]}; fi
        if [[ "$line" =~ $NET_PREFIX_RE ]]; then
            bits=${BASH_REMATCH[1]}
        elif [[ "$line" =~ $NET_MASK_RE ]]; then
            mask=${BASH_REMATCH[1]} bits=0
            IFS=. read -r a b c d <<<"$mask"
            for o in "$a" "$b" "$c" "$d"; do
                for ((i = 7; i >= 0; i--)); do
                    if (((o >> i) & 1)); then bits=$((bits + 1)); fi
                done
            done
        fi
    done <<<"$xml"
    if ((n != 1)) || [[ ! "$addr" =~ $IPV4_RE || ! "$bits" =~ ^[[:digit:]]+$ ]] || ((bits < 8 || bits > 30)); then
        EGRESS_FAILURE="libvirt's network '$LIBVIRT_NETWORK' does not have exactly one IPv4 address with a netmask ($n found; address '${addr}', prefix '${bits}')"
        return 1
    fi
    IFS=. read -r a b c d <<<"$addr"
    m=$(((0xffffffff << (32 - bits)) & 0xffffffff))
    i=$((((a << 24) | (b << 16) | (c << 8) | d) & m))
    net="$(((i >> 24) & 255)).$(((i >> 16) & 255)).$(((i >> 8) & 255)).$((i & 255))"
    EGRESS_SUBNET="$net/$bits"
}

# How many rules "from EGRESS_SUBNET lookup main" are at EGRESS_PRIORITY now
# (ip -j: never a match on text); 1, with EGRESS_FAILURE set, when that cannot
# be read.
egress_rule_count() {
    local out
    if ! out="$(ip -j rule show priority "$EGRESS_PRIORITY" 2>&1)"; then
        EGRESS_FAILURE="ip rule show failed: $(printable "$out")"
        return 1
    fi
    if ! EGRESS_COUNT="$(jq --arg src "${EGRESS_SUBNET%/*}" --argjson len "${EGRESS_SUBNET#*/}" \
        '[.[] | select(.src == $src and .srclen == $len and .table == "main")] | length' <<<"${out:-[]}" 2>&1)" ||
        [[ ! "$EGRESS_COUNT" =~ ^[[:digit:]]+$ ]]; then
        EGRESS_FAILURE="cannot read ip's rules: $(printable "$EGRESS_COUNT")"
        return 1
    fi
}

# Put the rule in place, or take over one that is there (left by a session
# that did not finish; the maintenance lock says none is running): either way
# this process takes it out again. Refuses when it cannot be proven in place.
egress_add() {
    local out
    if [[ "$TEST_HATCH" == true && -n "${DAS_RECOVERY_VM_TEST_NO_EGRESS_RULE:-}" ]]; then
        warn "TEST (DAS_RECOVERY_VM_TEST_NO_EGRESS_RULE): no egress rule -- the VM's traffic follows the host's default route"
        EGRESS_RESULT="not put in place (test)"
        return 0
    fi
    network_subnet || refuse "$EGRESS_FAILURE -- the VM's traffic cannot be routed direct; nothing was booted"
    egress_rule_count || refuse "$EGRESS_FAILURE -- nothing was booted"
    # Owned, and noted, before the add: a signal (or a refusal) between the
    # add and this would leave the rule in place with nothing to take it
    # out. egress_remove takes a rule that never came out as already gone.
    EGRESS_OWNED=true
    if ! (umask 077 && printf '%s\n' "$EGRESS_SUBNET" >"$EGRESS_FILE"); then
        warn "could not note the egress rule in $EGRESS_FILE: if this session is left running, take it out by hand: ip rule del from $EGRESS_SUBNET lookup main priority $EGRESS_PRIORITY"
    fi
    if ((EGRESS_COUNT > 0)); then
        warn "the egress rule (from $EGRESS_SUBNET lookup main priority $EGRESS_PRIORITY) is already in place, left by a session that did not finish: this session takes it over and takes it out at the end"
    else
        if ! out="$(ip rule add from "$EGRESS_SUBNET" lookup main priority "$EGRESS_PRIORITY" 2>&1)"; then
            refuse "cannot put the egress rule in place (ip rule add from $EGRESS_SUBNET lookup main priority $EGRESS_PRIORITY: $(printable "$out")) -- nothing was booted"
        fi
        egress_rule_count || refuse "$EGRESS_FAILURE -- nothing was booted"
        ((EGRESS_COUNT > 0)) || refuse "ip rule add succeeded, but no rule from $EGRESS_SUBNET is at priority $EGRESS_PRIORITY -- nothing was booted"
    fi
    EGRESS_RESULT="in place (from $EGRESS_SUBNET lookup main priority $EGRESS_PRIORITY)"
    row egress "$EGRESS_SUBNET direct (ip rule priority $EGRESS_PRIORITY, above a VPN exit node's)"
}

# Take the rule out, every copy of it, and prove it gone. A rule that stays
# is said (exit 5): it routes only the VMs' subnet, but it was not meant to
# outlive the session.
egress_remove() {
    local out i
    if [[ -z "$EGRESS_SUBNET" ]] && ! EGRESS_SUBNET="$(head -n 1 -- "$EGRESS_FILE" 2>/dev/null)"; then
        EGRESS_SUBNET=""
    fi
    if [[ ! "$EGRESS_SUBNET" =~ ^[[:digit:].]+/[[:digit:]]+$ ]]; then
        EGRESS_RESULT="NOT taken out: which subnet it routes is not known ($EGRESS_FILE)"
        warn "the egress rule: $EGRESS_RESULT -- see: ip rule show priority $EGRESS_PRIORITY"
        return 0
    fi
    for ((i = 0; i < 5; i++)); do
        if ! egress_rule_count; then
            break
        fi
        if ((EGRESS_COUNT == 0)); then
            EGRESS_OWNED=false
            rm -f -- "${EGRESS_FILE:?}"
            EGRESS_RESULT="taken out"
            log "egress: took the rule for $EGRESS_SUBNET out (priority $EGRESS_PRIORITY)"
            return 0
        fi
        out="$(ip rule del from "$EGRESS_SUBNET" lookup main priority "$EGRESS_PRIORITY" 2>&1)" || EGRESS_FAILURE="ip rule del: $(printable "$out")"
    done
    EGRESS_RESULT="NOT taken out (${EGRESS_FAILURE:-it is still there}): ip rule del from $EGRESS_SUBNET lookup main priority $EGRESS_PRIORITY"
    warn "the egress rule: $EGRESS_RESULT"
}

# Whether any recovery drive's domain other than this one ($DOMAIN) is not
# shut off -- it may still need the rule. Unreadable is "yes".
other_domain_running() {
    local label state
    for label in "${TARGET_LABELS[@]}"; do
        [[ "${T_ROLE[$label]}" == mirror && "$DOMAIN_BASE-$label" != "$DOMAIN" ]] || continue
        # Not defined: nothing of it runs.
        virsh_ dominfo "$DOMAIN_BASE-$label" >/dev/null 2>&1 || continue
        state="$(virsh_ domstate "$DOMAIN_BASE-$label" 2>&1)" || return 0
        [[ "$state" == "shut off" ]] || return 0
    done
    return 1
}

# The rule, as status says it.
egress_report() {
    local subnet="" rules count
    subnet="$(head -n 1 -- "$EGRESS_FILE" 2>/dev/null)" || subnet=""
    if [[ -z "$subnet" ]]; then
        printf 'none noted\n'
        return 0
    fi
    # ip failing is "unknown", never 0: a count it did not read is no count.
    if captured rules ip rule show priority "$EGRESS_PRIORITY"; then
        count="$(grep -cF "from $subnet lookup main" <<<"$rules")" || :
    else
        count="unknown (ip rule show failed: $(printable "$rules"))"
    fi
    printf 'noted for %s (priority %s); in place now: %s\n' "$subnet" "$EGRESS_PRIORITY" "$count"
}

# ---------------------------------------------------------------------------
# The console bridge (decision 2 of 2026-10-04, bd DAS-Backup-Manager-8249)
# ---------------------------------------------------------------------------
# For a running session only: the domain's VNC, which libvirt keeps on a
# root-only socket, offered through a socket of its own that only one user
# can open (0600, that user's, in a fresh 0711 directory of root's), for
# one connection: socat accepts once and ends when it closes. Removed when the
# disk is given back. No libvirt group, no ACL is changed.

# End the bridge this drive's record names, and remove its directory.
stop_console_bridge() {
    local pid="" dir="" i
    [[ -n "$CONSOLE_FILE" && -e "$CONSOLE_FILE" ]] || return 0
    { IFS= read -r pid && IFS= read -r dir; } <"$CONSOLE_FILE" 2>/dev/null || :
    if [[ "$pid" =~ ^[[:digit:]]+$ && -n "$dir" ]] &&
        [[ "$(tr '\0' ' ' 2>/dev/null <"/proc/$pid/cmdline")" == *"socat"*"$dir/"* ]]; then
        kill "$pid" 2>/dev/null || :
        for ((i = 0; i < 50; i++)); do
            [[ -d "/proc/$pid" ]] || break
            sleep 0.1
        done
        kill -KILL "$pid" 2>/dev/null || :
    fi
    if [[ "$dir" == "$STATE_DIR/console-$LABEL-"* && "$dir" != *..* ]]; then
        local dir_err="${dir:?}.err"
        rm -rf -- "${dir:?}" "${dir_err:?}"
    fi
    rm -f -- "${CONSOLE_FILE:?}"
    log "console bridge for $LABEL removed"
}

cmd_console_socket() {
    local uid=$2 pw gid state xml vnc="" line dir sock pid i st dst
    require_root
    command -v socat >/dev/null || refuse "socat is not installed: the console bridge is a socat between two sockets (Arch: pacman -S socat)"
    if [[ ! "$uid" =~ ^[[:digit:]]+$ ]]; then
        refuse "'$uid' is not a numeric user id"
    fi
    pw="$(getent passwd "$uid")" || refuse "no user has the id $uid"
    IFS=: read -r _ _ _ gid _ <<<"$pw"
    load_targets
    resolve_label "$1"
    LOG_TO_STDERR=true
    if [[ ! -e "$HOLDER_FILE" ]] || ! read_record "$HOLDER_FILE" || ! holder_alive "$REC_PID" "$REC_DEV"; then
        refuse "no session of $LABEL is running (no live disk holder): a console bridge is only for a running session"
    fi
    state="$(current_state)"
    [[ "$state" == running ]] || refuse "$DOMAIN is $state -- a console bridge needs it running"
    xml="$(virsh_ dumpxml "$DOMAIN" 2>&1)" || refuse "cannot read $DOMAIN's live definition: $(printable "$xml")"
    while IFS= read -r line; do
        if [[ "$line" == *"<graphics type='vnc'"* && "$line" =~ $VNC_SOCKET_RE ]]; then
            vnc=${BASH_REMATCH[1]}
        fi
    done <<<"$xml"
    [[ -n "$vnc" ]] || refuse "$DOMAIN's live definition names no VNC socket"
    check_path_chars "$vnc"
    [[ -S "$TEST_ROOT$vnc" ]] || refuse "$vnc is not a socket"
    # One bridge per drive: a new one replaces the old.
    stop_console_bridge
    make_state_dir || refuse "cannot create $STATE_DIR"
    dir="$(mktemp -d -- "$STATE_DIR/console-$LABEL-XXXXXXXXXXXX")" || refuse "cannot create a directory for the bridge under $STATE_DIR"
    # The directory stays root's (0711: passed through, not listed, written
    # by root only); only the socket is the user's. A directory of the user's
    # would let them put a symlink where socat applies user= and mode= by
    # path, and have root chown whatever it names.
    if ! chmod 0711 -- "$dir"; then
        rm -rf -- "${dir:?}"
        refuse "cannot set the mode of $dir"
    fi
    sock="$dir/vnc.sock"
    # Its own session, out of this command's: the caller reads this command's
    # output to its end, which must not wait for the bridge.
    setsid socat "UNIX-LISTEN:$sock,mode=600,user=$uid,group=$gid,unlink-early" "UNIX-CONNECT:$TEST_ROOT$vnc" \
        </dev/null >/dev/null 2>"$dir.err" &
    pid=$!
    if ! (umask 077 && printf '%s\n%s\n' "$pid" "$dir" >"$CONSOLE_FILE"); then
        kill "$pid" 2>/dev/null || :
        local dir_err="${dir:?}.err"
        rm -rf -- "${dir:?}" "${dir_err:?}"
        refuse "cannot record the bridge in $CONSOLE_FILE"
    fi
    for ((i = 0; i < 50; i++)); do
        [[ -S "$sock" ]] && break
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
    done
    # stat without -L: the socket itself (a symlink is "symbolic link"), and
    # its directory still root's alone.
    st="$(stat -c '%u %a %F' -- "$sock" 2>/dev/null)" || st=""
    dst="$(stat -c '%u %a %F' -- "$dir" 2>/dev/null)" || dst=""
    if [[ "$dst" != "$EUID 711 directory" ]]; then
        stop_console_bridge
        refuse "the bridge's directory $dir is not $EUID's, mode 0711 (${dst:-not there})"
    fi
    if [[ "$st" != "$uid 600 socket" ]]; then
        stop_console_bridge
        refuse "the bridge's socket is not a socket of user $uid with mode 0600 (${st:-not there}): $(head -c 300 -- "$dir.err" 2>/dev/null)"
    fi
    local dir_err="${dir:?}.err"
    rm -f -- "${dir_err:?}"
    log "console bridge for $LABEL: $sock (user $uid, one connection; removed when the disk is given back)"
    printf '%s\n' "$sock"
}

# ---------------------------------------------------------------------------
# Unattended sessions (bd DAS-Backup-Manager-8249, decisions 1 and 3-8)
# ---------------------------------------------------------------------------
# The update an operator runs at the console, run instead through the
# recovery OS's own QEMU guest agent -- virsh qemu-agent-command, guest-exec:
# no SSH, no password. Only for a drive whose record says the agent is
# installed and starts at boot, and never on a "will" record. Each step runs
# in the recovery OS as a transient systemd unit of its own, so a restart of
# the agent (pacman upgrading it) or of systemd does not end it; this script
# looks at its exit status and output soon after its start, then every
# POLL_SECS (stage_waits), and before each look watches the claim and the
# guard as an attended session does. Anything
# unexpected stops the update: the recovery OS is asked to power off
# (through its agent, and by ACPI until it has; never destroyed), the disk is
# given back, and the session exits 7 naming the step.

# One progress line (the grammar is in the header): $1 the step, $2 the
# event, the rest a message.
progress() {
    local stage=$1 event=$2
    shift 2
    printf 'PROGRESS %s %s %s%s\n' "$LABEL" "$stage" "$event" "${*:+ $*}"
    logger -t "$LOG_TAG" -- "PROGRESS $LABEL $stage $event${*:+ $*}" || :
}

# A command to the guest agent ($1, JSON), answered within $2 seconds:
# AGENT_OUT is the answer, or what virsh said.
agent_call() {
    AGENT_OUT="$(virsh_ qemu-agent-command "$DOMAIN" --timeout "${2:-30}" "$1" 2>&1)"
}

# Run $2 (sh) in the recovery OS through the agent and wait for it, $1
# seconds at most: 0 once it has ended (GSH_RC its exit status, GSH_OUT what
# it printed, stdout then stderr); 1 when the agent did not run it or did not
# say it ended (GSH_WHY says why).
guest_sh() {
    local json pid start=$SECONDS exited rc out err
    GSH_RC="" GSH_OUT="" GSH_WHY=""
    json="$(jq -cn --arg s "$2" '{execute: "guest-exec", arguments: {path: "/bin/sh", arg: ["-c", $s], "capture-output": true}}')" || {
        GSH_WHY="cannot encode the command"
        return 1
    }
    if ! agent_call "$json" 30; then
        GSH_WHY="the guest agent did not take the command: $(printable "$AGENT_OUT")"
        return 1
    fi
    pid="$(jq -r '.return.pid // empty' <<<"$AGENT_OUT" 2>/dev/null)" || pid=""
    if [[ ! "$pid" =~ ^[[:digit:]]+$ ]]; then
        GSH_WHY="the guest agent gave no process for the command: $(printable "$AGENT_OUT")"
        return 1
    fi
    while :; do
        if agent_call "{\"execute\":\"guest-exec-status\",\"arguments\":{\"pid\":$pid}}" 30; then
            exited="$(jq -r '.return.exited' <<<"$AGENT_OUT" 2>/dev/null)" || exited=""
            if [[ "$exited" == true ]]; then
                rc="$(jq -r '.return.exitcode // .return.signal // empty | tostring' <<<"$AGENT_OUT" 2>/dev/null)" || rc=""
                out="$(jq -r '.return["out-data"] // empty' <<<"$AGENT_OUT" 2>/dev/null)" || out=""
                err="$(jq -r '.return["err-data"] // empty' <<<"$AGENT_OUT" 2>/dev/null)" || err=""
                GSH_OUT="$(printf '%s' "$out" | base64 -d 2>/dev/null)$(printf '%s' "$err" | base64 -d 2>/dev/null)" || :
                # An end without an exit status (a signal) is never 0.
                GSH_RC=${rc:-signalled}
                [[ "$GSH_RC" =~ ^[[:digit:]]+$ ]] || GSH_RC="ended by signal ${GSH_RC}"
                return 0
            fi
        else
            GSH_WHY="the guest agent did not answer: $(printable "$AGENT_OUT")"
        fi
        if ((SECONDS - start >= $1)); then
            GSH_WHY="no end within $(format_duration "$1")${GSH_WHY:+ ($GSH_WHY)}"
            return 1
        fi
        sleep 0.5
    done
}

# One look while an unattended step runs or waits: the domain's state, the
# claim, the guard, the --timeout. 1, with UNATTENDED_WHY set, when the update
# cannot go on.
watch_tick() {
    local state
    state="$(current_state)"
    if [[ "$state" == "shut off" ]]; then
        UNATTENDED_WHY="the recovery OS powered off by itself"
        return 1
    fi
    keep_claim || :
    check_guard running "$state"
    if [[ "$GUARD_FAILED" == true ]]; then
        UNATTENDED_WHY="the session guard did not confirm (${GUARD_RESULT#NOT confirmed: })"
        return 1
    fi
    if ((UNATTENDED_DEADLINE > 0 && SECONDS >= UNATTENDED_DEADLINE)); then
        UNATTENDED_WHY="the --timeout of $TIMEOUT_MIN minute(s) has passed"
        return 1
    fi
}

stage_failed() {
    progress "$1" fail "$2"
    UNATTENDED_STAGE=$1
    UNATTENDED_FAILED="$1: $2"
    warn "the unattended update stopped at '$1': $2"
    # A step that changes the OS (pacman, mkinitcpio) stopped for any reason
    # may still be running when the power-off ends it: mid-transaction.
    case "$1" in
        keyrings | upgrade | packages | das-package | initramfs)
            UNATTENDED_HALF="the recovery OS may be half-upgraded ('$1' may have been ended by the power-off in the middle of its work): roll back to ${PRE_UPDATE_SNAPSHOT:-the @.pre-update.<YYYYMMDD-HHMM> snapshot this run took} (read-only, at its filesystem's top level), from inside that OS or a live system, before trusting it"
            warn "$UNATTENDED_HALF"
            ;;
    esac
}

# The lines of what a step printed, as they arrive ($1 the step, $2 the new
# text): OUTPUT lines, an unfinished last line kept for the next.
stage_output() {
    local data=$OUT_PART$2 line
    while [[ "$data" == *$'\n'* ]]; do
        line=${data%%$'\n'*}
        data=${data#*$'\n'}
        line="$(printable "${line//$'\r'/}")"
        printf 'OUTPUT %s %s %s\n' "$LABEL" "$1" "$line"
        logger -t "$LOG_TAG" -- "OUTPUT $LABEL $1 $line" || :
        [[ -z "${line//[[:space:]]/}" ]] || OUT_LAST=$line
        if [[ "$1" == slot && "$line" == "slot B not refreshed: "* ]]; then
            SLOT_WARNING=${line#slot B }
        elif [[ "$1" == slot && "$line" == "slot B warning: "* && -z "$SLOT_WARNING" ]]; then
            SLOT_WARNING=${line#slot B }
        fi
        if [[ "$1" == capture && -n "$CAPTURE_FILE" && -z "$CAPTURE_LOST" ]] && ! printf '%s\n' "$line" >>"$CAPTURE_FILE"; then
            CAPTURE_LOST="cannot write $CAPTURE_FILE"
        fi
        if [[ "$1" == snapshot && "$line" =~ ^snapshot:\ (@\.pre-update\.[[:digit:]]{8}-[[:digit:]]{4})\ \(read-only\)$ ]]; then
            PRE_UPDATE_SNAPSHOT=${BASH_REMATCH[1]}
        fi
    done
    OUT_PART=$data
}

# The waits before a step's first looks, into STAGE_WAITS: a tenth, three
# tenths and six tenths of POLL_SECS -- one interval in all, so a one-line
# step is found ended within a second and every look after them falls where it
# always did. A step that runs on is looked at every POLL_SECS from then on,
# never faster, so a long one costs the agent what it did before (bd xmbl).
stage_waits() {
    mapfile -t STAGE_WAITS < <(LC_ALL=C awk -v p="$POLL_SECS" 'BEGIN { printf "%.3f\n%.3f\n%.3f\n", p * 0.1, p * 0.3, p * 0.6 }')
}

# How much of a step's output one look takes, in bytes.
readonly STAGE_CHUNK=65536

# Run step $1 in the recovery OS, $2 seconds at most, as the sh script $3:
# a transient unit of its own (it outlives a restart of the agent), its
# output and exit status in /run/das-vm-update. 0 when it ended with 0.
run_stage() {
    local stage=$1 limit=$2 n unit dir=/run/das-vm-update b64 runb64 start=$SECONDS last_ok=$SECONDS off=0 rc chunk bytes tmp looks=0
    STAGE_N=$((STAGE_N + 1))
    n=$STAGE_N
    unit="das-vm-update-$n-$stage"
    OUT_PART="" OUT_LAST=""
    progress "$stage" start
    b64="$(printf '%s\n' "$3" | base64 -w0)" || b64=""
    runb64="$(printf 'sh %s/%s.sh >%s/%s.out 2>&1; echo $? >%s/%s.rc.new && mv -f %s/%s.rc.new %s/%s.rc\n' \
        "$dir" "$n" "$dir" "$n" "$dir" "$n" "$dir" "$n" "$dir" "$n" | base64 -w0)" || runb64=""
    if [[ -z "$b64" || -z "$runb64" ]]; then
        stage_failed "$stage" "cannot encode it"
        return 1
    fi
    if ! guest_sh 60 "set -e; mkdir -p $dir; printf '%s' '$b64' | base64 -d >$dir/$n.sh; printf '%s' '$runb64' | base64 -d >$dir/$n.run; rm -f $dir/$n.rc $dir/$n.out; systemd-run --quiet --collect --no-block --unit=$unit --property=Type=oneshot /bin/sh $dir/$n.run"; then
        stage_failed "$stage" "it could not be started in the recovery OS: $GSH_WHY"
        return 1
    fi
    if [[ "$GSH_RC" != 0 ]]; then
        stage_failed "$stage" "it could not be started in the recovery OS (exit status $GSH_RC: $(printable "$GSH_OUT"))"
        return 1
    fi
    tmp="$STATE_DIR/$LABEL.stage.chunk"
    stage_waits
    while :; do
        sleep "${STAGE_WAITS[looks]:-$POLL_SECS}"
        looks=$((looks + 1))
        if ! watch_tick; then
            stage_failed "$stage" "$UNATTENDED_WHY"
            return 1
        fi
        # The step's result is the number its runner wrote to $n.rc, read by
        # this probe -- whose own tools (tail, head, base64: coreutils) the
        # upgrade replaces, each missing for an instant while pacman does.
        # A probe that could not run answers with its shell's complaint
        # instead: an exit status that is no number, output that is no
        # base64. That is a probe that failed, never the step that did: it
        # is asked again, within AGENT_GRACE_SECS like a silent agent. Read
        # as the step's failure, it powered a recovery OS off between
        # pacman's pre-transaction hooks and its first package (2026-10-11,
        # drive A: its initramfs already removed, nothing yet installed).
        answered=false
        if guest_sh 30 "r=; if [ -e $dir/$n.rc ]; then r=\$(cat $dir/$n.rc); fi; printf 'rc=%s\\n' \"\$r\"; tail -c +$((off + 1)) $dir/$n.out 2>/dev/null | head -c $STAGE_CHUNK | base64 -w0; echo" &&
            [[ "$GSH_RC" == 0 && "$GSH_OUT" == rc=* ]]; then
            rc=${GSH_OUT%%$'\n'*}
            rc=${rc#rc=}
            # Command substitution took the trailing newline: with no output
            # yet, the answer is its first line alone.
            chunk=""
            if [[ "$GSH_OUT" == *$'\n'* ]]; then
                chunk=${GSH_OUT#*$'\n'}
                chunk=${chunk//[[:space:]]/}
            fi
            if [[ ! "$rc" =~ ^[[:digit:]]*$ ]]; then
                GSH_WHY="the probe's answer is no exit status: $(printable "$rc")"
            elif [[ -n "$chunk" ]] && ! printf '%s' "$chunk" | base64 -d >"$tmp" 2>/dev/null; then
                rm -f -- "${tmp:?}"
                GSH_WHY="the probe's answer is no output: $(printable "${GSH_OUT#*$'\n'}")"
            else
                answered=true
            fi
        fi
        if [[ "$answered" == true ]]; then
            last_ok=$SECONDS
            bytes=0
            if [[ -n "$chunk" ]]; then
                bytes=$(wc -c <"$tmp")
                off=$((off + bytes))
                stage_output "$stage" "$(
                    cat -- "$tmp"
                    printf x
                )"
                OUT_PART=${OUT_PART%x}
                rm -f -- "${tmp:?}"
            fi
            # The status was read before the output, so a look that did not
            # fill up has read all an ended step printed; a full one may have
            # left some, and the next look takes it.
            if [[ -n "$rc" ]] && ((bytes < STAGE_CHUNK)); then
                [[ -z "$OUT_PART" ]] || stage_output "$stage" $'\n'
                if [[ "$rc" == 0 ]]; then
                    progress "$stage" ok "${OUT_LAST:+$OUT_LAST}"
                    return 0
                fi
                stage_failed "$stage" "exit status $(printable "$rc")${OUT_LAST:+ -- $OUT_LAST}"
                return 1
            fi
        elif ((SECONDS - last_ok >= AGENT_GRACE_SECS)); then
            stage_failed "$stage" "no readable answer about it for $(format_duration $((SECONDS - last_ok))): ${GSH_WHY:-$(printable "$GSH_OUT")}"
            return 1
        fi
        if ((SECONDS - start >= limit)); then
            stage_failed "$stage" "not done within $(format_duration "$limit") (it may still run in the recovery OS)"
            return 1
        fi
    done
}

# The recovery OS answers through its agent, and its guard has reported
# engaged with nothing left to prove: within $1 seconds.
wait_guest_ready() {
    local start=$SECONDS step=${2:-boot}
    while :; do
        sleep "$POLL_SECS"
        if ! watch_tick; then
            stage_failed "$step" "$UNATTENDED_WHY"
            return 1
        fi
        if [[ ( "$GUARD_CONFIRMED" == true && -z "$PROOF_WHY" ) || -n "$GUARD_OPTIONAL" ]] && agent_call '{"execute":"guest-ping"}' 10; then
            return 0
        fi
        if ((SECONDS - start >= $1)); then
            if [[ "$GUARD_CONFIRMED" == true || -n "$GUARD_OPTIONAL" ]]; then
                stage_failed "$step" "the guest agent did not answer within $(format_duration "$1") of the start (its record says it starts at boot): $(printable "$AGENT_OUT")"
            else
                stage_failed "$step" "the session guard did not report within $(format_duration "$1")"
            fi
            return 1
        fi
    done
}

# Reboot the recovery OS from inside, and wait for a new boot (another boot
# id) whose guard reports engaged, answering the reset, and whose agent
# answers.
reboot_guest() {
    local before now resets=$RESETS boots=$J_BOOTS start=$SECONDS
    progress reboot start
    if ! guest_sh 30 'cat /proc/sys/kernel/random/boot_id' || [[ "$GSH_RC" != 0 ]]; then
        stage_failed reboot "cannot read the boot id: ${GSH_WHY:-$(printable "$GSH_OUT")}"
        return 1
    fi
    before=${GSH_OUT//[[:space:]]/}
    agent_call "$(jq -cn '{execute: "guest-exec", arguments: {path: "/usr/bin/systemctl", arg: ["reboot"]}}')" 30 || :
    while :; do
        sleep "$POLL_SECS"
        if ! watch_tick; then
            stage_failed reboot "$UNATTENDED_WHY"
            return 1
        fi
        if ((RESETS > resets && J_BOOTS > boots)) && [[ -z "$PROOF_WHY" ]] &&
            guest_sh 15 'cat /proc/sys/kernel/random/boot_id' && [[ "$GSH_RC" == 0 ]]; then
            now=${GSH_OUT//[[:space:]]/}
            if [[ -n "$now" && "$now" != "$before" ]]; then
                progress reboot ok "boot $now, its guard engaged"
                return 0
            fi
        fi
        if ((SECONDS - start >= GUARD_SECS + AGENT_GRACE_SECS)); then
            stage_failed reboot "no new boot with its guard engaged and its agent answering within $(format_duration $((GUARD_SECS + AGENT_GRACE_SECS)))"
            return 1
        fi
    done
}

# Ask the recovery OS to power off -- through its agent, and by ACPI until it
# has (request_shutdown: never destroyed, exit 3 at the bound). $1 why.
power_off_guest() {
    if [[ "$(current_state)" == "shut off" ]]; then
        return 0
    fi
    agent_call '{"execute":"guest-shutdown","arguments":{"mode":"powerdown"}}' 10 || :
    request_shutdown "$1" unattended
}

# Each network device of the recovery OS (one with a device behind it) and
# its carrier: "<name> 1", "<name> 0", or "<name> down" when the kernel will
# not say (the interface is down). Nothing when no NIC is there yet.
# shellcheck disable=SC2016 # runs in the recovery OS, expanded there
readonly CARRIER_PROBE='for d in /sys/class/net/*; do [ -e "$d/device" ] || continue; c=$(cat "$d/carrier" 2>/dev/null) || c=down; echo "${d##*/} ${c:-down}"; done'

# Before the egress step: a NIC that has been there CARRIER_SECS without a
# carrier gets its link toggled from the host, once -- the guest had missed
# the link status virtio gave it (bd z9zf: drive A's enp1s0 "unavailable"
# for 131 s, the host's bridge port forwarding; the toggle brought it up at
# once). Waits at most NET_SECS and never judges: the egress step does, so a
# network that never comes still stops the update there. 1 only when the
# watch stopped it (UNATTENDED_WHY).
ensure_carrier() {
    local start=$SECONDS seen="" kicked=false
    UNATTENDED_WHY=""
    while ((SECONDS - start < NET_SECS)); do
        if guest_sh 30 "$CARRIER_PROBE" && [[ "$GSH_RC" == 0 ]]; then
            if [[ $'\n'"$GSH_OUT"$'\n' =~ $'\n'[^[:space:]]+\ 1$'\n' ]]; then
                [[ "$kicked" == false ]] || log "network: the recovery OS's NIC has a carrier after the toggle"
                return 0
            fi
            if [[ -n "${GSH_OUT//[[:space:]]/}" ]]; then
                [[ -n "$seen" ]] || seen=$SECONDS
                if [[ "$kicked" == false ]] && ((SECONDS - seen >= CARRIER_SECS)); then
                    kicked=true
                    warn "network: the recovery OS's NIC has had no carrier for $(format_duration "$CARRIER_SECS") ($(printable "${GSH_OUT//$'\n'/, }")): toggling its link from the host, once"
                    if ! virsh_ domif-setlink "$DOMAIN" "$D_MAC" down >/dev/null || ! virsh_ domif-setlink "$DOMAIN" "$D_MAC" up >/dev/null; then
                        warn "network: the link toggle failed; the egress step judges the network as it is"
                        virsh_ domif-setlink "$DOMAIN" "$D_MAC" up >/dev/null 2>&1 || :
                    fi
                fi
            fi
        fi
        sleep "$POLL_SECS"
        watch_tick || return 1
    done
    return 0
}

# The steps, in order: name, limit in seconds, the function that writes its
# script. The guard is lifted for pacman (it cannot replace a file something
# is mounted on) and engaged again before the reboot.
UNATTENDED_STEPS=(
    "egress 300 step_egress"
    "repos 120 step_repos"
    "payload 300 step_payload"
    "snapshot 900 step_snapshot"
    "slot 600 step_slot"
    "repo-level 120 step_repo_level"
    "guard-lift 120 step_guard_lift"
    "keyrings 1800 step_keyrings"
    "upgrade UPDATE step_upgrade"
    "packages 1800 step_packages"
    "das-package 1800 step_das_package"
    "initramfs 1800 step_initramfs"
    "verify-btrbk 300 step_verify_btrbk"
    "verify-boot 300 step_verify_boot"
    "guard-engage 120 step_guard_engage"
)

run_unattended() {
    local entry name limit fn
    UNATTENDED_DEADLINE=0
    if [[ -n "$TIMEOUT_MIN" ]]; then
        UNATTENDED_DEADLINE=$((SECONDS + TIMEOUT_MIN * MINUTE_SECS))
    fi
    progress boot start "waiting for the session guard and the guest agent"
    if ! wait_guest_ready "$AGENT_SECS"; then
        progress poweroff start "the update stopped at boot"
        power_off_guest "the unattended update stopped at boot"
        progress poweroff ok
        return 0
    fi
    progress boot ok "the session guard is engaged and the guest agent answers"
    for entry in "${UNATTENDED_STEPS[@]}"; do
        read -r name limit fn <<<"$entry"
        # Only a session given a package has these two.
        if [[ -z "$PACKAGE_FILE" && ("$name" == payload || "$name" == das-package) ]]; then
            continue
        fi
        [[ "$limit" != UPDATE ]] || limit=$UPDATE_SECS
        if [[ "$name" == egress ]] && ! ensure_carrier; then
            stage_failed egress "$UNATTENDED_WHY"
            progress poweroff start "the update stopped at egress"
            power_off_guest "the unattended update stopped at egress"
            progress poweroff ok
            return 0
        fi
        if ! run_stage "$name" "$limit" "$("$fn")"; then
            progress poweroff start "the update stopped at $name"
            power_off_guest "the unattended update stopped at $name"
            progress poweroff ok
            return 0
        fi
    done
    if ! reboot_guest; then
        progress poweroff start "the update stopped at reboot"
        power_off_guest "the unattended update stopped at reboot"
        progress poweroff ok
        return 0
    fi
    if guest_sh 30 'uname -r' && [[ "$GSH_RC" == 0 ]]; then
        KERNEL="$(printable "${GSH_OUT//[[:space:]]/}")"
        progress kernel ok "$KERNEL"
    else
        stage_failed kernel "cannot read the running kernel: ${GSH_WHY:-$(printable "$GSH_OUT")}"
        progress poweroff start "the update stopped at kernel"
        power_off_guest "the unattended update stopped at kernel"
        progress poweroff ok
        return 0
    fi
    if [[ -n "$PACKAGE_FILE" ]] && ! prove_state_sync; then
        progress poweroff start "the update stopped at state-sync"
        power_off_guest "the unattended update stopped at state-sync"
        progress poweroff ok
        return 0
    fi
    # The desktop, as Phase 3 of provision proves it: an upgrade that left it
    # dead finished "clean" before (2026-10-07). Only a run that saw it is
    # one the slot may take its next pair from.
    progress desktop start "waiting for kwin_wayland and plasmashell"
    if guest_until "$DESKTOP_SECS" 'pgrep -x kwin_wayland' && guest_until "$DESKTOP_SECS" 'pgrep -x plasmashell'; then
        DESKTOP_PROVEN=true
        progress desktop ok "kwin_wayland and plasmashell running"
    else
        stage_failed desktop "${UNATTENDED_WHY:-kwin_wayland or plasmashell is not running $(format_duration "$DESKTOP_SECS") after the reboot: the desktop did not come up}"
        progress poweroff start "the update stopped at desktop"
        power_off_guest "the unattended update stopped at desktop"
        progress poweroff ok
        return 0
    fi
    progress poweroff start "the update is done"
    power_off_guest "the unattended update is done"
    progress poweroff ok
}

# The steps' scripts: plain sh, run as root in the recovery OS. Each prints
# what it found; a nonzero exit stops the update.

step_egress() {
    printf 'want=%s\nnet_secs=%s\npace=%s\n' "$EGRESS_ORG" "$NET_SECS" "$POLL_SECS"
    cat <<'EOF'
[ -n "$want" ] || { echo "no egress org is configured: set egress_org under [recovery_os] in config.toml (the AS number your direct path egresses as, e.g. AS64500) -- refused"; exit 3; }
# The agent answers before the OS has a lease: wait for the network, then judge.
start=$(date +%s); said=
while :; do
    if ip=$(curl -fsS --max-time 20 https://api.ipify.org 2>&1); then break; fi
    if [ $(( $(date +%s) - start )) -ge "$net_secs" ]; then
        echo "cannot read this VM's public address: no answer from api.ipify.org for ${net_secs}s after the agent answered -- the recovery OS's network may not be up ($ip)"; exit 2
    fi
    [ -n "$said" ] || { echo "waiting for the recovery OS's network (up to ${net_secs}s): $ip"; said=1; }
    sleep "$pace"
done
org=$(curl -fsS --max-time 20 "https://ipinfo.io/$ip/org") || { echo "cannot read who owns $ip"; exit 2; }
echo "egress: $ip, $org"
case "$org" in
    "$want "*) echo "egress is direct ($want)" ;;
    *) echo "egress is $org, not $want: the update would go through another path (a VPN exit node) -- refused"; exit 3 ;;
esac
EOF
}

# The repositories in pacman's order, from the OS's own pacman.conf: every
# section whose name starts with REPOS_FIRST must come before any that does
# not (bd 1igg). PACMAN_CONF is for the test suite, which runs this script
# against a file of its own.
step_repos() {
    printf 'first=%s\n' "$REPOS_FIRST"
    cat <<'EOF'
conf=${PACMAN_CONF:-/etc/pacman.conf}
[ -n "$first" ] || { echo "repository order not checked (DAS_RECOVERY_VM_REPOS_FIRST is empty)"; exit 0; }
[ -r "$conf" ] || { echo "cannot read $conf"; exit 2; }
repos=$(sed -n 's/^[[:space:]]*\[\([^]]*\)\][[:space:]]*$/\1/p' "$conf" | grep -vx options || :)
[ -n "$repos" ] || { echo "no repository section in $conf"; exit 2; }
echo "repositories, in pacman's order: $(printf '%s' "$repos" | tr '\n' ' ')"
other=; found=
for r in $repos; do
    case "$r" in
        "$first"*)
            found=1
            if [ -n "$other" ]; then
                echo "[$r] is listed after [$other]: pacman takes a package from the first repository that carries it, so [$other] shadows every build [$r] has of it (llvm-libs 23 beside a mesa built against LLVM 22 left both recovery drives' desktops dead, 2026-10-07); move every [$first*] section above [$other] in $conf -- refused"
                exit 3
            fi ;;
        *) [ -n "$other" ] || other=$r ;;
    esac
done
[ -n "$found" ] || { echo "no [$first*] repository in $conf: this OS is not a $first install -- refused"; exit 3; }
echo "every [$first*] repository comes before [${other:-nothing}]: nothing shadows their builds"
EOF
}

# The OS snapshots its own @ read-only before pacman touches it, and keeps
# the newest two: written by the drive's own OS, never by the host
# (decision 6).
step_snapshot() {
    cat <<'EOF'
set -eu
src=$(findmnt -no SOURCE /)
fsroot=$(findmnt -no FSROOT /)
[ "$fsroot" = /@ ] || { echo "/ is $fsroot, not the subvolume @: not the layout this snapshots"; exit 3; }
dev=${src%%[*}
top=/run/das-vm-update/top
mkdir -p "$top"
mount -o subvolid=5 "$dev" "$top"
trap 'umount "$top"' EXIT
name="@.pre-update.$(date +%Y%m%d-%H%M)"
btrfs subvolume snapshot -r "$top/@" "$top/$name"
echo "snapshot: $name (read-only)"
ls -d "$top"/@.pre-update.* | while read -r p; do
    case "${p##*/}" in
        @.pre-update.[[:digit:]][[:digit:]][[:digit:]][[:digit:]][[:digit:]][[:digit:]][[:digit:]][[:digit:]]-[[:digit:]][[:digit:]][[:digit:]][[:digit:]]) echo "$p" ;;
    esac
done | sort | head -n -2 | while read -r old; do
    btrfs subvolume delete "$old"
    echo "removed the older snapshot ${old##*/}"
done
EOF
}

# [recovery_os].repo_level = "v3": the CachyOS x86-64-v3 repositories above
# [cachyos], as a host on them has them, so the upgrade after takes their
# builds -- the host's kernel among them (bd 54f0). Taken after the snapshot,
# so @.pre-update.* holds the file as it was. Unset: nothing changes, the
# generic x86-64 repositories provision gave the drive stay, and it boots any
# 64-bit x86 machine. Refused, changing nothing, on a CPU without x86-64-v3
# (its packages would not run) or without the v3 mirrorlist. A section header
# is matched as pacman reads it, with blanks (a CR too) around it. PACMAN_CONF,
# LDSO and V3_MIRRORLIST are for the test suite.
step_repo_level() {
    printf 'level=%s\n' "$REPO_LEVEL"
    cat <<'EOF'
conf=${PACMAN_CONF:-/etc/pacman.conf}
ldso=${LDSO:-/lib/ld-linux-x86-64.so.2}
mirrorlist=${V3_MIRRORLIST:-/etc/pacman.d/cachyos-v3-mirrorlist}
[ -n "$level" ] || { echo "repository level: not set ([recovery_os].repo_level): the generic x86-64 repositories stay"; exit 0; }
[ "$level" = v3 ] || { echo "repository level $level: not one this step knows -- refused"; exit 3; }
[ -r "$conf" ] || { echo "cannot read $conf"; exit 2; }
if grep -q '^[[:space:]]*\[cachyos-v3\][[:space:]]*$' "$conf"; then echo "repository level v3: [cachyos-v3] is already in $conf"; exit 0; fi
levels=$("$ldso" --help 2>/dev/null) || levels=
case "$levels" in
    *"x86-64-v3 (supported"*) ;;
    *) echo "this CPU does not support x86-64-v3 ($ldso --help): the v3 packages would not run here -- refused"; exit 3 ;;
esac
[ -r "$mirrorlist" ] || { echo "$mirrorlist is missing: install cachyos-v3-mirrorlist, then run the session again -- refused"; exit 3; }
grep -q '^[[:space:]]*\[cachyos\][[:space:]]*$' "$conf" || { echo "no [cachyos] section in $conf to put the -v3 repositories above -- refused"; exit 3; }
new="$conf.repo-level.new"
awk -v ml=/etc/pacman.d/cachyos-v3-mirrorlist '
    /^[[:space:]]*\[cachyos\][[:space:]]*$/ && !done {
        printf "[cachyos-v3]\nInclude = %s\n\n[cachyos-core-v3]\nInclude = %s\n\n[cachyos-extra-v3]\nInclude = %s\n\n", ml, ml, ml
        done = 1
    }
    /^[[:space:]]*Architecture[[:space:]]*=/ && $0 !~ /auto/ && $0 !~ /x86_64_v3/ {
        sub(/[[:space:]]*$/, "")
        $0 = $0 " x86_64_v3"
        print "Architecture: x86_64_v3 added" > "/dev/stderr"
    }
    { print }
' "$conf" >"$new" || { rm -f "${new:?}"; echo "cannot write $new"; exit 2; }
cp -p "$conf" "$conf.pre-repo-level" || { rm -f "${new:?}"; echo "cannot keep $conf as $conf.pre-repo-level"; exit 2; }
mv "$new" "$conf" || { echo "cannot replace $conf"; exit 2; }
echo "repository level v3: [cachyos-v3] [cachyos-core-v3] [cachyos-extra-v3] put above [cachyos] in $conf (the old file: $conf.pre-repo-level); the upgrade takes their builds"
EOF
}

step_guard_lift() {
    cat <<'EOF'
systemctl stop das-vm-guard
if systemctl is-active --quiet das-vm-guard; then echo "das-vm-guard is still active"; exit 3; fi
echo "guard lifted for the update (its masks hold)"
EOF
}

step_keyrings() {
    printf '%s\n' 'pacman -Sy --noconfirm --needed archlinux-keyring cachyos-keyring'
}

# With nothing to upgrade pacman logs the start and no more, which is also how
# an attempt that failed looks, and the host's reading calls that STALE. Only
# here is pacman's exit status known, so the step says it in that OS's log
# (bd DAS-Backup-Manager-eg4j.41; recovery_os.rs NOTHING_TO_UPGRADE).
# PACMAN_LOG is for the test suite.
step_upgrade() {
    cat <<'EOF'
pacman -Syu --noconfirm || exit $?
log=${PACMAN_LOG:-/var/log/pacman.log}
awk '/\[PACMAN\] starting full system upgrade/{d=0} /\[ALPM\] transaction completed/{d=1} END{exit !d}' "$log" ||
    printf '[%s] [DAS] full system upgrade: nothing to do\n' "$(date +%Y-%m-%dT%H:%M:%S%z)" >>"$log" ||
    echo "cannot write $log: the next reading of this drive will call this upgrade incomplete"
EOF
}

# The agent and the rescue tools the installer's baseline carries (those of
# the XFCE rescue OS the CachyOS install replaced, bd 54f0) with --needed, so
# a drive provisioned before they joined the baseline gains them; the
# microcode images always reinstalled: on
# 2026-10-07 drive B's packages were installed and their images were not on
# its ESP (bd DAS-Backup-Manager-ac82), which --needed would have left so.
step_packages() {
    printf '%s\n' 'pacman -S --needed --noconfirm qemu-guest-agent git partclone zip gvfs gvfs-smb gvfs-mtp && pacman -S --noconfirm amd-ucode intel-ucode'
}

# session --package (bd DAS-Backup-Manager-eg4j.31): das-backup-manager is in
# no repository, so no upgrade ever reaches a drive's copy. Two steps.
#
# payload: before the snapshot and the upgrade, nothing on the drive changed.
# The package is copied off its cdrom into /run here and not later: the
# upgrade replaces the running kernel's modules, and a cdrom may not mount
# after it. Refused: another sha256, another package, an older version, a
# marker that is not there or that says otherwise than config.toml.
# PKG_DIR, PKG_DISC and MARKER are for the test suite.
package_env_lines() {
    # The file name is one plain word, the hash hex and the series plain names
    # (check_series checked them).
    printf 'file=%s\nsha=%s\nseries="target_subdir=%s root_series=%s state_series=%s"\n' \
        "$(basename -- "$PACKAGE_FILE")" "$PACKAGE_SHA" "$SERIES_SUBDIR" "$SERIES_ROOT" "$SERIES_STATE"
    cat <<'EOF'
dir=${PKG_DIR:-/run/das-package}
marker=${MARKER:-/etc/das-backup/recovery-drive}
EOF
}
step_payload() {
    package_env_lines
    cat <<'EOF'
[ -f "$marker" ] || { echo "no $marker: not a drive provision made -- refused"; exit 3; }
for line in $series; do
    key=${line%%=*}
    if grep -q "^$key=" "$marker" && ! grep -qxF "$line" "$marker"; then
        echo "$marker says $(grep "^$key=" "$marker" | head -n 1), the host's configuration $line -- refused"; exit 3
    fi
done
mkdir -p "$dir" || { echo "cannot create $dir"; exit 2; }
disc=${PKG_DISC:-}
if [ -z "$disc" ]; then
    disc=$dir/disc
    mkdir -p "$disc"
    mount -o ro /dev/disk/by-label/DAS-PACKAGE "$disc" || { echo "the package cdrom (DAS-PACKAGE) is not attached or not readable"; exit 2; }
    trap 'umount "$disc"' EXIT
fi
cp "$disc/$file" "$dir/$file" || { echo "cannot copy $file from the package cdrom"; exit 2; }
got=$(sha256sum "$dir/$file" | cut -d' ' -f1)
[ "$got" = "$sha" ] || { echo "package sha256 is $got, not $sha -- refused"; exit 3; }
new=$(pacman -Qp "$dir/$file") || { echo "pacman cannot read $file"; exit 3; }
[ "${new%% *}" = das-backup-manager ] || { echo "$file is the package ${new%% *}, not das-backup-manager -- refused"; exit 3; }
old=$(pacman -Q das-backup-manager) || { echo "das-backup-manager is not installed here: not a drive provision made -- refused"; exit 3; }
cmp=$(vercmp "${new#* }" "${old#* }") || { echo "cannot compare ${new#* } with ${old#* }"; exit 2; }
[ "$cmp" -ge 0 ] || { echo "das-backup-manager ${new#* } is older than the installed ${old#* } -- refused"; exit 3; }
echo "das-backup-manager ${old#* } is installed; ${new#* } copied from the cdrom, sha256 as given"
EOF
}
# das-package: the marker's missing lines BEFORE pacman -U -- from this package
# on, das-recovery-state-sync refuses a marker without them (bd pzj6), so an
# install that stopped between the two leaves an old package that ignores
# them, never a new one without them. Then the package, read back, and the
# unit's copy under /etc, which provision makes and no package owns.
step_das_package() {
    package_env_lines
    cat <<'EOF'
new=$(pacman -Qp "$dir/$file") || { echo "pacman cannot read $dir/$file"; exit 2; }
awk 1 "$marker" >"$marker.new" && chmod --reference="$marker" "$marker.new" || { echo "cannot write $marker.new"; exit 2; }
for line in $series; do
    grep -q "^${line%%=*}=" "$marker.new" && continue
    printf '%s\n' "$line" >>"$marker.new" || { echo "cannot write $marker.new"; exit 2; }
    echo "marker: $line added"
done
mv "$marker.new" "$marker" || { echo "cannot replace $marker"; exit 2; }
for line in $series; do
    grep -qxF "$line" "$marker" || { echo "$marker does not carry $line after writing it"; exit 2; }
done
sync
[ "$(pacman -Q das-backup-manager)" != "$new" ] || echo "$new is already installed: not installed again"
pacman -U --needed --noconfirm "$dir/$file" || { echo "pacman -U failed"; exit 1; }
now=$(pacman -Q das-backup-manager)
[ "$now" = "$new" ] || { echo "installed is '$now', not '$new'"; exit 1; }
unit=das-recovery-state-sync.service
from=${UNIT_FROM:-/usr/lib/das-backup}/$unit to=${UNIT_TO:-/etc/systemd/system}/$unit
if ! cmp -s "$from" "$to"; then
    cp "$from" "$to" || { echo "cannot install $to"; exit 2; }
    echo "$unit: the copy in /etc refreshed from the package"
fi
systemctl is-enabled --quiet "$unit" || { echo "$unit is not enabled"; exit 1; }
echo "installed: $now"
EOF
}

# After the reboot, the new package's own boot: its state sync read the marker
# and took the newest complete state snapshot the drive holds. 1 when not.
prove_state_sync() {
    local status newest synced
    progress state-sync start "waiting for das-recovery-state-sync"
    if ! guest_until "$FIRSTBOOT_SECS" 'cat /run/das-recovery-state/status'; then
        stage_failed state-sync "${UNATTENDED_WHY:-the sync unit wrote no status within $(format_duration "$FIRSTBOOT_SECS"): $(printable "$GSH_OUT")}"
        return 1
    fi
    status="$(printable "${GSH_OUT%$'\n'}")"
    if ! guest_sh 120 "$(proof_newest_state "$SERIES_SUBDIR" "$SERIES_STATE")" || [[ "$GSH_RC" != 0 ]]; then
        stage_failed state-sync "cannot read the drive's state snapshots: ${GSH_WHY:-$(printable "$GSH_OUT")}"
        return 1
    fi
    newest=${GSH_OUT##*newest=}
    newest=${newest%%[[:space:]]*}
    synced=${status#synced }
    synced=${synced%%;*}
    if [[ "$status" == "no state snapshot" && "$newest" == none ]] ||
        [[ "$status" == "synced "* && "$SERIES_STATE.$synced" == "$newest" ]]; then
        progress state-sync ok "$status"
        return 0
    fi
    stage_failed state-sync "state sync says '$status'; the newest complete state snapshot on the drive is $newest"
    return 1
}

# Every mkinitcpio preset carries the fallback image (decision 8: drive A's
# had only 'default' while its loader named the fallback), added only where
# it is missing and the preset is of the stock shape; then every image is
# built again.
step_initramfs() {
    cat <<'EOF'
set -u
found=0
for p in /etc/mkinitcpio.d/*.preset; do
    [ -e "$p" ] || break
    found=1
    if grep -q "^PRESETS=(.*'fallback'" "$p"; then echo "$p: has the fallback image"; continue; fi
    shape=stock
    grep -qx "PRESETS=('default')" "$p" || shape=other
    if grep -q '^fallback_' "$p"; then shape=other; fi
    if [ "$shape" != stock ]; then
        echo "$p: has no fallback image and is not of the shape this edits -- put it right by hand"
        exit 3
    fi
    def=$(sed -n 's/^default_image="\(.*\)\.img"$/\1/p' "$p")
    [ -n "$def" ] || { echo "$p: no default_image line to derive the fallback from"; exit 3; }
    sed -i "s/^PRESETS=('default')\$/PRESETS=('default' 'fallback')/" "$p"
    printf '\nfallback_image="%s-fallback.img"\nfallback_options="-S autodetect"\n' "$def" >>"$p"
    echo "$p: added the fallback image ($def-fallback.img)"
done
[ "$found" = 1 ] || { echo "no mkinitcpio preset in /etc/mkinitcpio.d"; exit 3; }
mkinitcpio -P
EOF
}

# D1: the previous-root loader entry. After the upgrade the OS points
# cachyos-recovery-previous.conf at the newest @.pre-update.<stamp> (the
# snapshot step's, read-only): last upgrade's known-good root, bootable
# without external media. With no snapshot the entry is removed, not left
# naming a root that is gone. ESP and TOP are for the test suite, which runs
# this script against directories of its own.
# Slot B and the previous root (operator, 2026-10-13): one transaction,
# before pacman runs, while this run's snapshot and the ESP's kernel set are
# still a matched pair. Staged first: every file the main and fallback
# entries boot, the two entries as they read now, the snapshot's name and
# UUID, in the ESP's previous.new/; a writable clone of the snapshot as
# @.previous.new, its fstab's root line pointed at @.previous; the two
# previous-root entries, built from the staged entries (their kernel lines
# can never drift from the kept set). Then the switch, in an order where
# every state on disk boots a matched pair or the current OS: the old entries
# kept aside, the previous-root entry a notice that boots the current OS
# (flushed); the slot renamed into place (flushed); the old clone deleted
# and the new one renamed (btrfs synced -- its own commit is up to 30 s
# away); the new entries last (flushed). A failure never stops the upgrade:
# it says "slot B not refreshed: <why>" (the run ends with warnings); the old
# pair keeps booting when it still holds together -- its entries' files in
# the slot, and the clone made from the snapshot the slot names (by UUID, so
# it holds after that snapshot is pruned); with none, one notice entry boots
# the current OS. Exit 0 always.
# Whether the slot may take this run's pair: only when the drive's last
# session proved its desktop and ended clean or with warnings (operator,
# 2026-10-13: the slot holds the last KNOWN GOOD pair). SLOT_REFRESH yes|no,
# SLOT_KEEPWHY a plain sentence (no quote: it is written into sh).
slot_policy() {
    local row outcome desktop
    SLOT_REFRESH=no SLOT_KEEPWHY="the history cannot be read"
    read_history || return 0
    row="$(jq -c --arg l "$LABEL" 'select(.label == $l)' <<<"$HISTORY_LINES" | tail -n 1)" || return 0
    if [[ -z "$row" ]]; then
        SLOT_KEEPWHY="this drive has no session in the history"
        return 0
    fi
    outcome="$(jq -r '.outcome // "unknown"' <<<"$row")" || outcome=unknown
    desktop="$(jq -r '.desktop // ""' <<<"$row")" || desktop=""
    if [[ "$outcome" != clean && "$outcome" != warnings ]]; then
        SLOT_KEEPWHY="the last session ended ${outcome//[^a-z]/}"
    elif [[ "$desktop" != proven ]]; then
        SLOT_KEEPWHY="the last session (${outcome}) did not prove its desktop"
    else
        SLOT_REFRESH=yes SLOT_KEEPWHY=""
    fi
}
step_slot() {
    slot_policy
    printf 'snap=%s\n' "$PRE_UPDATE_SNAPSHOT"
    printf 'refresh=%s\n' "$SLOT_REFRESH"
    printf "keepwhy='%s'\n" "$SLOT_KEEPWHY"
    cat <<'EOF'
esp=${ESP:-}
if [ -z "$esp" ]; then esp=$(bootctl --print-esp-path 2>/dev/null) || esp=/boot; fi
ents=$esp/loader/entries
main=$ents/cachyos-recovery.conf fb=$ents/cachyos-recovery-fallback.conf
prev=$ents/cachyos-recovery-previous.conf prevfb=$ents/cachyos-recovery-previous-fallback.conf
slot=$esp/previous new=$esp/previous.new old=$esp/previous.old
top=${TOP:-} mounted=
# entry <source> <dest> <title insert> <kernel dir or ""> <root subvolume>:
# the values reach awk through its environment, never -v (which would turn a
# backslash in a reason into a control character, or a line).
entry() {
    INS=$3 KDIR=$4 ROOT=$5 awk '
        $1 == "title" {
            i = index($0, " (Bay")
            if (i) print substr($0, 1, i - 1) " " ENVIRON["INS"] substr($0, i); else print $0 " " ENVIRON["INS"]
            next
        }
        ($1 == "linux" || $1 == "initrd") && ENVIRON["KDIR"] != "" { f = $2; sub(/^\//, "", f); print $1 " /" ENVIRON["KDIR"] "/" f; next }
        $1 == "options" {
            line = $0
            r = "rootflags=subvol=/" ENVIRON["ROOT"]
            gsub(/rootflags=subvol=\/@ /, r " ", line)
            sub(/rootflags=subvol=\/@$/, r, line)
            print line
            next
        }
        { print }
    ' "$1" >"$2" || return 1
    grep -Eq "^options .*rootflags=subvol=/$5( |\$)" "$2"
}
# The previous-root entry as a notice that boots the current OS.
notice() {
    entry "$main" "$prev.tmp" "— Previous root UNAVAILABLE: $(printf '%s' "$1" | tr -d '\n\r') — boots the current OS" "" @ &&
        mv "$prev.tmp" "$prev" && rm -f "$prevfb" && sync -f "$prev"
}
# grep reads all of it (never -q: an early exit is the producer's SIGPIPE)
listed() { printf '%s\n' "$list" | grep " path $1\$" >/dev/null; }
# A subvolume's UUID ($2 UUID) or its Parent UUID ($2 "Parent UUID").
uuid_of() { btrfs subvolume show "$1" 2>/dev/null | sed -n "s/^[[:space:]]*$2:[[:space:]]*//p"; }
# The clone's fstab: its root line mounts @.previous by name (a subvolid
# names the snapshot's source, and systemd's remount of / would refuse it).
clone_fstab() {
    [ -f "$1" ] || return 0
    # gawk's split keeps the separators: the line keeps its own spacing.
    awk '
        $1 !~ /^#/ && $2 == "/" {
            m = split($0, f, /[ \t]+/, sep)
            n = split(f[4], o, ","); out = ""
            for (i = 1; i <= n; i++) {
                if (o[i] ~ /^subvolid=/) continue
                if (o[i] ~ /^subvol=/) o[i] = "subvol=/@.previous"
                out = out (out == "" ? "" : ",") o[i]
            }
            f[4] = out; line = sep[0]
            for (i = 1; i <= m; i++) line = line f[i] sep[i]
            print line
            next
        }
        { print }
    ' "$1" >"$1.new" && mv "$1.new" "$1"
}
# The pair entry $1 (and fallback entry $2, if there) boots holds together:
# each boots @.previous with files that are in the slot, and @.previous was
# cloned from the snapshot the slot names.
pair_ok() {
    [ -r "$1" ] || return 1
    for e in "$1" "$2"; do
        if [ -z "$e" ] || [ ! -e "$e" ]; then continue; fi
        grep -Eq '^options .*rootflags=subvol=/@\.previous( |$)' "$e" || return 1
        for f in $(sed -n 's#^\(linux\|initrd\)[[:space:]][[:space:]]*/\{0,1\}##p' "$e"); do
            [ -f "$esp/$f" ] || return 1
        done
    done
    [ -d "$top/@.previous" ] || return 1
    want=$(cat "$slot/source-uuid" 2>/dev/null) || return 1
    [ -n "$want" ] && [ "$(uuid_of "$top/@.previous" 'Parent UUID')" = "$want" ]
}
refresh() {
    set -eu
    [ -n "$snap" ] || { echo "no snapshot was taken this run"; exit 3; }
    [ -n "$top" ] || { echo "$mount_why"; exit 3; }
    list=$(btrfs subvolume list "$top") || { echo "cannot read the top level"; exit 3; }
    listed @ || { echo "the top level lists no subvolume @"; exit 3; }
    listed "$snap" || { echo "the snapshot $snap is not on the top level"; exit 3; }
    # Leftovers of a run that stopped: the last slot back, staging away.
    if [ ! -d "$slot" ] && [ -d "$old" ]; then mv "$old" "$slot"; fi
    rm -rf "$new" "$old" "$prev.new" "$prevfb.new" "$prev.tmp" "$prev.keep" "$prevfb.keep" "$old.keep"
    if [ -d "$top/@.previous.new" ]; then btrfs subvolume delete -R "$top/@.previous.new" >/dev/null; fi
    [ -r "$main" ] || { echo "cannot read cachyos-recovery.conf to learn the kernel set"; exit 3; }
    grep -Eq '^options .*rootflags=subvol=/@( |$)' "$main" || { echo "cachyos-recovery.conf has no rootflags=subvol=/@ to point elsewhere"; exit 3; }
    files=$(for e in "$main" "$fb"; do
        [ ! -e "$e" ] || sed -n 's#^\(linux\|initrd\)[[:space:]][[:space:]]*/\{0,1\}##p' "$e"
    done | LC_ALL=C sort -u)
    [ -n "$files" ] || { echo "the entries name no kernel"; exit 3; }
    need=0
    for f in $files; do
        case "$f" in */* | . | ..) echo "the entries name $f, not a file at the top of the ESP"; exit 3 ;; esac
        [ -f "$esp/$f" ] || { echo "$f, named by the entries, is not on the ESP"; exit 3; }
        need=$((need + $(stat -c %s "$esp/$f")))
    done
    # The copy, and as much again for the upgrade to write its new images.
    avail=$(df -B1 --output=avail "$esp" | tail -n 1)
    [ "$avail" -ge $((2 * need + 16777216)) ] || { echo "the ESP is too full: the kernel set needs $((need / 1048576)) MiB, and as much again for the upgrade's new images, and 16 MiB to spare; $((avail / 1048576)) MiB are free"; exit 3; }
    # Staged.
    mkdir "$new"
    for f in $files; do cp "$esp/$f" "$new/$f"; done
    cp "$main" "$new/main.conf"
    if [ -e "$fb" ]; then cp "$fb" "$new/fallback.conf"; fi
    source_uuid=$(uuid_of "$top/$snap" UUID)
    [ -n "$source_uuid" ] || { echo "cannot read the UUID of $snap"; exit 3; }
    btrfs subvolume snapshot "$top/$snap" "$top/@.previous.new" >/dev/null
    clone_fstab "$top/@.previous.new/etc/fstab" || { echo "cannot point the clone's fstab at @.previous"; exit 3; }
    printf '%s\n' "$snap" >"$new/snapshot"
    printf '%s\n' "$source_uuid" >"$new/source-uuid"
    sync -f "$new/snapshot"
    for f in $files; do cmp -s "$esp/$f" "$new/$f" || { echo "the copy of $f differs from the ESP's"; exit 3; }; done
    when=$(echo "$snap" | sed 's/^@\.pre-update\.\(....\)\(..\)\(..\)-\(..\)\(..\)$/\1-\2-\3 \4:\5/')
    entry "$new/main.conf" "$prev.new" "— Previous root, $when" previous @.previous || { echo "could not write the previous-root entry"; exit 3; }
    if [ -e "$new/fallback.conf" ]; then
        entry "$new/fallback.conf" "$prevfb.new" "— Previous root, $when" previous @.previous || { echo "could not write the previous-root fallback entry"; exit 3; }
    fi
    # The switch: from here every state on disk boots a matched pair or the
    # current OS. The old entries are kept aside, for a failure below that
    # leaves the old pair whole.
    if [ -e "$prev" ]; then cp "$prev" "$prev.keep"; fi
    if [ -e "$prevfb" ]; then cp "$prevfb" "$prevfb.keep"; fi
    # ...and the pairing they were made for: they come back only to it.
    if [ -r "$slot/snapshot" ]; then cp "$slot/snapshot" "$old.keep"; fi
    notice "an upgrade is refreshing it (if this stays, that upgrade stopped)" || { echo "could not write the notice entry"; exit 3; }
    if [ -d "$slot" ]; then mv "$slot" "$old"; fi
    mv "$new" "$slot"
    rm -rf "$old"
    sync -f "$slot/snapshot"
    if [ -d "$top/@.previous" ]; then btrfs subvolume delete -R "$top/@.previous" >/dev/null; fi
    mv "$top/@.previous.new" "$top/@.previous"
    btrfs filesystem sync "$top" >/dev/null
    if [ -e "$prevfb.new" ]; then mv "$prevfb.new" "$prevfb"; fi
    mv "$prev.new" "$prev"
    sync -f "$prev"
    rm -f "$prev.keep" "$prevfb.keep" "$old.keep"
    echo "slot B: $(echo $files) paired with $snap; previous root: @.previous, a writable clone of $snap"
}
# The top level, mounted here (outside the subshell, so it is unmounted on
# every way out) when TOP does not name it, as the snapshot step mounts it.
mount_why=
if [ -z "$top" ]; then
    if ! src=$(findmnt -no SOURCE /) || [ -z "${src%%[*}" ]; then
        mount_why="cannot read the top level: no device for /"
    elif mkdir -p /run/das-vm-update/top && mount -o subvolid=5 "${src%%[*}" /run/das-vm-update/top; then
        top=/run/das-vm-update/top mounted=1
    else
        mount_why="cannot read the top level: mount failed"
    fi
fi
# Last known good: a pair that holds is kept unless the last session proved
# its desktop; with none to keep, the current state is the best there is.
if [ "$refresh" != yes ] && [ -n "$top" ] && pair_ok "$prev" "$prevfb"; then
    echo "slot B kept: $keepwhy; the last known good pair stays ($(sed -n 's/^title //p' "$prev"))"
    rc=0
else
    if [ "$refresh" != yes ]; then echo "slot B: no last known good pair to keep: refreshed from the current state ($keepwhy)"; fi
    # Not inside && or ||: there set -e is ignored, in the subshell too, and a
    # failed copy would carry on as if it had worked.
    out=$( (refresh) 2>&1 )
    rc=$?
    [ -z "$out" ] || printf '%s\n' "$out"
fi
if [ "$rc" -ne 0 ]; then
    why=$(printf '%s\n' "$out" | tail -n 1)
    why=${why:-the refresh stopped (exit $rc)}
    echo "slot B not refreshed: $why"
    rm -rf "$new" "$prev.new" "$prevfb.new" "$prev.tmp"
    if [ ! -d "$slot" ] && [ -d "$old" ]; then mv "$old" "$slot" || echo "cannot put $old back"; fi
    if [ -n "$top" ] && [ -d "$top/@.previous.new" ]; then
        btrfs subvolume delete -R "$top/@.previous.new" >/dev/null || echo "cannot delete the staged @.previous.new"
    fi
    if [ -n "$top" ] && [ -e "$prev.keep" ] && [ -r "$old.keep" ] && cmp -s "$slot/snapshot" "$old.keep" && pair_ok "$prev.keep" "$prevfb.keep"; then
        # The switch stopped with the old pair still whole: its entries back.
        rm -f "$prevfb"
        if [ -e "$prevfb.keep" ]; then mv "$prevfb.keep" "$prevfb"; fi
        mv "$prev.keep" "$prev" && sync -f "$prev"
        echo "the previous-root entries are kept as they were: $(sed -n 's/^title //p' "$prev")"
    elif [ -n "$top" ] && [ ! -e "$prev.keep" ] && pair_ok "$prev" "$prevfb"; then
        echo "the previous-root entries are kept as they were: $(sed -n 's/^title //p' "$prev")"
    elif notice "the last upgrade ($(date +%Y-%m-%d)) could not keep it: $why"; then
        echo "previous root UNAVAILABLE: the entry boots the current OS"
    else
        echo "could not write the notice entry either: the previous-root entries may name what is not there"
    fi
    rm -f "$prev.keep" "$prevfb.keep" "$old.keep"
fi
if [ -n "$mounted" ]; then umount "$top" || echo "slot B warning: cannot unmount $top"; fi
exit 0
EOF
}

step_verify_btrbk() {
    cat <<'EOF'
out=$(pacman -Qkk btrbk 2>&1); rc=$?
printf '%s\n' "$out"
[ "$rc" -eq 0 ] || { echo "pacman -Qkk btrbk: exit status $rc"; exit 3; }
grep -Eq '^btrbk: [[:digit:]]+ total files, 0 altered files$' <<OUT || { echo "btrbk's files are not as packaged"; exit 3; }
$out
OUT
EOF
}

# What the drive's own loader and fstab need, read inside it (bd
# DAS-Backup-Manager-ac82): every linux/initrd/efi file each loader entry
# names is on the ESP, and every LABEL=, UUID=, PARTUUID= and PARTLABEL= of
# /etc/fstab resolves to a device.
step_verify_boot() {
    cat <<'EOF'
esp=$(bootctl --print-esp-path 2>/dev/null) || esp=/boot
bad=0
n=0
for e in "$esp"/loader/entries/*.conf; do
    [ -e "$e" ] || break
    n=$((n + 1))
    while read -r k v rest; do
        case "$k" in
            linux | initrd | efi)
                for f in $v $rest; do
                    if [ -f "$esp/${f#/}" ]; then :; else echo "$e: $k $f is not on the ESP ($esp)"; bad=1; fi
                done
                ;;
        esac
    done <"$e"
done
[ "$n" -gt 0 ] || { echo "no loader entries under $esp/loader/entries"; bad=1; }
while read -r spec mp rest; do
    case "$spec" in
        "" | \#*) ;;
        LABEL=* | UUID=* | PARTUUID=* | PARTLABEL=*)
            findfs "$spec" >/dev/null 2>&1 || { echo "/etc/fstab: $spec (for $mp) resolves to no device"; bad=1; }
            ;;
    esac
done </etc/fstab
[ "$bad" = 0 ] || exit 3
echo "loader entries: $n, every file they name on the ESP; /etc/fstab: every device it names resolves"
EOF
}

step_guard_engage() {
    printf 'paths="%s"\n' "${GUARD_BTRBK_PATHS[*]}"
    cat <<'EOF'
systemctl start das-vm-guard
systemctl is-active --quiet das-vm-guard || { echo "das-vm-guard did not start"; exit 3; }
for p in $paths; do
    [ -e "$p" ] || continue
    findmnt -rn --mountpoint "$p" >/dev/null || { echo "$p is not bound by the guard"; exit 3; }
done
echo "guard engaged again: btrbk is bound over every btrbk present"
EOF
}

# ---------------------------------------------------------------------------
# The session history (bd DAS-Backup-Manager-8249, decision 7)
# ---------------------------------------------------------------------------
# One JSON line per drive per session that took the lock, appended when it
# ends: label, start and end (seconds since the epoch), mode (single,
# sequential, parallel), unattended, outcome (clean = exit 0, warnings = 5,
# kept = 3 or 4: the recovery OS or the disk still held, failed = anything
# else), exit, overridden (--accept-boot-record-risk let something through),
# kernel (an unattended session's, after its reboot; else null) and
# stopped_at (the step an unattended update stopped at; else null) and
# host_mounts (what clearing another program's mount of the drive said, one
# string per line, the `CLEAR DRIVE:` result last; [] when none, bd
# DAS-Backup-Manager-eg4j.19). Beside the boot record, readable by all.

outcome_of() {
    case "$1" in
        0) printf 'clean' ;;
        5) printf 'warnings' ;;
        3 | 4) printf 'kept' ;;
        *) printf 'failed' ;;
    esac
}

# Append this session's line ($1 its exit status), once, and say its result.
write_history() {
    local line overridden=false outcome
    [[ "$HISTORY_ARMED" == true ]] || return 0
    HISTORY_ARMED=false
    outcome="$(outcome_of "$1")"
    ((${#BOOT_OVERRIDES[@]} == 0)) || overridden=true
    printf 'RESULT %s %s %s\n' "$LABEL" "$1" "$outcome"
    if ! line="$(jq -cn --arg label "$LABEL" --argjson start "$SESSION_EPOCH" --argjson end "$(date +%s)" \
        --arg mode "${HISTORY_MODE:-$RUN_MODE}" --arg stamp "$PROVISION_STAMP" --arg also "${P_ALSO[*]}" --arg desktop "$DESKTOP_PROVEN" --arg hostmounts "$(printf '%s\n' "${HOST_MOUNT_LINES[@]}")" --argjson unattended "$UNATTENDED" --arg outcome "$outcome" --argjson exit "$1" \
        --argjson overridden "$overridden" --arg kernel "$KERNEL" --arg stage "$UNATTENDED_STAGE" \
        '{label: $label, start: $start, end: $end, mode: $mode, unattended: $unattended, outcome: $outcome,
          exit: $exit, overridden: $overridden, kernel: (if $kernel == "" then null else $kernel end),
          stopped_at: (if $stage == "" then null else $stage end),
          host_mounts: ($hostmounts | split("\n") | map(select(. != "")))}
          + (if $stamp == "" then {} else {stamp: $stamp} end)
          + (if $mode == "provision" then {also_replace: ($also | split(" ") | map(select(. != "")))} else {} end)
          + (if $desktop == "true" then {desktop: "proven"} else {} end)' 2>&1)"; then
        warn "could not write this session into the history: $line"
        return 0
    fi
    if ! (umask 022 && printf '%s\n' "$line" >>"$HISTORY_FILE"); then
        warn "could not append this session to $HISTORY_FILE: $line"
    fi
}

# Every exit of a session that took the lock goes through here.
session_exit() {
    write_history "$1"
    write_causes "$1"
    print_result "$1"
    exit "$1"
}

# "<STATUS>|<one clause>" for a run that ended with exit status $1 (the exit
# statuses are the script's header; the history keeps every word of the rest).
result_words() {
    case "$1" in
        0) printf 'OK|' ;;
        5) printf 'WARNINGS|ended, everything given back; something needs a look (the summary above)' ;;
        3 | 4) printf 'KEPT|the recovery OS or the disk is still held: finish with session-end' ;;
        6) printf 'FAILED|the session guard did not confirm on a record that does not rule btrbk out' ;;
        7) printf 'FAILED|the unattended update stopped%s' "${UNATTENDED_STAGE:+ at $UNATTENDED_STAGE}" ;;
        *)
            if [[ -n "$LAST_REFUSAL" ]]; then
                printf 'REFUSED|%s' "$(printable "$LAST_REFUSAL")"
            else
                printf 'FAILED|exit %s' "$1"
            fi
            ;;
    esac
}

# One result row: <label> <STATUS|clause>.
result_row() {
    local status=${2%%|*} clause=${2#*|}
    printf '  %-26s %-9s %s\n' "$1" "$status" "${clause:+($clause)}"
}

# The end of a session, a provision or a refusal before either: the one place
# that says how the run went, once. A drive of a two-drive run only leaves its
# status for the run's block (its own lines carry the [label] prefix).
print_result() {
    local words
    [[ "$RESULT_PRINTED" != true ]] || return 0
    RESULT_PRINTED=true
    words="$(result_words "$1")"
    if [[ -n "$REASON_FILE" ]]; then
        printf '%s\n' "$words" >"$REASON_FILE" 2>/dev/null || :
    fi
    [[ -z "$LOG_PREFIX" ]] || return 0
    printf '\n━━ RESULT ━━ %s\n' "$(local_time "$(date +%s)")"
    result_row "$LABEL" "$words"
}

# The history's lines, each checked to be one JSON object with a label: 1,
# with HISTORY_FAILURE set, when any is not -- a count read past a bad line
# would be a guess.
read_history() {
    local out
    HISTORY_FAILURE="" HISTORY_LINES=""
    [[ -e "$HISTORY_FILE" ]] || return 0
    if [[ -L "$HISTORY_FILE" || ! -f "$HISTORY_FILE" ]]; then
        HISTORY_FAILURE="$HISTORY_FILE is not a regular file"
        return 1
    fi
    if ! out="$(jq -cR 'fromjson | if type == "object" and (.label | type) == "string" then . else error("not a session line") end' <"$HISTORY_FILE" 2>&1)"; then
        HISTORY_FAILURE="$HISTORY_FILE cannot be read as the session history: $(printable "$out")"
        return 1
    fi
    HISTORY_LINES=$out
}

cmd_history() {
    load_targets
    resolve_os_state
    if [[ -n "${1:-}" ]]; then
        resolve_label "$1"
    fi
    read_history || refuse "$HISTORY_FAILURE"
    [[ -n "$HISTORY_LINES" ]] || return 0
    if [[ -n "$LABEL" ]]; then
        jq -c --arg l "$LABEL" 'select(.label == $l)' <<<"$HISTORY_LINES"
    else
        printf '%s\n' "$HISTORY_LINES"
    fi
}

# Consecutive clean unattended sessions of one drive, newest last: a session
# that failed, was kept, ended with warnings, or was overridden sets it to 0;
# a clean attended one leaves it as it is.
cmd_clean_runs() {
    local n
    load_targets
    resolve_os_state
    resolve_label "$1"
    read_history || refuse "$HISTORY_FAILURE"
    if [[ -z "$HISTORY_LINES" ]]; then
        printf '0\n'
        return 0
    fi
    n="$(jq -s --arg l "$LABEL" 'reduce (.[] | select(.label == $l)) as $s (0;
        if ($s.mode == "provision" or $s.mode == "undo") then 0
        elif ($s.overridden != false) or ($s.outcome != "clean") then 0
        elif $s.unattended == true then . + 1
        else . end)' <<<"$HISTORY_LINES")" || refuse "cannot count $LABEL's clean runs"
    printf '%s\n' "$n"
}

# ---------------------------------------------------------------------------
# Both drives in one run (the operator's decision of 2026-10-04 11:39)
# ---------------------------------------------------------------------------
# ONE process holds the maintenance lock, once, for the whole run, and runs
# each drive's session as its child with that lock's descriptor
# (DAS_RECOVERY_VM_LOCK_FD): sequential runs the first drive to its end and
# the second only if the first exited 0, or 5 on warnings of its own session
# (pair_judge_causes) -- a bad update must not reach both
# -- and parallel runs both at once. The egress rule is this process's too,
# put in place once and taken out at the end. Each drive's lines carry its
# label; each drive's end is a DRIVE line here.

# What a drive's exit-5 cause (exit5_causes) means, for people.
cause_text() {
    case "$1" in
        guard-unconfirmed-no) printf 'the session guard did not confirm on a "no" record' ;;
        report-lines-lost) printf "the guard's reporter lost lines or left its last one unfinished" ;;
        guard-left) printf "the session guard could not be taken out of the domain's definition" ;;
        egress-not-removed) printf 'the egress rule was not taken out' ;;
        dry-run-override) printf 'a dry run with --accept-boot-record-risk' ;;
        claim-lost) printf 'the claim was lost while the VM ran' ;;
        reenumerated) printf 'the drive re-enumerated during the session' ;;
        mounted-after) printf 'a partition was mounted afterwards' ;;
        mount-unknown) printf 'whether a partition was mounted afterwards is not known' ;;
        scan-failed) printf 'the btrfs device scan failed' ;;
        clock-gap) printf 'time was skipped between two looks at the recovery OS' ;;
        reset-watch-stopped) printf 'the reset watch stopped' ;;
        boot-override) printf 'the boot-record check was overridden' ;;
        unmaskable-units) printf 'the boot record names units the guard cannot mask' ;;
        reporter-silent) printf "the guard's reporter went silent" ;;
        slot-not-refreshed) printf 'slot B (the previous kernel set) was not refreshed' ;;
        package-cdrom-left) printf "the package's cdrom could not be taken out again" ;;
        *) printf 'an unknown cause' ;;
    esac
}

# A sequential run's first drive exited 5: may the second start? $1 the file
# its session wrote its causes to (write_causes). Sets PAIR_STOP (why not --
# empty: it may) and PAIR_GO (the session-local warnings it went past). Only
# a cause that stayed in that session lets the run go on (the operator's
# decision 9, bd 8249); one of the host, the enclosure or the mechanism stops
# it, and so -- the cautious way -- does no cause, a record that cannot be
# read, and any cause not classified here.
pair_judge_causes() {
    local f=$1 line causes=() stop=() go=()
    PAIR_STOP="" PAIR_GO=""
    if [[ -L "$f" || ! -f "$f" ]] || ! mapfile -t causes <"$f" 2>/dev/null; then
        PAIR_STOP="its causes cannot be read ($f)"
        return 0
    fi
    for line in "${causes[@]}"; do
        case "$line" in
            guard-unconfirmed-no | report-lines-lost | guard-left | egress-not-removed | dry-run-override | slot-not-refreshed | package-cdrom-left)
                go+=("$(cause_text "$line")")
                ;;
            claim-lost | reenumerated | mounted-after | mount-unknown | scan-failed | clock-gap | reset-watch-stopped)
                stop+=("$(cause_text "$line")")
                ;;
            "") ;;
            *[!a-z-]*) stop+=("a cause that cannot be read") ;;
            *) stop+=("an unclassified cause ($line)") ;;
        esac
    done
    if ((${#stop[@]} == 0 && ${#go[@]} == 0)); then
        PAIR_STOP="no cause was recorded"
        return 0
    fi
    local IFS=';'
    PAIR_STOP="${stop[*]}"
    PAIR_GO="${go[*]}"
    PAIR_STOP=${PAIR_STOP//;/; } PAIR_GO=${PAIR_GO//;/; }
}

# This run's status from the drives' ($@): a drive still held (4, then 3)
# first, then 6, 7, 5, 1, 0 -- the gravest that still asks something of the
# operator.
pair_status() {
    local want rc
    for want in 4 3 6 7 5 1; do
        for rc in "$@"; do
            if [[ "$rc" == "$want" ]]; then
                printf '%s\n' "$want"
                return 0
            fi
        done
    done
    for rc in "$@"; do
        if [[ "$rc" != 0 && "$rc" != skipped ]]; then
            printf '1\n'
            return 0
        fi
    done
    printf '0\n'
}

cmd_session_pair() {
    local first=$1 second=$2 labels=() l rcs=() pids=() i rc kept=false flags=() cause_file="" why=() reason reason_name
    RESULT_CONTEXT=true
    require_root
    command -v jq >/dev/null || refuse "jq is not installed: every session reads its boot record with it"
    load_targets
    for l in "$first" "$second"; do
        resolve_label "$l"
        # Before the lock: each drive's session checks its own loop again.
        if [[ "$TEST_HATCH" == true ]]; then
            if [[ -n "$TEST_LOOP" ]]; then
                refuse "DAS_RECOVERY_VM_TEST_LOOP lends one loop, and a two-drive run would give it to both drives -- name one for each in DAS_RECOVERY_VM_TEST_LOOPS"
            fi
            pick_test_loop
        fi
        labels+=("$LABEL")
    done
    if [[ "${labels[0]}" == "${labels[1]}" ]]; then
        refuse "'$first' and '$second' are the same drive (${labels[0]})"
    fi
    # Checked here too, before the lock and the egress rule are taken; each
    # drive's session reads the configuration, and checks it, for itself.
    use_configured_package
    [[ -z "$PACKAGE_FILE" ]] || package_preflight
    LABEL="${labels[0]}+${labels[1]}"
    section "recovery-OS update: both drives, $PAIR_MODE: ${labels[0]}, then ${labels[1]}$([[ "$DRY_RUN" == true ]] && printf ' (dry run)') -- $(local_time "$(date +%s)")"
    for l in "${labels[@]}"; do
        reason_name="${l:?}.reason"
        rm -f -- "${STATE_DIR:?}/${reason_name:?}"
    done
    [[ "$DRY_RUN" != true ]] || flags+=(--dry-run)
    [[ "$UNATTENDED" != true ]] || flags+=(--unattended)
    [[ "$ACCEPT_BOOT_RISK" != true ]] || flags+=(--accept-boot-record-risk)
    [[ -z "$TIMEOUT_MIN" ]] || flags+=(--timeout "$TIMEOUT_MIN")
    make_state_dir || refuse "cannot create $STATE_DIR"
    wait_for_lock
    take_lock
    trap 'pair_on_exit' EXIT
    # An interrupt reaches the drives' sessions themselves (they are in this
    # process group, and the parallel branch starts them with SIGINT
    # deliverable); this one waits for them to end.
    trap ':' INT TERM HUP
    if [[ "$DRY_RUN" != true ]]; then
        egress_add
    fi
    [[ "$PAIR_MODE" != parallel ]] || log "the two drives run at once"
    if [[ "$PAIR_MODE" == parallel ]]; then
        for l in "${labels[@]}"; do
            # Started with `&`, a child begins with SIGINT ignored and cannot
            # take that back; env resets it before the exec, so Ctrl-C and
            # the helper's JobCancel reach both drives' sessions (bd c8lf).
            DAS_RECOVERY_VM_LOCK_FD=$LOCK_FD DAS_RECOVERY_VM_EGRESS_HELD=1 DAS_RECOVERY_VM_MODE=parallel \
                DAS_RECOVERY_VM_REASON_FILE="$STATE_DIR/$l.reason" \
                env --default-signal=INT bash "$SELF" session "$l" "${flags[@]}" &
            pids+=($!)
        done
        for i in 0 1; do
            rc=0
            while :; do
                wait "${pids[$i]}" && rc=0 || rc=$?
                # A wait cut short by a signal to this process: wait again.
                kill -0 "${pids[$i]}" 2>/dev/null || break
            done
            rcs[i]=$rc
        done
    else
        for i in 0 1; do
            if ((i == 1)) && [[ "${rcs[0]}" == 5 ]]; then
                pair_judge_causes "$cause_file"
                if [[ -n "$PAIR_STOP" ]]; then
                    rcs[1]=skipped
                    why[1]="skipped: ${labels[0]} exited 5 -- $PAIR_STOP"
                    warn "${labels[1]} is not started: ${labels[0]} exited 5 -- $PAIR_STOP -- and a fault of the host, the enclosure or the mechanism may meet the next drive too"
                    break
                fi
                why[0]="exit 5, went on past: $PAIR_GO"
                warn "${labels[0]} exited 5 on warnings of its own session only ($PAIR_GO): ${labels[1]} is started"
            elif ((i == 1)) && [[ "${rcs[0]}" != 0 ]]; then
                rcs[1]=skipped
                why[1]="skipped: ${labels[0]} exited ${rcs[0]}"
                warn "${labels[1]} is not started: ${labels[0]} exited ${rcs[0]}, and a bad update must not reach both drives"
                break
            fi
            rc=0
            cause_file="$STATE_DIR/${labels[$i]}.exit5"
            rm -f -- "${cause_file:?}"
            DAS_RECOVERY_VM_LOCK_FD=$LOCK_FD DAS_RECOVERY_VM_EGRESS_HELD=1 DAS_RECOVERY_VM_MODE=sequential \
                DAS_RECOVERY_VM_CAUSE_FILE=$cause_file DAS_RECOVERY_VM_REASON_FILE="$STATE_DIR/${labels[$i]}.reason" \
                bash "$SELF" session "${labels[$i]}" "${flags[@]}" || rc=$?
            rcs[i]=$rc
        done
        local exit5_a="${labels[0]:?}.exit5" exit5_b="${labels[1]:?}.exit5"
        rm -f -- "${STATE_DIR:?}/${exit5_a:?}" "${STATE_DIR:?}/${exit5_b:?}"
    fi
    for i in 0 1; do
        printf 'DRIVE %s %s\n' "${labels[$i]}" "${rcs[$i]}"
        [[ "${rcs[$i]}" != 3 && "${rcs[$i]}" != 4 ]] || kept=true
    done
    printf 'Both drives -- %s, %s\n' "$LABEL" "$PAIR_MODE"
    for i in 0 1; do
        printf '  %-22s %s\n' "${labels[$i]}" "${why[$i]:-exit ${rcs[$i]}}"
    done
    PAIR_RCS=("${rcs[@]}")
    PAIR_LABELS=("${labels[@]}")
    PAIR_KEPT=$kept
    PAIR_DONE=true
    rc="$(pair_status "${rcs[@]}")"
    # One row per drive, the one place the run's outcome is said: what a drive
    # said when it ended, else its exit status in words; a drive not started
    # says why.
    printf '\n━━ RESULT ━━ %s\n' "$(local_time "$(date +%s)")"
    for i in 0 1; do
        if [[ "${rcs[$i]}" == skipped ]]; then
            reason="not started|${why[$i]#skipped: }"
        elif [[ -s "$STATE_DIR/${labels[$i]}.reason" ]]; then
            reason="$(head -n 1 -- "$STATE_DIR/${labels[$i]}.reason")"
        else
            LAST_REFUSAL=""
            reason="$(result_words "${rcs[$i]}")"
        fi
        result_row "${labels[$i]}" "$reason"
        reason_name="${labels[$i]:?}.reason"
        rm -f -- "${STATE_DIR:?}/${reason_name:?}"
    done
    RESULT_PRINTED=true
    exit "$rc"
}

# The end of a two-drive run, on every way out: the egress rule out unless a
# drive's recovery OS may still run (a drive kept: session-end takes it out),
# the lock released (a kept drive's holder holds it on).
pair_on_exit() {
    local rc=$? i
    set +e
    trap '' INT TERM HUP
    if [[ "$EGRESS_OWNED" == true ]]; then
        if [[ "$PAIR_DONE" == true && "$PAIR_KEPT" != true ]]; then
            egress_remove
        else
            warn "the egress rule stays in place (from $EGRESS_SUBNET lookup main priority $EGRESS_PRIORITY): a drive's session is left in place; session-end takes it out once no recovery OS runs"
        fi
    fi
    release_lock
    # A kept drive's holder holds the lock on: the record names it, as a
    # single session's does.
    for i in "${!PAIR_LABELS[@]}"; do
        if [[ "${PAIR_RCS[$i]}" == 3 || "${PAIR_RCS[$i]}" == 4 ]] && read_record "$STATE_DIR/${PAIR_LABELS[$i]}.holder" &&
            holder_alive "$REC_PID" "$REC_DEV"; then
            LABEL=${PAIR_LABELS[$i]}
            write_lock_record "$REC_PID"
            break
        fi
    done
    if [[ "$EGRESS_RESULT" == "NOT taken out"* && "$rc" == 0 ]]; then
        rc=5
    fi
    exit "$rc"
}

# ---------------------------------------------------------------------------
# A session's signal traps, and the relay that makes them hold (bd gbgj)
# ---------------------------------------------------------------------------
# bash drops a SIGINT that reaches it while it waits for the child of a
# command substitution and that child then ends normally: the child is no
# job, so nothing runs the trap (bash 5.2 and 5.3, jobs.c waitchld). This
# script waits on such children all the time, and a Ctrl-C or the helper's
# JobCancel (SIGINT to the process group) lands on the child too late to end
# it whenever it was already ending: the session ran on as if never
# interrupted (seen three times in CI). The relay is a second receiver in the
# same process group that never waits on a command substitution: it takes
# the group's signal and sends it on to this shell -- after a second, and
# again each second -- until the shell has acted on it (ignores it, the
# handlers' first act), or is gone.

# The trap of INT, TERM and HUP: none of them again, then the signal's exit
# status. A second copy (the relay's) is then harmless.
on_signal() {
    trap '' INT TERM HUP
    exit "$1"
}

# Every way out of a session, armed at once: on_exit, the three signals, the
# relay.
arm_session_traps() {
    trap on_exit EXIT
    trap 'on_signal 130' INT
    trap 'on_signal 143' TERM
    trap 'on_signal 129' HUP
    start_signal_relay
}

# Process $1's start time (clock ticks after boot) in PROC_START; 1 when it
# is gone or a zombie. Read with builtins only: the relay calls it.
proc_start() {
    local st f
    PROC_START=""
    { read -r st <"/proc/$1/stat"; } 2>/dev/null || return 1
    st=${st##*) }
    read -r -a f <<<"$st"
    [[ "${f[0]}" != Z && -n "${f[19]:-}" ]] || return 1
    PROC_START=${f[19]}
}

# Whether process $1 ignores signal number $2 (its SigIgn mask).
proc_ignores() {
    local k v
    { while read -r k v; do
        if [[ "$k" == SigIgn: ]]; then
            (((16#$v >> ($2 - 1)) & 1))
            return
        fi
    done <"/proc/$1/status"; } 2>/dev/null
    return 1
}

# Started from a subshell, so $! in this shell does not move: on_exit and
# stop_reset_watch take pids from it.
start_signal_relay() {
    proc_start "$$" || return 0
    (signal_relay "$$" "$PROC_START" &)
}

# The relay itself: $1 the session's shell, $2 its start time (a pid taken
# again by another process is never signalled). Builtins only, never a
# command substitution; it holds nothing (no lock, no output) and ends with
# the shell.
signal_relay() {
    local main=$1 start=$2 got="" num=0 due=0 nap f n
    set +e
    trap - EXIT
    trap 'got=INT num=2' INT
    trap 'got=TERM num=15' TERM
    trap 'got=HUP num=1' HUP
    exec </dev/null >/dev/null 2>&1
    # Every inherited descriptor (the maintenance lock among them) but the
    # script's own (255).
    for f in /proc/"$BASHPID"/fd/*; do
        n=${f##*/}
        if [[ "$n" =~ ^[[:digit:]]+$ ]] && ((n > 2 && n != 255)); then
            exec {n}>&-
        fi
    done
    # A pipe this process alone writes: a read on it waits out its timeout.
    exec {nap}<> <(:)
    while proc_start "$main" && [[ "$PROC_START" == "$start" ]]; do
        if [[ -n "$got" ]]; then
            if proc_ignores "$main" "$num"; then
                # Taken, or the shell is past the point where it may be
                # interrupted (it ignores the three for its last steps).
                got="" due=0
            elif ((due == 0)); then
                due=$((SECONDS + 2))
            elif ((SECONDS >= due)); then
                kill -s "$got" "$main" 2>/dev/null
                due=$((SECONDS + 1))
            fi
        fi
        read -r -t 0.2 -u "$nap" _
    done
    exit 0
}

# ---------------------------------------------------------------------------
# The EXIT trap of a session
# ---------------------------------------------------------------------------
on_exit() {
    local rc=$? state
    set +e
    trap '' INT TERM HUP
    [[ -z "$PAYLOAD_ISO" ]] || rm -f -- "${PAYLOAD_ISO:?}"
    # The reset watch ends with this script, on every way out.
    stop_reset_watch
    if [[ "$DONE" == true ]]; then
        exit "$rc"
    fi
    # Interrupted between starting the holder and recording its pid.
    if [[ -z "$HOLDER_PID" && "$HOLDER_STARTING" == true ]]; then
        HOLDER_PID=$!
    fi
    if [[ -z "$LOCK_FD" && -z "$HOLDER_PID" && "$ATTACHED" != true ]]; then
        # Nothing taken yet: a refusal keeps its status, a signal becomes 1.
        if ((rc > 128)); then
            rc=1
        fi
        exit "$rc"
    fi
    if [[ "$STARTED" == true ]]; then
        state="$(current_state)"
        # Started paused and never resumed (an interrupt, or a start that said
        # it failed but did start): it ran nothing, so it may be torn down --
        # destroy_never_resumed reads the state and the vCPUs' time again and
        # refuses anything not paused, or whose vCPUs ran. Paused after a
        # resume was tried, or found resumed by something else, it may have
        # run: never.
        if [[ "$state" == paused && "$RESUME_ATTEMPTED" == false && "$MAY_HAVE_RUN" != true ]]; then
            destroy_never_resumed || :
            state="$(current_state)"
        fi
        if [[ "$state" != "shut off" ]]; then
            # What reached the report since the last look is judged too: a
            # NOT engaged line in the last poll's interval is said.
            if [[ "$RESUME_ATTEMPTED" == true ]]; then
                check_guard final "$state"
            fi
            keep_session "${KEEP_REASON:-the driver stopped while the recovery OS is $state}" "$state"
            session_exit 3
        fi
        # It ran and is off: its report is judged before giving the disk back
        # takes the report away with the guard.
        if [[ "$RESUME_ATTEMPTED" == true ]]; then
            check_guard off
        fi
    fi
    if ! return_disk; then
        keep_after_failure
        session_exit 4
    fi
    # Both ways to a destroy end here (a start that did not carry the guard,
    # and a session stopped while paused): the one place that says what it
    # means.
    if [[ "$DESTROYED" == true ]]; then
        warn "session for $LABEL ended; the disk is the host's again and nothing is held. $(never_ran_text)"
        session_exit 1
    fi
    if [[ "$GUARD_FAILED" == true && "$VERDICT" != no ]]; then
        warn "session for $LABEL ended early; the disk is the host's again and nothing is held -- but the session guard did not confirm on a \"$VERDICT\" record (${GUARD_RESULT#NOT confirmed: }): look at the recovery OS's journal for what ran (journalctl -b -1 inside it, at its next boot)"
        session_exit 6
    fi
    if [[ "$RESUME_ATTEMPTED" == true ]]; then
        log "session guard: $GUARD_RESULT"
    fi
    log "session for $LABEL ended early; the disk is the host's again and nothing is held"
    # A guard that did not confirm on a "no" record: as a finished session.
    if [[ "$GUARD_FAILED" == true ]]; then
        session_exit 5
    fi
    session_exit 1
}

# ---------------------------------------------------------------------------
# session
# ---------------------------------------------------------------------------
parse_session_args() {
    local mode_given=""
    while (($#)); do
        case "$1" in
            --dry-run) DRY_RUN=true ;;
            --accept-boot-record-risk) ACCEPT_BOOT_RISK=true ;;
            --timeout)
                (($# >= 2)) || usage
                TIMEOUT_MIN=$2
                shift
                ;;
            --timeout=*) TIMEOUT_MIN=${1#*=} ;;
            --wait-lock)
                (($# >= 2)) || usage
                WAIT_LOCK_MIN=$2
                shift
                ;;
            --wait-lock=*) WAIT_LOCK_MIN=${1#*=} ;;
            --unattended) UNATTENDED=true ;;
            --detach) DETACH=true ;;
            --package | --package-sha256)
                (($# >= 2)) || usage
                if [[ "$1" == --package ]]; then PACKAGE_FILE=$2; else PACKAGE_SHA=$2; fi
                shift
                ;;
            --mode)
                (($# >= 2)) || usage
                mode_given=$2
                shift
                ;;
            --mode=*) mode_given=${1#*=} ;;
            -*) usage ;;
            *)
                if [[ -z "$TARGET_ARG" ]]; then
                    TARGET_ARG=$1
                elif [[ -z "$TARGET_ARG2" ]]; then
                    TARGET_ARG2=$1
                else
                    usage
                fi
                ;;
        esac
        shift
    done
    [[ -n "$TARGET_ARG" ]] || usage
    if [[ -n "$PACKAGE_FILE$PACKAGE_SHA" ]]; then
        # Absolute: --detach runs the session from another directory. One
        # drive on the command line, so a package given there is proven on
        # one before the next. The configured package is not held to that: it
        # reaches both drives of a two-drive run, in a parallel run at once.
        if [[ "$PACKAGE_FILE" != /* || ! "$PACKAGE_SHA" =~ ^[0123456789abcdef]{64}$ || "$UNATTENDED" != true || -n "$TARGET_ARG2" ]]; then
            printf 'recovery-os-vm.sh: --package takes an absolute path, with --package-sha256 (64 lower-case hex digits), for an --unattended session of one drive\n' >&2
            exit 2
        fi
    fi
    if [[ -n "$mode_given" ]]; then
        if [[ -z "$TARGET_ARG2" ]]; then
            printf 'recovery-os-vm.sh: --mode is for a session of two drives (session A B --mode sequential|parallel)\n' >&2
            exit 2
        fi
        case "$mode_given" in
            sequential | parallel) PAIR_MODE=$mode_given ;;
            *)
                printf 'recovery-os-vm.sh: --mode takes sequential or parallel\n' >&2
                exit 2
                ;;
        esac
    fi
    if [[ -n "$TIMEOUT_MIN" && ! "$TIMEOUT_MIN" =~ ^[123456789][[:digit:]]*$ ]]; then
        printf 'recovery-os-vm.sh: --timeout takes a whole number of minutes, at least 1\n' >&2
        exit 2
    fi
    if [[ "$DRY_RUN" == true && -n "$TIMEOUT_MIN" ]]; then
        printf 'recovery-os-vm.sh: --timeout has no meaning with --dry-run (nothing is booted)\n' >&2
        exit 2
    fi
    if [[ -n "$WAIT_LOCK_MIN" && ! "$WAIT_LOCK_MIN" =~ ^[123456789][[:digit:]]*$ ]]; then
        printf 'recovery-os-vm.sh: --wait-lock takes a whole number of minutes, at least 1\n' >&2
        exit 2
    fi
    if [[ "$DRY_RUN" == true && -n "$WAIT_LOCK_MIN" ]]; then
        printf 'recovery-os-vm.sh: --wait-lock has no meaning with --dry-run (nothing is booted, and the lock is only tried)\n' >&2
        exit 2
    fi
    if [[ "$DRY_RUN" == true && "$DETACH" == true ]]; then
        printf 'recovery-os-vm.sh: --detach has no meaning with --dry-run (its answer is for this terminal)\n' >&2
        exit 2
    fi
    # A drive's session of a two-drive run: its mode, and what the run holds.
    case "${DAS_RECOVERY_VM_MODE:-}" in
        "") ;;
        sequential | parallel)
            if [[ -n "$TARGET_ARG2" || -z "${DAS_RECOVERY_VM_LOCK_FD:-}" ]]; then
                printf 'recovery-os-vm.sh: DAS_RECOVERY_VM_MODE is set only by a two-drive run, for one drive, with its lock\n' >&2
                exit 2
            fi
            RUN_MODE=$DAS_RECOVERY_VM_MODE
            ;;
        *)
            printf 'recovery-os-vm.sh: DAS_RECOVERY_VM_MODE takes sequential or parallel\n' >&2
            exit 2
            ;;
    esac
    if [[ -n "${DAS_RECOVERY_VM_EGRESS_HELD:-}" ]]; then
        if [[ -z "${DAS_RECOVERY_VM_LOCK_FD:-}" ]]; then
            printf 'recovery-os-vm.sh: DAS_RECOVERY_VM_EGRESS_HELD is set only by a two-drive run\n' >&2
            exit 2
        fi
        EGRESS_HELD=true
    fi
    if [[ -n "${DAS_RECOVERY_VM_CAUSE_FILE:-}" ]]; then
        if [[ "$RUN_MODE" != sequential ]]; then
            printf 'recovery-os-vm.sh: DAS_RECOVERY_VM_CAUSE_FILE is set only by a sequential two-drive run\n' >&2
            exit 2
        fi
        CAUSE_FILE=$DAS_RECOVERY_VM_CAUSE_FILE
    fi
}

# Ask the recovery OS to power off (ACPI) because of $1, again every
# RESEND_SECS -- one asked while it is in its firmware, boot menu or
# initramfs is dropped -- and wait until it has. Never destroyed: it may be in
# the middle of an update. Not off within GRACE_SECS: the session is kept
# (exit 3). $2: why -- "timeout" (the operator's --timeout: an update may
# still be running, which is said) or "guard" (it did not confirm).
request_shutdown() {
    local out deadline state next=0 start=$SECONDS
    deadline=$((SECONDS + GRACE_SECS))
    while :; do
        if ((SECONDS >= next)); then
            SHUTDOWN_ASKED=$((SHUTDOWN_ASKED + 1))
            log "$1: asking the recovery OS to shut down$( ((SHUTDOWN_ASKED > 1)) && printf ' (request %s)' "$SHUTDOWN_ASKED")"
            if ! out="$(virsh_ shutdown "$DOMAIN" 2>&1)"; then
                warn "virsh shutdown: $out"
            fi
            next=$((SECONDS + RESEND_SECS))
        fi
        sleep "$POLL_SECS"
        SHUTDOWN_SECS=$((SECONDS - start))
        state="$(current_state)"
        # A look like any other: a slow power-off is not a gap between two.
        guard_clock_tick "$state"
        if [[ "$state" == "shut off" ]]; then
            log "the recovery OS shut down on request"
            return 0
        fi
        keep_claim || :
        ((SECONDS < deadline)) || break
    done
    KEEP_REASON="it did not power off within $(format_duration "$GRACE_SECS") of the shutdown request ($1)"
    if [[ "$2" == timeout ]]; then
        KEEP_REASON+=" -- it may still be updating"
    fi
    exit 3
}

wait_for_poweroff() {
    local deadline=0 last="running" state
    if [[ -n "$TIMEOUT_MIN" ]]; then
        deadline=$((SECONDS + TIMEOUT_MIN * MINUTE_SECS))
    fi
    log "waiting for the recovery OS to be shut down in its VM, the drive stays on (state polled every ${POLL_SECS}s; the session guard must report within $(format_duration "$GUARD_SECS")${TIMEOUT_MIN:+; shutdown requested after $TIMEOUT_MIN minute(s)})"
    while :; do
        sleep "$POLL_SECS"
        state="$(current_state)"
        if [[ "$state" != "$last" ]]; then
            log "domain state: $last -> $state"
            last=$state
        fi
        if [[ "$state" == "shut off" ]]; then
            return 0
        fi
        keep_claim || :
        check_guard running "$state"
        if [[ "$GUARD_SHUT_DOWN" == true ]]; then
            return 0
        fi
        if ((deadline > 0 && SECONDS >= deadline)); then
            request_shutdown "the --timeout of $TIMEOUT_MIN minute(s) has passed" timeout
            return 0
        fi
    done
}

# Why this session needs a look -- the causes of its exit 5 -- one word per
# line, in the summary's order; nothing when there is none. The one list
# both session_status and a sequential two-drive run read (bd 8249, decision
# 9): the run goes on to its second drive only past causes that stayed in
# this session (pair_judge_causes), so a new one is added here AND classified
# there, or it stops the run.
exit5_causes() {
    ((HOLDER_LOSSES == 0)) || echo claim-lost
    [[ "$REENUMERATED" != true ]] || echo reenumerated
    if ((${#BOOT_OVERRIDES[@]} > 0)); then
        if [[ "$DRY_RUN" == true ]]; then echo dry-run-override; else echo boot-override; fi
    fi
    [[ "$DRY_RUN" != true ]] || return 0
    [[ "$GUARD_FAILED" != true ]] || echo guard-unconfirmed-no
    [[ -z "$GUARD_LEFT" ]] || echo guard-left
    ((${#UNMASKABLE[@]} == 0)) || echo unmaskable-units
    ((SILENCES == 0)) || echo reporter-silent
    [[ -z "$RESET_WATCH_DOWN" ]] || echo reset-watch-stopped
    ((${#REPORT_LOSSES[@]} == 0)) || echo report-lines-lost
    ((G_GAP_SECS == 0)) || echo clock-gap
    [[ "$EGRESS_RESULT" != "NOT taken out"* ]] || echo egress-not-removed
    [[ -z "$SLOT_WARNING" ]] || echo slot-not-refreshed
    # In this drive's own VM definition: a two-drive run goes on past it.
    [[ -z "$PACKAGE_LEFT" ]] || echo package-cdrom-left
    [[ "$SCAN_RESULT" != FAILED* ]] || echo scan-failed
    # A drive that re-enumerated is looked at under both names.
    case "$MOUNT_RESULT" in
        *"MOUNTED: "*) echo mounted-after ;;
        *unknown*) echo mount-unknown ;;
        "no partition mounted"*) ;;
        *) echo mount-unknown ;;
    esac
}

# A sequential two-drive run's drive: write its exit-5 causes ($1 its exit
# status; none unless 5) where the run reads them. A file that cannot be
# written is said: the run then finds none and stops, the cautious way.
write_causes() {
    local tmp
    [[ -n "$CAUSE_FILE" ]] || return 0
    tmp="$CAUSE_FILE.tmp.$$"
    if ! { if [[ "$1" == 5 ]]; then exit5_causes; fi; } >"$tmp" 2>/dev/null || ! mv -f -- "$tmp" "$CAUSE_FILE"; then
        rm -f -- "${tmp:?}"
        warn "could not write this session's exit-5 causes to $CAUSE_FILE: the two-drive run will not start the other drive"
    fi
}

# 6 when the session guard did not confirm on a record that does not rule
# btrbk out; 5 when a session ended, everything given back, but something
# needs a look; else 0.
session_status() {
    if [[ "$GUARD_FAILED" == true && "$VERDICT" != no ]]; then
        echo 6
    elif [[ -n "$UNATTENDED_FAILED" ]]; then
        echo 7
    elif [[ -n "$(exit5_causes)" ]]; then
        echo 5
    else
        echo 0
    fi
}

# The system service unit this process is in -- the last component of its
# unified-hierarchy cgroup path when that is a .service -- else nothing (a
# login session's scope, a transient scope, a container's root). Fails when
# the cgroup cannot be read: the caller refuses, never guesses "no unit".
own_service_unit() {
    local line unit=""
    [[ -r "$CGROUP_FILE" ]] || return 1
    while IFS= read -r line; do
        [[ "$line" == 0::* ]] || continue
        unit=${line##*/}
    done <"$CGROUP_FILE" || return 1
    [[ "$unit" == *.service ]] || return 0
    printf '%s\n' "$unit"
}

# Refuse to be the main process of a unit that would be left failed by a
# session's outcome (header: "The unit a session runs in"). Judged before
# the lock, the record and the drive: a refusal here changes nothing.
check_own_unit() {
    local unit props line main="" success="" restart="" code missing=()
    unit="$(own_service_unit)" || refuse "cannot read $CGROUP_FILE, so whether this session is the main process of a service unit -- one cachyos-sentinel would restart when a warned or failed session leaves it failed -- cannot be told"
    [[ -n "$unit" ]] || return 0
    props="$(systemctl show -p MainPID -p SuccessExitStatus -p Restart -- "$unit" 2>&1)" || refuse "this session runs in $unit, and its properties cannot be read (systemctl said: $props) -- so whether a warned or failed session would leave it failed, for cachyos-sentinel to run again, cannot be told"
    while IFS= read -r line; do
        case "$line" in
            MainPID=*) main=${line#*=} ;;
            SuccessExitStatus=*) success=${line#*=} ;;
            Restart=*) restart=${line#*=} ;;
        esac
    done <<<"$props"
    # The unit's main process, or a child of it (the helper's job, a shell in
    # a service): only the main process's exit is the unit's result.
    [[ "$main" == "$$" ]] || return 0
    for code in $SESSION_OUTCOME_EXITS; do
        case " $success " in
            *" $code "*) ;;
            *) missing+=("$code") ;;
        esac
    done
    if ((${#missing[@]} > 0)); then
        refuse "this session is the main process of $unit, which counts a session that exits ${missing[*]} as a failed unit (SuccessExitStatus=${success:-nothing}): cachyos-sentinel restarts failed units, and a restarted session boots the recovery drive again and replaces its pre-update snapshot (2026-10-10). Start it with $SELF session ... --detach, or give the unit SuccessExitStatus=$SESSION_OUTCOME_EXITS and Restart=no"
    fi
    if [[ "$restart" != no ]]; then
        refuse "this session is the main process of $unit, which has Restart=$restart: systemd itself would run the session again. Start it with $SELF session ... --detach, or give the unit Restart=no"
    fi
}

# session --detach: the same session, as the main process of a transient
# unit that no outcome of it leaves failed, and that is unloaded when it
# ends (--collect) -- nothing for cachyos-sentinel, or anyone, to restart.
# The DAS_RECOVERY_* and DAS_CONFIG settings of this environment go with it
# (a unit starts with none); nothing else does. Prints the unit's name.
run_detached() {
    local command=$1 arg args=() name unit var setenv=()
    shift
    require_root
    if ! command -v systemd-run >/dev/null; then
        refuse "systemd-run is not available: --detach starts the session in a transient unit, and there is no other way to make one"
    fi
    for arg in "$@"; do
        [[ "$arg" == --detach ]] || args+=("$arg")
    done
    name="$TARGET_ARG${TARGET_ARG2:+-$TARGET_ARG2}"
    if [[ ! "$name" =~ ^[${ASCII_LETTERS}[:digit:]:_.-]+$ ]]; then
        refuse "the label '$name' has characters a systemd unit name cannot carry"
    fi
    unit="das-recovery-os-$command-$name-$(date +%Y%m%d-%H%M%S)"
    for var in $(compgen -e -- DAS_RECOVERY_) DAS_CONFIG; do
        [[ -n "${!var+set}" ]] && setenv+=("--setenv=$var=${!var}")
    done
    if ! systemd-run --unit="$unit" --description="recovery OS $command $name (recovery-os-vm.sh --detach)"         --property="SuccessExitStatus=$SESSION_OUTCOME_EXITS" --property=Restart=no --collect --quiet         --expand-environment=no "${setenv[@]}" -- "$SELF" "$command" "${args[@]}"; then
        refuse "systemd-run could not start the $command's unit $unit"
    fi
    log "$command started as $unit.service: follow it with journalctl -fu $unit; its outcome goes to the history ($SELF history)"
    printf '%s\n' "$unit"
    exit 0
}

cmd_session() {
    RESULT_CONTEXT=true
    parse_session_args "$@"
    if [[ "$DETACH" == true ]]; then
        run_detached session "$@"
    fi
    check_own_unit
    if [[ -n "$TARGET_ARG2" ]]; then
        cmd_session_pair "$TARGET_ARG" "$TARGET_ARG2"
    fi
    require_root
    # No fallback: a holder in the login session ends with it, taking the
    # claim and the lock while the VM may still use the disk.
    if ! command -v systemd-run >/dev/null; then
        refuse "systemd-run is not available: the disk holder must run in a scope of its own, outside your login session, and there is no other way to put it there"
    fi
    if ! command -v jq >/dev/null; then
        refuse "jq is not installed: the boot-record check reads the record with it, and no session starts without that check"
    fi
    load_targets
    resolve_label "$TARGET_ARG"
    if [[ "$RUN_MODE" != single ]]; then
        LOG_PREFIX="[$LABEL] "
        subsection "$LABEL"
    else
        section "recovery-OS session: $LABEL$([[ "$DRY_RUN" == true ]] && printf ' (dry run)') -- $(local_time "$(date +%s)")"
    fi
    if [[ ! "$LABEL" =~ ^[${ASCII_LETTERS}[:digit:]:_.-]+$ ]]; then
        refuse "the label '$LABEL' has characters a systemd unit name cannot carry"
    fi
    if [[ "$UNATTENDED" == true ]] && ! command -v base64 >/dev/null; then
        refuse "base64 is not installed: an unattended session reads the guest agent's answers with it"
    fi
    use_configured_package
    if [[ -n "$PACKAGE_FILE" ]]; then
        package_preflight
    elif [[ "$UNATTENDED" == true ]]; then
        row package "none configured ([recovery_os].package): the drive's das-backup-manager stays as it is"
    fi
    # Wait (--wait-lock) BEFORE the record is read: what a scheduled session
    # waits for is usually the backup, and that run rewrites the record, the
    # mount and the units the guard masks. As in the two-drive run, every
    # check below reads the state after the wait.
    wait_for_lock
    check_boot_record
    build_guard
    # Every unit the record names must be masked when it says btrbk may (or,
    # let through, will) run: a name past the limit, or one that cannot be
    # put into a credential, is a runner left free. Not for --accept-boot-
    # record-risk to let through: it is the guard, not the record, that fails.
    if ((${#UNMASKABLE[@]} > 0)) && [[ "$VERDICT" != no ]]; then
        refuse "the boot record says btrbk $VERDICT run when this OS boots, and names units the session guard cannot mask: ${UNMASKABLE[*]} -- put them right in the recovery OS on bare metal (see the disaster recovery guide), then let a backup run record it again"
    fi
    resolve_disk
    row drive "$DISK ($DISK_DEV), matched by serial$([[ "$DRY_RUN" == true ]] && printf ' -- dry run')"
    check_units
    check_not_mounted
    check_domain_idle
    check_no_live_holder
    make_state_dir || refuse "cannot create $STATE_DIR"

    SESSION_START=$SECONDS
    arm_session_traps

    take_lock
    if [[ "$DRY_RUN" != true ]]; then
        # From here every end of this session is written into the history.
        SESSION_EPOCH=$(date +%s)
        HISTORY_ARMED=true
    fi
    if [[ "$UNATTENDED" == true ]]; then
        progress preflight ok "lock taken; unattended, $RUN_MODE"
    else
        progress preflight ok "lock taken; attended, $RUN_MODE"
    fi
    clear_host_mounts
    if ! start_holder; then
        refuse "could not hold $DISK ($HOLDER_FAILURE)"
    fi

    if [[ "$DRY_RUN" == true ]]; then
        log "dry run: the disk that would be attached to $DOMAIN:"
        disk_xml "$DISK"
        trap '' INT TERM HUP
        if ! return_disk; then
            keep_after_failure
            DONE=true
            print_result 4
            exit 4
        fi
        DONE=true
        log "dry run: the session guard must report within $(format_duration "$GUARD_SECS") of the start, and of every reset; silence after that is a warning"
        log "dry run done: lock taken and released, holder started and stopped, nothing defined or attached"
        if ((${#BOOT_OVERRIDES[@]} > 0)); then
            warn "dry run: the boot-record check was overridden (--accept-boot-record-risk) -- exit 5"
            write_causes 5
            print_result 5
            exit 5
        fi
        print_result 0
        exit 0
    fi

    define_guard
    attach_disk
    [[ -z "$PACKAGE_FILE" ]] || attach_package
    # A USB disk that re-enumerated since the claim is another device now.
    if [[ "$(readlink -f -- "$DISK")" != "$DISK_DEV" ]]; then
        refuse "$DISK no longer leads to $DISK_DEV (the drive re-enumerated) -- start again"
    fi
    if [[ "$EGRESS_HELD" != true ]]; then
        egress_add
    fi
    progress start start "booting $DOMAIN from $DISK"
    start_guarded
    progress start ok "the recovery OS is booting"
    log "the recovery OS is booting from $DISK"
    log "console: virt-viewer --connect $LIBVIRT_URI --attach $DOMAIN (its VNC is a libvirt-private socket; '$SELF screenshot $LABEL <file.png>' works too)"
    log "serial console: virsh --connect $LIBVIRT_URI console $DOMAIN"

    if [[ "$UNATTENDED" == true ]]; then
        run_unattended
    else
        log "inside it, before updating: systemctl stop das-vm-guard; after: pacman -Qkk btrbk must find 0 altered files, then systemctl start das-vm-guard"
        progress wait start "waiting for the recovery OS to be shut down in its VM (the drive stays on)"
        wait_for_poweroff
    fi
    # It may have reported between two looks, or never.
    check_guard off

    log "the recovery OS powered off after $(format_duration $((SECONDS - VM_START))) -- giving $DISK back to the host"
    progress giveback start
    trap '' INT TERM HUP
    if ! return_disk; then
        keep_after_failure
        DONE=true
        session_exit 4
    fi
    DONE=true
    progress giveback ok "detached; $HOLDER_RESULT; egress rule $EGRESS_RESULT"
    local claim="held throughout" warnings=() w lines="" joined="" asked="" unattended_line=""
    if ((HOLDER_LOSSES > 0)) && [[ "$CLAIM_GAP" == true ]]; then
        claim="LOST $HOLDER_LOSSES time(s); NOT claimed again -- see the warnings above"
        warnings+=("the claim was lost and not taken again: until the recovery OS was off, nothing kept this host off the drive")
    elif ((HOLDER_LOSSES > 0)); then
        claim="LOST $HOLDER_LOSSES time(s) and claimed again -- see the warnings above"
    fi
    if [[ "$REENUMERATED" == true ]]; then
        warnings+=("the disk re-enumerated during the session; the claim was on the old device")
    fi
    for w in "${BOOT_OVERRIDES[@]}"; do
        warnings+=("the boot-record check was overridden (--accept-boot-record-risk): $w")
    done
    if [[ "$GUARD_FAILED" == true && "$VERDICT" == no ]]; then
        warnings+=("the session guard did not confirm (${GUARD_RESULT#NOT confirmed: }): only the boot record's \"no\" stood between btrbk and the backups on this drive")
    elif [[ "$GUARD_FAILED" == true ]]; then
        # Not inside the assignment: there a false test would be its status.
        if [[ "$GUARD_SHUT_DOWN" == true ]]; then
            asked=", so the recovery OS was asked to shut down"
        fi
        warnings+=("the session guard did not confirm on a \"$VERDICT\" record$asked: look at its journal for what ran (journalctl -b -1 inside it, at its next boot)")
    fi
    if [[ -n "$GUARD_LEFT" ]]; then
        warnings+=("the session guard is still in $DOMAIN's definition ($GUARD_LEFT): once it is shut off, run $SELF define")
    fi
    if ((${#UNMASKABLE[@]} > 0)); then
        warnings+=("the boot record names units the guard cannot mask: ${UNMASKABLE[*]} -- it says nothing runs btrbk at boot, but put them right before the next session")
    fi
    if ((SILENCES > 0)); then
        warnings+=("the session guard's reporter went silent $(count_of "$SILENCES" time) (the longest $(format_duration "$SILENCE_LONGEST")) with no reset of the VM: its reporter stopped, or the recovery OS hung -- the guard does not depend on it, and nothing was stopped for it")
    fi
    if [[ -n "$RESET_WATCH_DOWN" ]]; then
        warnings+=("the reset watch stopped ($RESET_WATCH_DOWN): from then, silence counted as a boot without the guard")
    fi
    for w in "${REPORT_LOSSES[@]}"; do
        warnings+=("the session guard's report: $w")
    done
    if ((G_GAP_SECS > 0)); then
        warnings+=("$(format_duration "$G_GAP_SECS") passed in $(count_of "$G_GAPS" gap) between two looks at the recovery OS, and the guard's deadlines and its silence did not count it: a host suspend (the recovery OS did not run either), or this script stopped (a Ctrl-Z) -- and then the recovery OS ran that long unwatched, every deadline moved out by as much; its report was still read in full after the gap")
    fi
    if [[ "$EGRESS_RESULT" == "NOT taken out"* ]]; then
        warnings+=("the egress rule was $EGRESS_RESULT")
    fi
    if [[ -n "$PACKAGE_LEFT" ]]; then
        warnings+=("the package cdrom is still in $DOMAIN's definition ($PACKAGE_LEFT): run $SELF session-end $LABEL, or the next session refuses")
    fi
    if [[ -n "$SLOT_WARNING" ]]; then
        warnings+=("slot B (the previous kernel set) $SLOT_WARNING -- the upgrade went on; the previous-root entries name what they boot")
    fi
    for w in "${warnings[@]}"; do
        lines+=$'\n'"  Warnings      $w"
        joined+="; $w"
    done
    if [[ "$UNATTENDED" == true && -n "$UNATTENDED_FAILED" ]]; then
        unattended_line=$'\n'"  Unattended    STOPPED at $UNATTENDED_FAILED -- the recovery OS was powered off; nothing after that step ran"
        if [[ -n "$UNATTENDED_HALF" ]]; then
            unattended_line+=$'\n'"  Unattended    WARNING: $UNATTENDED_HALF"
        fi
    elif [[ "$UNATTENDED" == true ]]; then
        unattended_line=$'\n'"  Unattended    every step done; rebooted into kernel ${KERNEL:-unknown}"
    fi
    cat <<EOF
Session done -- $LABEL
  Disk          $DISK ($DISK_DEV)
  VM ran        $(format_duration $((SECONDS - VM_START))); whole session $(format_duration $((SECONDS - SESSION_START)))$unattended_line
  Guard         $GUARD_RESULT
  Claim         $claim
  Given back    detached; $HOLDER_RESULT; btrfs device scan $SCAN_RESULT; $MOUNT_RESULT
  Egress rule   $EGRESS_RESULT
  Lock          released$lines
  Next          the next backup run reads the updated OS (RECOVERY OS in its report)
EOF
    logger -t "$LOG_TAG" -- "session for $LABEL done: guard $GUARD_RESULT; claim $claim; scan $SCAN_RESULT; $MOUNT_RESULT${UNATTENDED_FAILED:+; unattended update stopped at $UNATTENDED_FAILED}$joined" || :
    session_exit "$(session_status)"
}

# An unattended session given no --package installs the one config.toml names
# (bd DAS-Backup-Manager-eg4j.32): nobody is there to give one to a scheduled
# session or to the GUI's. What cannot be used is refused, naming the key: a
# drive silently not upgraded is what the key is there to prevent. An attended
# session never uses it.
use_configured_package() {
    [[ "$UNATTENDED" == true && -z "$PACKAGE_FILE" && -n "$CONFIG_PACKAGE$CONFIG_PACKAGE_SHA" ]] || return 0
    [[ "$CONFIG_PACKAGE" == /* && "$CONFIG_PACKAGE_SHA" =~ ^[0123456789abcdef]{64}$ ]] ||
        refuse "[recovery_os].package and [recovery_os].package_sha256 in $DAS_CONFIG go together: an absolute path, and the file's sha256 (64 lower-case hex digits)"
    [[ -f "$CONFIG_PACKAGE" && -r "$CONFIG_PACKAGE" ]] ||
        refuse "[recovery_os].package in $DAS_CONFIG: $CONFIG_PACKAGE is not a readable file"
    PACKAGE_FILE=$CONFIG_PACKAGE
    PACKAGE_SHA=$CONFIG_PACKAGE_SHA
    PACKAGE_CONFIGURED=true
}

# The three names a drive's marker says its backups by (load_targets reads
# them) are there and plain: for a session that installs a package and for a
# provision, before either holds or changes anything.
check_series() {
    local k v
    for k in SUBDIR ROOT STATE; do
        v="SERIES_$k"
        v=${!v}
        [[ -n "$v" ]] || refuse "btrdasd config dump-env names no $k series: $DAS_CONFIG needs exactly one source holding the root subvolume @ and its after_index state subvolume, or the drive's marker cannot say where the backups are"
        [[ "$v" =~ ^[${ASCII_LETTERS}[:digit:]._-]+(/[${ASCII_LETTERS}[:digit:]._-]+)*$ && ! "$v" =~ (^|/)\.\.?(/|$) && ("$k" == SUBDIR || "$v" != */*) ]] ||
            refuse "the $k series '$v' from $DAS_CONFIG is not a plain name"
    done
}

# A session's package, before anything is taken: the file, its hash, and what
# the drive's marker must say, checked as the installer checks it.
package_preflight() {
    local got
    command -v xorriso >/dev/null || refuse "xorriso is not installed (package libisoburn): the package cdrom cannot be built"
    [[ "$(basename -- "$PACKAGE_FILE")" =~ ^[${ASCII_LETTERS}[:digit:]._+-]+$ ]] ||
        refuse "the package's file name '$(basename -- "$PACKAGE_FILE")' is not one word (letters, digits, . _ + -): the step scripts name it unquoted"
    got="$(sha256_of "$PACKAGE_FILE")"
    if [[ "$got" != "$PACKAGE_SHA" ]]; then
        [[ "$PACKAGE_CONFIGURED" != true ]] ||
            refuse "[recovery_os].package_sha256 in $DAS_CONFIG is $PACKAGE_SHA, but the sha256 of $PACKAGE_FILE is $got"
        refuse "package sha256 is $got, not $PACKAGE_SHA"
    fi
    check_series
    row package "$(basename -- "$PACKAGE_FILE"), sha256 as $([[ "$PACKAGE_CONFIGURED" == true ]] && printf 'configured' || printf 'given')"
}

# The package on a cdrom of its own, into the domain's definition.
attach_package() {
    local tmp out
    mkdir -p -- "$PAYLOAD_DIR" || refuse "cannot create $PAYLOAD_DIR"
    tmp="$(mktemp -d)" || refuse "cannot make a directory for the package cdrom"
    PAYLOAD_ISO="$PAYLOAD_DIR/das-package-$LABEL-$(date +%Y%m%d-%H%M%S).iso"
    if ! cp -- "$PACKAGE_FILE" "$tmp/"; then
        rm -rf -- "${tmp:?}"
        refuse "cannot copy $PACKAGE_FILE into $tmp"
    fi
    if ! out="$(xorriso -as mkisofs -quiet -V DAS-PACKAGE -J -R -o "$PAYLOAD_ISO" "$tmp" 2>&1)"; then
        rm -rf -- "${tmp:?}"
        refuse "xorriso could not build $PAYLOAD_ISO: $(printable "$out")"
    fi
    rm -rf -- "${tmp:?}"
    # Set first: if the attach half-happens, the cleanup must look.
    PACKAGE_ISO=$PAYLOAD_ISO
    attach_cdrom "$PACKAGE_ISO" sdc 2 || refuse "$CDROM_WHY -- nothing was booted"
}

# Take the package cdrom out of the definition, if one may be in it. Never a
# reason to keep the disk: it is a read-only file of this host. $1 "last":
# after the guard went, whose removal defines the domain from the template
# again, so what is still there then stays, and is said.
detach_package() {
    [[ -n "$PACKAGE_ISO" ]] || return 0
    local f="$STATE_DIR/$LABEL.cdrom-sdc.xml"
    # session-end after a host reboot: the state directory went with /run.
    if [[ ! -e "$f" ]] && ! { make_state_dir && (umask 077 && cdrom_xml "$PACKAGE_ISO" sdc 2 >"$f"); }; then
        warn "cannot write $f"
    fi
    if detach_cdrom "$PACKAGE_ISO" sdc; then
        PACKAGE_ISO=""
        rm -f -- "${f:?}"
    elif [[ "${1:-}" == last ]]; then
        PACKAGE_LEFT=$CDROM_WHY
        warn "the package cdrom is still in $DOMAIN's definition: $CDROM_WHY. The next session refuses until it is out: $SELF session-end $LABEL"
    fi
}

# ---------------------------------------------------------------------------
# session-end
# ---------------------------------------------------------------------------
cmd_session_end() {
    local state xml attached=() src judged=0 rc
    require_root
    load_targets
    resolve_label "$1"
    resolve_os_state
    if read_record "$HOLDER_FILE"; then
        HOLDER_PID=$REC_PID
        DISK=$REC_DEV
    fi
    state="$(virsh_ domstate "$DOMAIN" 2>&1)" || refuse "cannot read the state of $DOMAIN: $state"
    if [[ "$state" != "shut off" ]]; then
        refuse "$DOMAIN is $state -- session-end never stops a running recovery OS. Shut it down from inside its VM (virt-viewer --connect $LIBVIRT_URI --attach $DOMAIN; the drive stays on), then run this again"
    fi
    xml="$(virsh_ dumpxml --inactive "$DOMAIN" 2>&1)" || refuse "cannot read $DOMAIN's definition: $xml"
    while IFS= read -r src; do
        # A package cdrom this script made for this drive (session --package).
        if [[ "$src" == "$PAYLOAD_DIR/das-package-$LABEL-"*.iso && "$src" != *$'\n'* ]]; then
            PACKAGE_ISO=$src
        elif [[ -n "$src" ]]; then
            attached+=("$src")
        fi
    done < <(disk_sources "$xml")
    # A session that ended before giving it back left its guard behind.
    if guard_in "$xml"; then
        GUARDED=true
    fi
    # The egress rule is taken out once no recovery OS runs: this one is
    # shut off; another drive's may still need it.
    if [[ -e "$EGRESS_FILE" ]] && ! other_domain_running; then
        EGRESS_OWNED=true
    fi
    if [[ -z "$DISK" && ${#attached[@]} -eq 0 && "$GUARDED" != true && ! -e "$GUARD_STATE_FILE" && -z "$PACKAGE_ISO" ]]; then
        stop_console_bridge
        if [[ "$EGRESS_OWNED" == true ]]; then
            egress_remove
        fi
        log "nothing to end for $LABEL: no holder record, no disk attached to $DOMAIN and no session guard"
        [[ "$EGRESS_RESULT" != "NOT taken out"* ]] || return 5
        return 0
    fi
    # The domain's definition changes only under the maintenance lock. This
    # session's holder holds it while it lives; with none alive, take it -- or
    # another session could be defining its own guard into the domain at this
    # very moment. Nothing to detach or redefine: no lock is needed (another
    # job may hold it, and a stale holder record can still be cleared).
    if ((${#attached[@]} > 0)) || [[ "$GUARDED" == true || -n "$PACKAGE_ISO" ]]; then
        if [[ -z "$HOLDER_PID" ]] || ! holder_alive "$HOLDER_PID" "$DISK"; then
            take_lock
        fi
    fi
    # The guard's report is judged before anything is removed: it is the only
    # record of whether btrbk could run in the recovery OS.
    if [[ "$GUARDED" == true || -e "$GUARD_STATE_FILE" ]]; then
        judge_saved_guard "$GUARD_STATE_FILE" "$GUARD_FILE" "$state" "$RESET_FILE"
        judged=$GJ_STATUS
        if ((judged == 0)); then
            log "session guard: $GJ_TEXT"
        else
            warn "session guard: $GJ_TEXT"
        fi
    fi
    if [[ -z "$DISK" && ${#attached[@]} -eq 0 ]]; then
        detach_package
        if [[ "$GUARDED" != true ]]; then
            keep_guard_report
            rm -f -- "${GUARD_XML_FILE:?}" "${GUARD_FILE:?}" "${GUARD_STATE_FILE:?}" "${RESET_FILE:?}"
            rm_guard_rotations
        elif remove_guard; then
            log "session-end: no disk to give back for $LABEL; the session guard was still in $DOMAIN's definition and is out of it now"
        elif ((judged == 0)); then
            judged=5
        fi
        detach_package last
        if [[ -n "$PACKAGE_LEFT" ]] && ((judged == 0)); then
            judged=5
        fi
        stop_console_bridge
        if [[ "$EGRESS_OWNED" == true ]]; then
            egress_remove
        fi
        if [[ "$EGRESS_RESULT" == "NOT taken out"* ]] && ((judged == 0)); then
            judged=5
        fi
        release_lock
        exit "$judged"
    fi
    if [[ -z "$DISK" ]]; then
        resolve_disk
    fi
    for src in "${attached[@]}"; do
        if [[ "$src" != "$DISK" ]]; then
            refuse "$DOMAIN holds $src, which is not $LABEL's disk ($DISK) -- end that session with its own label"
        fi
    done
    if ((${#attached[@]} > 0)); then
        ATTACHED=true
    fi
    # Whatever ran may have written the filesystem: rescan it. And unless its
    # state says it was never resumed, it may have changed the OS: record it.
    STARTED=true
    RESUME_ATTEMPTED=true
    if read_guard_state "$GUARD_STATE_FILE" && [[ -z "$GS_RESUMED" ]]; then
        RESUME_ATTEMPTED=false
    fi
    DISK_DEV="$(readlink -f -- "$DISK" 2>/dev/null)" || DISK_DEV=$DISK
    if ! return_disk; then
        keep_after_failure
        exit 4
    fi
    log "session-end: $LABEL's disk is the host's again (btrfs device scan $SCAN_RESULT; $MOUNT_RESULT)"
    log "DAS maintenance lock: $(lock_report)"
    rc=$(session_status)
    if ((judged > rc)); then
        rc=$judged
    fi
    exit "$rc"
}

# ---------------------------------------------------------------------------
# define, status, screenshot
# ---------------------------------------------------------------------------
# The checks every domain definition must pass before define replaces it: it
# is shut off, has no disk, and -- $2 "legacy" -- nothing else of a session or
# of libvirt's own that a retirement would lose. $1 the domain. Prints
# nothing; refuses.
check_redefinable() {
    local state xml sources out snaps
    state="$(virsh_ domstate "$1" 2>&1)" || refuse "cannot read the state of $1: $state"
    if [[ "$state" != "shut off" ]]; then
        refuse "$1 is $state -- define replaces or retires only a shut-off domain"
    fi
    xml="$(virsh_ dumpxml --inactive "$1" 2>&1)" || refuse "cannot read $1's definition: $xml"
    sources="$(disk_sources "$xml")"
    if [[ -n "$sources" ]]; then
        refuse "$1 has a disk attached (${sources//$'\n'/, }) -- a session was not ended: $SELF session-end <label>"
    fi
    [[ "${2:-}" == legacy ]] || return 0
    if guard_in "$xml"; then
        refuse "$1 still carries a session guard in its definition -- a session was not ended; end it with the release that started it, then run define again"
    fi
    out="$(virsh_ dominfo "$1" 2>&1)" || refuse "cannot read $1's information: $out"
    if ! grep -Eq '^Managed save:[[:space:]]+no$' <<<"$out"; then
        refuse "$1 has a managed-save image, or whether it has one cannot be told -- retiring it would throw that state away; that is your decision (virsh --connect $LIBVIRT_URI managedsave-remove $1), then run define again"
    fi
    snaps="$(virsh_ snapshot-list --name "$1" 2>&1)" || refuse "cannot list $1's snapshots: $snaps"
    if [[ -n "${snaps//[[:space:]]/}" ]]; then
        refuse "$1 has libvirt snapshots (${snaps//$'\n'/ }) -- define never retires a domain that has them; they are yours to keep or remove"
    fi
}

# Define one domain per role = "mirror" target from the template, and retire
# the shared domain of before (recovery-os-updater) once nothing is lost by
# it: shut off, no disk, no guard, no managed-save image, no snapshots. Every
# check, of every domain, comes before the first change. Only these names are
# ever touched: no other VM, and none of their snapshots, is read or changed.
cmd_define() {
    local label labels=() name out ids=() id legacy=false
    require_root
    # Both locks before the first check, the singleton first; given back on
    # every way out, refusals included (bd DAS-Backup-Manager-o1re). define
    # is never part of a two-drive run: no inherited descriptor counts here.
    unset DAS_RECOVERY_VM_LOCK_FD
    LOCK_JOB=define
    trap 'release_lock; release_singleton_lock' EXIT
    take_singleton_lock
    take_lock
    [[ -r "$DOMAIN_TEMPLATE" ]] || refuse "the domain template $DOMAIN_TEMPLATE is missing -- install the project (cmake --install) first"
    name="$(xml_value "$NAME_RE" "$DOMAIN_TEMPLATE")" || refuse "$DOMAIN_TEMPLATE names no domain"
    if [[ "$name" != "$DOMAIN_BASE" ]]; then
        refuse "$DOMAIN_TEMPLATE defines '$name', not $DOMAIN_BASE"
    fi
    # libvirt creates each VM's variable store from the firmware's template at
    # its first start, and keeps it afterwards; define never touches it.
    pick_firmware || refuse "$FW_FAILURE"
    load_targets
    for label in "${TARGET_LABELS[@]}"; do
        [[ "${T_ROLE[$label]}" != mirror ]] || labels+=("$label")
    done
    ((${#labels[@]} > 0)) || refuse "$DAS_CONFIG has no role = \"mirror\" target: there is no recovery drive to define a domain for"
    # Every check first.
    for label in "${labels[@]}"; do
        resolve_label "$label"
        domain_identity "$label"
        for id in "${ids[@]}"; do
            if [[ "$id" == "$D_UUID" || "$id" == "$D_MAC" ]]; then
                refuse "two recovery drives' domains would share an identity ($id) -- rename one target's label"
            fi
        done
        ids+=("$D_UUID" "$D_MAC")
        if virsh_ dominfo "$DOMAIN" >/dev/null 2>&1; then
            check_redefinable "$DOMAIN"
        fi
    done
    if virsh_ dominfo "$LEGACY_DOMAIN" >/dev/null 2>&1; then
        check_redefinable "$LEGACY_DOMAIN" legacy
        legacy=true
    fi
    for label in "${labels[@]}"; do
        resolve_label "$label"
        render_domain_xml || refuse "$RENDER_FAILURE"
        if virsh_ dominfo "$DOMAIN" >/dev/null 2>&1; then
            log "updating $DOMAIN (for $label) from $DOMAIN_TEMPLATE"
        else
            log "defining $DOMAIN (for $label) from $DOMAIN_TEMPLATE"
        fi
        out="$(virsh_ define --validate "$DOMAIN_XML" 2>&1)" || refuse "virsh define of $DOMAIN failed: $out"
        log "$out"
        if ! virsh_ dominfo "$DOMAIN" >/dev/null 2>&1; then
            refuse "virsh define reported success, but $DOMAIN is not defined"
        fi
        rm -f -- "${DOMAIN_XML:?}"
    done
    if [[ "$legacy" == true ]]; then
        # Its NVRAM goes with it: firmware state of that one VM, nothing of
        # either drive's (each drive's own boot entries live on its ESP).
        out="$(virsh_ undefine --nvram "$LEGACY_DOMAIN" 2>&1)" || refuse "could not retire the shared domain $LEGACY_DOMAIN: $out -- the per-drive domains are defined; run define again"
        if virsh_ dominfo "$LEGACY_DOMAIN" >/dev/null 2>&1; then
            refuse "virsh undefine reported success, but $LEGACY_DOMAIN is still defined"
        fi
        log "retired the shared domain $LEGACY_DOMAIN (one domain per recovery drive now): $out"
    fi
}

# One drive's domain, as status shows it: its state, attached disk and
# session guard (judged as session-end would, without removing anything).
# Sets ST_RC to 6 (5 on a "no" record) when its guard is not engaged or
# cannot be judged.
status_of_domain() {
    local state xml sources names
    ST_RC=0
    state="$(current_state)"
    printf 'Domain            %s (%s): %s\n' "$DOMAIN" "$LABEL" "$state"
    if captured xml virsh_ dumpxml "$DOMAIN"; then
        sources="$(disk_sources "$xml")"
        printf '  Attached disk   %s\n' "${sources:-none}"
    else
        printf '  Attached disk   unknown (virsh: %s)\n' "$xml"
    fi
    if ! xml="$(virsh_ dumpxml --inactive "$DOMAIN" 2>&1)"; then
        # Not defined at all is no guard; anything else cannot be told.
        if captured names virsh_ list --all --name && ! grep -qxF -- "$DOMAIN" <<<"$names"; then
            printf '  Session guard   none (%s is not defined: %s define)\n' "$DOMAIN" "$SELF"
        else
            printf '  Session guard   unknown (virsh: %s)\n' "$xml"
            ST_RC=6
        fi
    elif guard_in "$xml"; then
        if [[ ! -e "$GUARD_STATE_FILE" ]]; then
            printf '  Session guard   in the definition; cannot be judged: no session state for it (a session not ended, or a host restart cleared /run): session-end %s\n' "$LABEL"
            ST_RC=6
        else
            judge_saved_guard "$GUARD_STATE_FILE" "$GUARD_FILE" "$state" "$RESET_FILE"
            printf '  Session guard   in the definition; %s\n' "$GJ_TEXT"
            ST_RC=$GJ_STATUS
        fi
    else
        printf '  Session guard   none\n'
    fi
}

cmd_status() {
    local f any=false rc=0 label
    require_root
    load_targets
    for label in "${TARGET_LABELS[@]}"; do
        [[ "${T_ROLE[$label]}" == mirror ]] || continue
        resolve_label "$label"
        status_of_domain
        if ((ST_RC > rc)); then
            rc=$ST_RC
        fi
    done
    if virsh_ dominfo "$LEGACY_DOMAIN" >/dev/null 2>&1; then
        printf 'Domain            %s: %s -- the shared domain of before; %s define retires it\n' "$LEGACY_DOMAIN" "$(DOMAIN=$LEGACY_DOMAIN current_state)" "$SELF"
    fi
    shopt -s nullglob
    for f in "$STATE_DIR"/*.holder; do
        any=true
        if ! read_record "$f"; then
            printf 'Holder            %s: unreadable record\n' "$(basename -- "$f" .holder)"
        elif holder_alive "$REC_PID" "$REC_DEV"; then
            printf 'Holder            %s: pid %s, alive, claims %s%s\n' "$(basename -- "$f" .holder)" "$REC_PID" "$REC_DEV" \
                "${REC_UNIT:+, scope $REC_UNIT: $(systemctl is-active "$REC_UNIT" 2>/dev/null || :)}"
        else
            printf 'Holder            %s: pid %s NOT RUNNING (stale record for %s)\n' "$(basename -- "$f" .holder)" "$REC_PID" "$REC_DEV"
        fi
    done
    shopt -u nullglob
    if [[ "$any" != true ]]; then
        printf 'Holder            none\n'
    fi
    printf 'Maintenance lock  %s\n' "$(lock_report)"
    printf 'Egress rule       %s\n' "$(egress_report)"
    # 6 (5 on a "no" record) when a guard's report says it is not engaged, or
    # cannot be judged.
    return "$rc"
}

cmd_screenshot() {
    local out=$2 state tmp err
    require_root
    load_targets
    resolve_label "$1"
    state="$(current_state)"
    if [[ "$state" != running ]]; then
        refuse "$DOMAIN is $state -- a screenshot needs it running"
    fi
    take_screenshot "$out" || refuse "$SHOT_WHY"
    log "screenshot of $DOMAIN written to $out"
}

# $DOMAIN's screen as a PNG at $1: 1, with SHOT_WHY set, when not.
take_screenshot() {
    local tmp err
    SHOT_WHY=""
    tmp="$(mktemp -d)" || {
        SHOT_WHY="cannot make a directory for the screenshot"
        return 1
    }
    if ! err="$(virsh_ screenshot "$DOMAIN" "$tmp/screen" 2>&1)"; then
        rm -rf -- "${tmp:?}"
        SHOT_WHY="virsh screenshot failed: $err"
        return 1
    fi
    if ! err="$(magick "$tmp/screen" "png:$1" 2>&1)"; then
        rm -rf -- "${tmp:?}"
        SHOT_WHY="magick could not convert the screenshot: $err"
        return 1
    fi
    rm -rf -- "${tmp:?}"
}

# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------
check_knobs() {
    if [[ ! "$POLL_SECS" =~ ^[[:digit:]]+(\.[[:digit:]]+)?$ || ! "$POLL_SECS" =~ [123456789] || ! "$MINUTE_SECS" =~ ^[123456789][[:digit:]]*$ ||
        ! "$GRACE_SECS" =~ ^[123456789][[:digit:]]*$ || ! "$GUARD_SECS" =~ ^[123456789][[:digit:]]{0,5}$ || ! "$RESEND_SECS" =~ ^[123456789][[:digit:]]{0,4}$ ||
        ! "$CLOCK_GAP_SECS" =~ ^[123456789][[:digit:]]{0,5}$ || ! "$UPDATE_SECS" =~ ^[123456789][[:digit:]]{0,5}$ ||
        ! "$AGENT_SECS" =~ ^[123456789][[:digit:]]{0,5}$ || ! "$AGENT_GRACE_SECS" =~ ^[123456789][[:digit:]]{0,5}$ ||
        ! "$NET_SECS" =~ ^[123456789][[:digit:]]{0,5}$ || ! "$CARRIER_SECS" =~ ^[123456789][[:digit:]]{0,5}$ ]]; then
        printf 'recovery-os-vm.sh: DAS_RECOVERY_VM_POLL_SECS, _MINUTE_SECS, _GRACE_SECS, _GUARD_SECS, _RESEND_SECS, _CLOCK_GAP_SECS, _UPDATE_SECS, _AGENT_SECS, _AGENT_GRACE_SECS, _NET_SECS and _CARRIER_SECS take numbers above 0\n' >&2
        exit 2
    fi
    # It goes into a shell script in the recovery OS: letters, digits and
    # spaces only.
    if [[ -n "$EGRESS_ORG" && ! "$EGRESS_ORG" =~ ^[${ASCII_LETTERS}[:digit:]][${ASCII_LETTERS}[:digit:]\ ]*$ ]]; then
        printf 'recovery-os-vm.sh: DAS_RECOVERY_VM_EGRESS_ORG takes letters, digits and spaces (an AS number: AS64500)\n' >&2
        exit 2
    fi
    if [[ ! "$REPOS_FIRST" =~ ^[${ASCII_LETTERS}[:digit:]_-]*$ ]]; then
        printf "recovery-os-vm.sh: DAS_RECOVERY_VM_REPOS_FIRST takes letters, digits, '-' and '_' (a repository name's start: cachyos), or nothing\n" >&2
        exit 2
    fi
    if [[ -n "$TEST_ROOT" ]]; then
        warn "TEST ROOT (DAS_RECOVERY_VM_TEST_ROOT): host paths are under $TEST_ROOT -- this is NOT the lock backups take"
    fi
}

# ---------------------------------------------------------------------------
# provision: rebuild a drive's OS from the CachyOS live ISO, inside its VM
# ---------------------------------------------------------------------------

provision_parse_args() {
    P_ISO="" P_PKG="" P_PKG_SHA="" P_KEYS="" P_ALSO=() P_UNDO=false
    while (($#)); do
        case "$1" in
            --iso | --package | --package-sha256 | --authorized-keys | --also-replace | --wait-lock)
                (($# >= 2)) || usage
                case "$1" in
                    --iso) P_ISO=$2 ;;
                    --package) P_PKG=$2 ;;
                    --package-sha256) P_PKG_SHA=$2 ;;
                    --authorized-keys) P_KEYS=$2 ;;
                    --also-replace) P_ALSO+=("$2") ;;
                    --wait-lock) WAIT_LOCK_MIN=$2 ;;
                esac
                shift
                ;;
            --undo) P_UNDO=true ;;
            --dry-run) DRY_RUN=true ;;
            --detach) DETACH=true ;;
            -*) usage ;;
            *)
                [[ -z "$TARGET_ARG" ]] || usage
                TARGET_ARG=$1
                ;;
        esac
        shift
    done
    [[ -n "$TARGET_ARG" && -n "$P_ISO" ]] || usage
    if [[ "$P_UNDO" != true ]]; then
        [[ -n "$P_PKG" && -n "$P_PKG_SHA" && -n "$P_KEYS" ]] || usage
    elif ((${#P_ALSO[@]} > 0)) || [[ -n "$P_PKG$P_PKG_SHA$P_KEYS" ]]; then
        usage
    fi
    if [[ -n "$WAIT_LOCK_MIN" && ! "$WAIT_LOCK_MIN" =~ ^[123456789][[:digit:]]*$ ]]; then
        printf 'recovery-os-vm.sh: --wait-lock takes a whole number of minutes, at least 1\n' >&2
        exit 2
    fi
    if [[ "$DRY_RUN" == true && ( "$DETACH" == true || -n "$WAIT_LOCK_MIN" ) ]]; then
        printf 'recovery-os-vm.sh: --detach and --wait-lock have no meaning with --dry-run (nothing is booted)\n' >&2
        exit 2
    fi
    local name
    for name in "${P_ALSO[@]}"; do
        [[ "$name" =~ ^@\.archive\.[${ASCII_LETTERS}[:digit:]._-]+$ && "$name" != *.replaced.* && "$name" != *.unbooted.* && "$name" != *.undone.* ]] ||
            refuse "--also-replace $name: only @.archive.* names, one per option"
    done
}

# The sha256 of file $1, or a refusal naming what could not be read.
sha256_of() {
    local out
    [[ -f "$1" && -r "$1" ]] || refuse "$1 is not a readable file"
    out="$(sha256sum -- "$1")" || refuse "cannot read $1 to check its sha256"
    printf '%s' "${out%% *}"
}

# Another drive's verdict, from the record check_boot_record reads, without
# its refusals: the verdict word, or "unreadable (<why>)".
record_verdict() {
    local out key value verdict="" entry=""
    if ! out="$(jq -r --arg label "$1" "$BOOT_RECORD_JQ" 2>&1 <"$OS_STATE_FILE")"; then
        printf 'unreadable (%s)' "$(printable "$out")"
        return
    fi
    while IFS=$'\t' read -r key value; do
        case "$key" in
            entry) entry=$value ;;
            verdict) verdict=$value ;;
        esac
    done <<<"$out"
    if [[ "$entry" != present ]]; then
        printf 'absent'
    else
        printf '%s' "${verdict:-unreadable (no verdict)}"
    fi
}

# Never two recovery drives down at once: every other mirror drive must be a
# usable fallback while this one is rebuilt (operator, 2026-10-13). Its last
# session ended clean or with warnings (it booted, updated, gave the disk
# back; none at all is a warning); its boot record says no or may -- "may" is
# the tracer unable to prove a negative, not a drive that does not boot.
# Refused: a failed or kept session, a "will" record (booted in an emergency
# it would run btrbk against the backups), an absent or unreadable record.
check_other_drives() {
    local other last outcome stopped verdict
    read_history || refuse "$HISTORY_FAILURE"
    for other in "${TARGET_LABELS[@]}"; do
        [[ "${T_ROLE[$other]}" == mirror && "$other" != "$LABEL" ]] || continue
        last="$(jq -r --arg l "$other" 'select(.label == $l) | [.outcome, (.stopped_at // "")] | @tsv' <<<"$HISTORY_LINES" | tail -n 1)" ||
            refuse "cannot read $other's sessions from the history"
        if [[ -z "$last" ]]; then
            warn "$other has no session in the history: whether its OS works is known only from its boot record"
        else
            IFS=$'\t' read -r outcome stopped <<<"$last"
            [[ "$outcome" == clean || "$outcome" == warnings ]] ||
                refuse "$other's last session was $outcome${stopped:+ (stopped at $stopped)}: never two recovery drives down at once"
        fi
        verdict="$(record_verdict "$other")"
        case "$verdict" in
            no | may) ;;
            will) refuse "$other's boot record is will: booted in an emergency it would run btrbk against the backups -- not a fallback; never two recovery drives down at once" ;;
            *) refuse "$other's boot record is $verdict: never two recovery drives down at once" ;;
        esac
    done
}

provision_preflight() {
    local display installer
    require_root
    command -v jq >/dev/null || refuse "jq is not installed: provision reads the history and the boot records with it"
    load_targets
    # The new OS's account has no built-in name: without one, nothing is
    # looked at, held or booted. An undo creates no account and needs none.
    if [[ "$P_UNDO" != true && -z "$INSTALL_USER" ]]; then
        refuse "no account for the new OS is configured: set install_user under [recovery_os] in $DAS_CONFIG (the recovery OS's login user) -- nothing was touched"
    fi
    # An undo writes no marker either. The installer reads the series only after the
    # old OS is aside and partition 1 formatted (bd DAS-Backup-Manager-uk3v.11).
    [[ "$P_UNDO" == true ]] || check_series
    resolve_label "$TARGET_ARG"
    if [[ ! "$LABEL" =~ ^[${ASCII_LETTERS}[:digit:]:_.-]+$ ]]; then
        refuse "the label '$LABEL' has characters a systemd unit name cannot carry"
    fi
    section "recovery-OS provision: $LABEL$([[ "$DRY_RUN" == true ]] && printf ' (dry run)')$([[ "$P_UNDO" == true ]] && printf ' (undo)') -- $(local_time "$(date +%s)")"
    display="$(display_name_of "$LABEL")"
    [[ "$display" =~ [Bb]ay[[:space:]]*([[:digit:]]+) ]] ||
        refuse "no bay number in the display_name of $LABEL ('$display'): the ESP label and hostname are derived from it"
    P_BAY=${BASH_REMATCH[1]}
    [[ "$LABEL" =~ recovery-([ABCDEFGHIJKLMNOPQRSTUVWXYZ])- ]] || refuse "no drive letter in the label $LABEL (system-recovery-<A|B>-...)"
    P_LETTER=${BASH_REMATCH[1]}
    P_HOST="das-recovery-bay$P_BAY"
    P_ESP="RECOV-ESP-$P_BAY"
    [[ -r "$DAS_CONFIG" ]] || refuse "cannot read $DAS_CONFIG: the payload carries it for the installer's verify step"
    installer="$SCRIPT_DIR/recovery-os-install.sh"
    [[ -r "$installer" ]] || refuse "recovery-os-install.sh is not installed beside $SELF: the payload cdrom carries it"
    command -v xorriso >/dev/null || refuse "xorriso is not installed (package libisoburn): the payload cdrom cannot be built"
    P_ISO_GOT="$(sha256_of "$P_ISO")"
    [[ "$P_ISO_GOT" == "$ISO_SHA256" ]] || refuse "iso sha256 is $P_ISO_GOT, not the pinned $ISO_SHA256"
    if [[ "$P_UNDO" != true ]]; then
        [[ "$(basename -- "$P_PKG")" =~ ^[${ASCII_LETTERS}[:digit:]._+-]+$ ]] ||
            refuse "the package's file name '$(basename -- "$P_PKG")' is not one word (letters, digits, . _ + -): the installer's step scripts name it unquoted"
        P_PKG_GOT="$(sha256_of "$P_PKG")"
        [[ "$P_PKG_GOT" == "$P_PKG_SHA" ]] || refuse "package sha256 is $P_PKG_GOT, not $P_PKG_SHA"
        [[ -s "$P_KEYS" ]] || refuse "authorized-keys file is empty: a drive with sshd and no key is unreachable"
    fi
    P_UUID=${T_UUIDS[$LABEL]}
    [[ -n "$P_UUID" ]] || refuse "'$LABEL' has no mount_uuid in $DAS_CONFIG: the installer identifies partition 2 by it"
    [[ "$P_UNDO" == true ]] || provision_local_docs
    resolve_os_state
    if [[ "$P_UNDO" == true ]]; then
        undo_read_provision
    else
        check_other_drives
    fi
    wait_for_lock
    resolve_disk
    esp_part_partuuid
    check_units
    check_not_mounted
    check_domain_idle
    check_no_live_holder
    make_state_dir || refuse "cannot create $STATE_DIR"
}

# The installation's own filled-in recovery documents: every *.md in
# [recovery_os].local_docs_dir, as `btrdasd config dump-env` resolved it
# (default: the directory beside config.toml's, /etc/das-backup-docs; bd
# DAS-Backup-Manager-5237.6), carried on the payload for the installer to put
# at the same path on the drive. No directory, none -- not an error. A *.md
# that is not a regular file (a symlink, a directory) or whose name is not
# plain refuses provision here, before any drive is touched; so does a
# directory dump-env could not name, and documents still in docs/ beside
# config.toml, where versions before it kept them (setup --upgrade moves them).
provision_local_docs() {
    local dir f n legacy
    P_DOCS=()
    [[ -z "$LOCAL_DOCS_ERROR" ]] || refuse "the local recovery documents' directory: $LOCAL_DOCS_ERROR"
    dir=$LOCAL_DOCS_DIR
    [[ -n "$dir" ]] || refuse "btrdasd config dump-env named no DAS_RECOVERY_OS_LOCAL_DOCS_DIR: the installed btrdasd is older than this script -- install both from one build"
    # As config.rs local_docs_dir_is_valid: it reaches the installer's shell.
    [[ "$dir" =~ ^(/[${ASCII_LETTERS}[:digit:]._-]+)+$ && ! "$dir" =~ (^|/)\.\.?(/|$) ]] ||
        refuse "the local recovery documents' directory '$dir' is not an absolute path of letters, digits, . _ - and / with no . or .. component"
    legacy="$(dirname -- "$DAS_CONFIG")/docs"
    if [[ -e "$legacy" || -L "$legacy" ]]; then
        refuse "$legacy is where the local recovery documents were kept before; they now live in $dir -- run 'sudo btrdasd setup --upgrade', which moves them, then provision again"
    fi
    [[ -e "$dir" || -L "$dir" ]] || return 0
    [[ -d "$dir" && ! -L "$dir" ]] || refuse "$dir is not a directory: put the installation's recovery documents there, or nothing"
    for f in "$dir"/*.md; do
        [[ -e "$f" || -L "$f" ]] || continue
        n=${f##*/}
        [[ "$n" =~ ^[${ASCII_LETTERS}[:digit:]._-]+$ ]] || refuse "local document '$f': a name of letters, digits, . _ - only"
        [[ -f "$f" && ! -L "$f" && -r "$f" ]] || refuse "local document '$f' is not a readable regular file (a symlink or other): only regular files are carried"
        P_DOCS+=("$f")
    done
}

# undo: the newest provision of this drive in the history -- its stamp
# (PROVISION_STAMP) and the archives it also set aside (P_ALSO), which the
# installer's allowlist must see again exactly. None is a refusal.
undo_read_provision() {
    local row name
    read_history || refuse "$HISTORY_FAILURE"
    row="$(jq -c --arg l "$LABEL" 'select(.label == $l and .mode == "provision")' <<<"$HISTORY_LINES" | tail -n 1)" ||
        refuse "cannot read $LABEL's provisions from the history"
    if [[ -z "$row" ]]; then
        undo_from_capture
        return 0
    fi
    PROVISION_STAMP="$(jq -r '.stamp // empty' <<<"$row")" || PROVISION_STAMP=""
    [[ "$PROVISION_STAMP" =~ ^[[:digit:]]{8}-[[:digit:]]{6}$ ]] ||
        refuse "the newest provision of $LABEL in the history has no stamp of the form YYYYMMDD-HHMMSS ('$PROVISION_STAMP'): $(printable "$row")"
    mapfile -t P_ALSO < <(jq -r '.also_replace // [] | .[]' <<<"$row") || refuse "cannot read the archives of the provision $PROVISION_STAMP"
    for name in "${P_ALSO[@]}"; do
        [[ "$name" =~ ^@\.archive\.[${ASCII_LETTERS}[:digit:]._-]+$ && "$name" != *.replaced.* && "$name" != *.unbooted.* && "$name" != *.undone.* ]] ||
            refuse "the provision $PROVISION_STAMP of $LABEL names '$name' among its archives: not an @.archive.* name"
    done
}

# undo with no provision row (a driver that stopped before it wrote one): the
# newest capture directory, made before anything booted, names the stamp,
# and its also-replace file the archives.
undo_from_capture() {
    local cap newest name
    cap="$(dirname -- "$OS_STATE_FILE")/recovery-os-provision/$LABEL"
    newest="$(find "$cap" -mindepth 1 -maxdepth 1 -type d -printf '%f\n' 2>/dev/null | grep -E '^[[:digit:]]{8}-[[:digit:]]{6}$' | LC_ALL=C sort | tail -n 1)" || newest=""
    [[ -n "$newest" ]] || refuse "no provision of $LABEL in the history and no capture of one: nothing to undo"
    warn "no provision of $LABEL in the history (a driver that stopped before writing it); the capture $cap/$newest names it"
    PROVISION_STAMP=$newest
    P_ALSO=()
    if [[ -e "$cap/$newest/also-replace" ]]; then
        while IFS= read -r name || [[ -n "$name" ]]; do
            [[ -z "$name" ]] || P_ALSO+=("$name")
        done <"$cap/$newest/also-replace" || refuse "cannot read $cap/$newest/also-replace"
    fi
    for name in "${P_ALSO[@]}"; do
        [[ "$name" =~ ^@\.archive\.[${ASCII_LETTERS}[:digit:]._-]+$ && "$name" != *.replaced.* && "$name" != *.unbooted.* && "$name" != *.undone.* ]] ||
            refuse "the capture $cap/$newest names '$name' among its archives: not an @.archive.* name"
    done
}

# p1's PARTUUID (P_PARTUUID), read here, read-only: the installer refuses a
# partition 1 that is not this one before it copies or formats anything.
esp_part_partuuid() {
    local part dev out
    part="$(partition_path "$DISK" 1)"
    dev="$(readlink -f -- "$part")" || refuse "cannot resolve $part, partition 1 of $DISK"
    out="$(lsblk -nr -o PARTUUID -- "$dev" 2>&1)" || refuse "lsblk cannot read the PARTUUID of $dev: $out"
    out=${out//[[:space:]]/}
    [[ "$out" =~ ^[[:xdigit:]-]{8,}$ ]] || refuse "partition 1 of $DISK ($dev) has no PARTUUID ('$out'): the installer identifies the ESP by it"
    P_PARTUUID=$out
}

# Target $1's display_name (DAS_TARGET_<i>_DISPLAY_NAME), empty when unset.
display_name_of() {
    local i label_var name_var
    for ((i = 0; i < DAS_TARGET_COUNT; i++)); do
        label_var="DAS_TARGET_${i}_LABEL"
        name_var="DAS_TARGET_${i}_DISPLAY_NAME"
        if [[ "${!label_var}" == "$1" ]]; then
            printf '%s' "${!name_var:-}"
            return
        fi
    done
}

provision_plan_text() {
    local count
    count="$(bash "$SCRIPT_DIR/recovery-os-install.sh" --count-packages)" ||
        refuse "recovery-os-install.sh --count-packages failed: $count"
    log "provision $LABEL (drive $P_LETTER): serial $SERIAL, device $DISK ($DISK_DEV)"
    log "bay $P_BAY, hostname $P_HOST, ESP label $P_ESP"
    log "partition 2 filesystem $P_UUID (kept: every received backup stays); partition 1 PARTUUID $P_PARTUUID (copied aside, then formatted)"
    log "entries: CachyOS Emergency Recovery (Bay $P_BAY); CachyOS Emergency Recovery — Fallback (Bay $P_BAY); CachyOS Emergency Recovery — Previous root, read-only (Bay $P_BAY) (written by the first upgrade)"
    log "packages: $count"
    log "iso sha256 ok"
    log "package sha256 ok"
    log "also replacing: ${P_ALSO[*]:-none}"
    log "steps: $PROVISION_STEP_NAMES, then the first boot, delete-replaced"
}

# The payload cdrom: the installer, the package and the keys, with their
# sums. Removed when the run ends (on_exit).
provision_payload() {
    local tmp out
    mkdir -p -- "$PAYLOAD_DIR" || refuse "cannot create $PAYLOAD_DIR"
    PAYLOAD_ISO="$PAYLOAD_DIR/das-provision-$LABEL-$PROVISION_STAMP.iso"
    tmp="$(mktemp -d)" || refuse "cannot make a directory for the payload"
    if ! cp -- "$SCRIPT_DIR/recovery-os-install.sh" "$tmp/recovery-os-install.sh" ||
        { [[ "$P_UNDO" != true ]] && ! cp -- "$P_PKG" "$tmp/$(basename -- "$P_PKG")"; } ||
        { [[ "$P_UNDO" != true ]] && ! cp -- "$P_KEYS" "$tmp/authorized_keys"; } ||
        ! cp -- "$DAS_CONFIG" "$tmp/config.toml" ||
        ! (cd "$tmp" && sha256sum -- * >SHA256SUMS) ||
        { ((${#P_DOCS[@]} > 0)) && ! { mkdir -- "$tmp/docs" && cp -- "${P_DOCS[@]}" "$tmp/docs/" && (cd "$tmp" && sha256sum -- docs/* >>SHA256SUMS); }; }; then
        rm -rf -- "${tmp:?}"
        refuse "cannot assemble the payload in $tmp"
    fi
    if ! out="$(xorriso -as mkisofs -quiet -V DAS-PROVISION -J -R -o "$PAYLOAD_ISO" "$tmp" 2>&1)"; then
        rm -rf -- "${tmp:?}"
        rm -f -- "${PAYLOAD_ISO:?}"
        refuse "xorriso could not build $PAYLOAD_ISO: $(printable "$out")"
    fi
    rm -rf -- "${tmp:?}"
}

# Attach (or detach) a cdrom to the domain's definition, and prove it.
# 1, with CDROM_WHY set, when that cannot be proven.
attach_cdrom() {
    local f="$STATE_DIR/$LABEL.cdrom-$2.xml" out
    CDROM_WHY=""
    if ! (umask 077 && cdrom_xml "$1" "$2" "$3" >"$f"); then
        CDROM_WHY="cannot write $f"
        return 1
    fi
    if ! out="$(virsh_ attach-device "$DOMAIN" "$f" --config 2>&1)"; then
        CDROM_WHY="cannot attach $1 to $DOMAIN as $2: $(printable "$out")"
        return 1
    fi
    local rc=0
    cdrom_defined "$1" || rc=$?
    if ((rc != 0)); then
        ((rc == 2)) || CDROM_WHY="$1 is not in $DOMAIN's definition after attaching it"
        return 1
    fi
    log "attached $1 to $DOMAIN: SATA cdrom $2, read-only, boot order $3"
}
# Whether image $1 is in the domain's definition: 0 it is, 1 it is not, 2
# the definition cannot be read (CDROM_WHY) -- which proves neither an attach
# nor a detach.
cdrom_defined() {
    local xml src found=1
    if ! xml="$(virsh_ dumpxml --inactive "$DOMAIN" 2>&1)"; then
        CDROM_WHY="cannot read $DOMAIN's definition: $(printable "$xml")"
        return 2
    fi
    # Read to the end: leaving early breaks the writer's pipe.
    while IFS= read -r src; do
        [[ "$src" != "$1" ]] || found=0
    done < <(disk_sources "$xml")
    return "$found"
}
detach_cdrom() {
    local f="$STATE_DIR/$LABEL.cdrom-$2.xml" out=""
    CDROM_WHY=""
    local rc=0
    out="$(virsh_ detach-device "$DOMAIN" "$f" --config 2>&1)" || :
    # The definition decides, not virsh's exit status.
    cdrom_defined "$1" || rc=$?
    if ((rc != 1)); then
        ((rc == 2)) || CDROM_WHY="$1 is still in $DOMAIN's definition after detaching it${out:+ ($(printable "$out"))}"
        return 1
    fi
    log "detached $1 ($2) from $DOMAIN"
}

# provision's step scripts: sh, run as root in the CachyOS live system
# (Phase 2) or in the new OS (delete-replaced, Phase 3), through run_stage.
# Every installer step mounts the payload cdrom if it is not, finds the disk
# by partition 2's filesystem UUID (never by a device name), and runs the
# installer from the payload with its parameters.
readonly PAYLOAD_MNT=/run/das-provision/payload
prov_env_lines() {
    printf 'export DAS_INSTALL_UUID=%s DAS_INSTALL_ESP_PARTUUID=%s DAS_INSTALL_ESP_LABEL=%s DAS_INSTALL_BAY=%s DAS_INSTALL_LETTER=%s DAS_INSTALL_HOSTNAME=%s DAS_INSTALL_STAMP=%s\n' \
        "$P_UUID" "$P_PARTUUID" "$P_ESP" "$P_BAY" "$P_LETTER" "$P_HOST" "$PROVISION_STAMP"
    # The names are @.archive.<letters, digits, . _ -> (provision_parse_args,
    # undo_read_provision).
    printf "export DAS_INSTALL_ALSO_REPLACE='%s' DAS_INSTALL_CONFIG=%s/config.toml\n" "${P_ALSO[*]}" "$PAYLOAD_MNT"
    if [[ "$P_UNDO" != true ]]; then
        printf 'export DAS_INSTALL_PACKAGE=%s/%s DAS_INSTALL_KEYS=%s/authorized_keys DAS_INSTALL_PAYLOAD_SHA256=%s\n' \
            "$PAYLOAD_MNT" "$(basename -- "$P_PKG")" "$PAYLOAD_MNT" "$P_PKG_SHA"
        # A user name (load_targets checked it), so one unquoted word.
        printf 'export DAS_INSTALL_USER=%s\n' "$INSTALL_USER"
        # A zone name (load_targets checked its shape), so one unquoted word;
        # left out only when dump-env gave none, so the installer's own UTC applies.
        [[ -z "$INSTALL_TIMEZONE" ]] || printf 'export DAS_INSTALL_TIMEZONE=%s\n' "$INSTALL_TIMEZONE"
        if ((${#P_DOCS[@]} > 0)); then
            printf 'export DAS_INSTALL_LOCAL_DOCS=%s/docs\n' "$PAYLOAD_MNT"
            # A plain absolute path (provision_local_docs checked it), so one word.
            printf 'export DAS_INSTALL_LOCAL_DOCS_DEST=%s\n' "$LOCAL_DOCS_DIR"
        fi
    fi
    printf 'payload=%s\n' "$PAYLOAD_MNT"
    cat <<'EOF'
if ! mountpoint -q "$payload"; then
    mkdir -p "$payload"
    mount -o ro /dev/disk/by-label/DAS-PROVISION "$payload" || { echo "the payload cdrom (DAS-PROVISION) is not attached or not readable"; exit 2; }
fi
p2=$(blkid -U "$DAS_INSTALL_UUID") || { echo "no partition carries filesystem $DAS_INSTALL_UUID here: not this drive"; exit 3; }
disk=$(lsblk -no PKNAME "$p2") || { echo "cannot tell which disk $p2 is on"; exit 2; }
[ -n "$disk" ] || { echo "cannot tell which disk $p2 is on"; exit 2; }
export DAS_INSTALL_DEV=/dev/$disk
EOF
}
step_prov() {
    prov_env_lines
    printf 'exec /bin/bash %s/recovery-os-install.sh %s\n' "$PAYLOAD_MNT" "$1"
}
step_prov_payload() {
    printf 'payload=%s\n' "$PAYLOAD_MNT"
    cat <<'EOF'
mkdir -p "$payload"
mountpoint -q "$payload" || mount -o ro /dev/disk/by-label/DAS-PROVISION "$payload" || { echo "the payload cdrom (DAS-PROVISION) is not attached or not readable"; exit 2; }
(cd "$payload" && sha256sum -c --quiet SHA256SUMS) || { echo "the payload's SHA256SUMS do not match: refused"; exit 3; }
command -v pacstrap >/dev/null || { echo "the live system has no pacstrap (arch-install-scripts): not the pinned ISO's shape -- refused"; exit 3; }
echo "payload mounted and verified; pacstrap present"
EOF
}
# What the old OS was, read-only, before anything is set aside: the top
# level's subvolumes (plan 3 names drive A's archives from it), and the old
# root's fstab, hostname, pacman.conf, enabled units and packages. Every line
# is kept on the host (capture.txt), beside the old boot record.
step_prov_capture() {
    printf 'uuid=%s\n' "$P_UUID"
    cat <<'EOF'
top=/run/das-provision/top
mkdir -p "$top"
mount -o ro,subvolid=5 "UUID=$uuid" "$top" || { echo "cannot mount the top level of $uuid read-only"; exit 2; }
trap 'umount "$top" || echo "cannot unmount $top" >&2' EXIT
list=$(btrfs subvolume list -o "$top") || { echo "cannot list the top level of $uuid"; exit 2; }
printf '%s\n' "$list" | grep ' path @$' >/dev/null || { echo "the top level of $uuid lists no subvolume @: not read as an empty drive"; exit 2; }
printf '%s\n' "$list" | sed -n 's/^.* path /top: /p'
old=$top/@
for f in etc/fstab etc/hostname etc/pacman.conf; do
    [ ! -r "$old/$f" ] || sed "s|^|$f: |" "$old/$f"
done
# Each listing read whole first: a pipe's status is its last command's, and
# a find that failed would read as "nothing enabled".
if [ ! -d "$old/etc/systemd/system" ]; then
    echo "capture: the old OS has no etc/systemd/system"
elif units=$(find "$old/etc/systemd/system" -path '*.wants/*'); then
    printf '%s\n' "$units" | sed "s|^$old/|unit: |"
else
    echo "capture: cannot list the old OS's enabled units"
fi
if [ ! -d "$old/var/lib/pacman/local" ]; then
    echo "capture: the old OS has no var/lib/pacman/local"
elif pkgs=$(find "$old/var/lib/pacman/local" -mindepth 1 -maxdepth 1 -printf '%f\n'); then
    printf '%s\n' "$pkgs" | sed 's/^/package: /'
else
    echo "capture: cannot list the old OS's packages"
fi
echo "capture: done"
EOF
}
step_prov_repos() {
    printf 'PACMAN_CONF=%s\n' /mnt/target/etc/pacman.conf
    step_repos
}
step_prov_replace_os() { step_prov replace-os; }
step_prov_pacstrap() { step_prov pacstrap; }
step_prov_configure() { step_prov configure; }
step_prov_package() { step_prov package; }
step_prov_boot() { step_prov boot; }
step_prov_verify() { step_prov verify; }
step_prov_unmount() { step_prov unmount; }
step_prov_delete_replaced() { step_prov delete-replaced; }
step_prov_undo() { step_prov undo; }
# shellcheck disable=SC2034 # read through provision_install's nameref
UNDO_STEPS=(
    "payload 120 step_prov_payload"
    "undo 900 step_prov_undo"
)
# shellcheck disable=SC2034 # read through provision_install's nameref
PROVISION_STEPS=(
    "egress 300 step_egress"
    "payload 120 step_prov_payload"
    "capture 300 step_prov_capture"
    "replace-os 900 step_prov_replace_os"
    "pacstrap 3600 step_prov_pacstrap"
    "configure 600 step_prov_configure"
    "package 600 step_prov_package"
    "bootloader 900 step_prov_boot"
    "repos 120 step_prov_repos"
    "verify 300 step_prov_verify"
    "unmount 120 step_prov_unmount"
)

# The capture's place on the host, and the old boot record copied into it,
# before anything boots.
provision_capture_dir() {
    local dir out
    dir="$(dirname -- "$OS_STATE_FILE")/recovery-os-provision/$LABEL/$PROVISION_STAMP"
    mkdir -p -- "$dir" || refuse "cannot create $dir"
    if ! out="$(jq --arg l "$LABEL" '.drives[$l] // error("no entry")' <"$OS_STATE_FILE" 2>&1)" ||
        ! printf '%s\n' "$out" >"$dir/record.json"; then
        refuse "cannot keep $LABEL's boot record in $dir: $(printable "$out") -- nothing was booted"
    fi
    : >"$dir/also-replace" || refuse "cannot write $dir/also-replace -- nothing was booted"
    for a in "${P_ALSO[@]}"; do printf '%s\n' "$a" >>"$dir/also-replace" || refuse "cannot write $dir/also-replace -- nothing was booted"; done
    CAPTURE_FILE="$dir/capture.txt"
    : >"$CAPTURE_FILE" || refuse "cannot write $CAPTURE_FILE -- nothing was booted"
    log "the old OS's record and capture go to $dir"
}

# A stop in a provision: provision_stop says it (stage_failed) and halts;
# provision_halt only halts, after a step that said its own failure. The
# recovery OS (or the live system) is powered off if it runs.
provision_stop() {
    stage_failed "$1" "$2"
    provision_halt "$1"
}
provision_halt() {
    if [[ "$(current_state)" != "shut off" ]]; then
        progress poweroff start "the provision stopped at $1"
        power_off_guest "the provision stopped at $1"
        progress poweroff ok
    fi
}

# Phase 2 (or undo): the steps of the array named $1 in the live system. 1
# when one stopped (powered off).
provision_install() {
    local -n steps=$1
    local entry name limit fn
    UNATTENDED_DEADLINE=0
    # Reached only once the live system was started: the summary's row, until
    # its agent answers, says that and never "not booted" (bd eg4j.40).
    PROVISION_LIVE_GUARD="started; its guest agent never answered"
    progress boot start "waiting for the live system's guest agent"
    if ! wait_guest_ready "$AGENT_SECS"; then
        provision_halt boot
        return 1
    fi
    progress boot ok "the live system's guest agent answers"
    # The summary's row until the first boot says what its guard did.
    PROVISION_LIVE_GUARD="booted; its guest agent answered"
    for entry in "${steps[@]}"; do
        read -r name limit fn <<<"$entry"
        if ! run_stage "$name" "$limit" "$("$fn")"; then
            provision_halt "$name"
            return 1
        fi
        if [[ "$name" == capture && ( -n "$CAPTURE_LOST" || ! -s "$CAPTURE_FILE" ) ]]; then
            provision_stop capture "the capture of the old OS was not kept (${CAPTURE_LOST:-$CAPTURE_FILE is empty}): nothing was set aside"
            return 1
        fi
    done
    progress poweroff start "every step done"
    power_off_guest "every step done in the live system"
    progress poweroff ok
}

# The newest COMPLETE das-state snapshot on the booted drive's p2 (read-only
# with a Received UUID, as das-recovery-state-sync.sh judges one), printed as
# newest=<name> or newest=none.
# $1 the received directory and $2 the state series; provision gives neither.
proof_newest_state() {
    printf "sub='%s' series='%s'\n" "${1:-nvme}" "${2:-das-state}"
    cat <<'EOF'
src=$(findmnt -no SOURCE /) || { echo "cannot read the device of /"; exit 2; }
top=/run/das-provision/proof
mkdir -p "$top"
mount -o ro,subvolid=5 "${src%%[*}" "$top" || { echo "cannot mount the top level read-only"; exit 2; }
trap 'umount "$top" || echo "cannot unmount $top" >&2' EXIT
# A listing that failed is never "none": the sync unit would have failed too,
# and the two must not agree by both reading nothing.
[ -d "$top/$sub" ] || { echo "no received '$sub' directory on the top level"; exit 2; }
list=$(find "$top/$sub" -mindepth 1 -maxdepth 1 -name "$series.*" -printf '%p\n') || { echo "cannot list $top/$sub"; exit 2; }
n=
for d in $(printf '%s\n' "$list" | LC_ALL=C sort -r); do
    info=$(btrfs subvolume show "$d" 2>/dev/null) || continue
    printf '%s\n' "$info" | grep -E '^[[:space:]]*Flags:.*readonly' >/dev/null || continue
    printf '%s\n' "$info" | awk '$1 == "Received" && $2 == "UUID:" { f = ($3 != "-" && $3 != "") } END { exit !f }' || continue
    n=${d##*/}
    break
done
echo "newest=${n:-none}"
EOF
}

# Wait, $1 seconds at most, for the sh test $2 in the recovery OS to exit 0.
# 0 when it did; 1 when the time ran out (GSH_OUT the last answer) or the
# watch stopped it (UNATTENDED_WHY).
guest_until() {
    local start=$SECONDS
    UNATTENDED_WHY=""
    while :; do
        if guest_sh 30 "$2" && [[ "$GSH_RC" == 0 ]]; then
            return 0
        fi
        if ((SECONDS - start >= $1)); then
            return 1
        fi
        sleep "$POLL_SECS"
        watch_tick || return 1
    done
}

# Phase 3: the new OS's first boot, as a session's -- the definition made
# again from the template with a new guard and an empty report (no line of
# the live system's can answer for it), the disk first in the boot order --
# then the proof, and only after it delete-replaced. 1 when it stopped.
provision_first_boot() {
    local live status shot newest synced synced_said
    check_guard off
    if ((J_BOOTS > 0)); then
        live="guard: engaged in the live system"
    else
        live="guard: silent in the live system (expected: it has no das-vm-guard unit)"
    fi
    log "$live"
    PROVISION_LIVE_GUARD=$live
    if ! detach_cdrom "$P_ISO" sdb || ! detach_cdrom "$PAYLOAD_ISO" sdc; then
        provision_stop first-boot "$CDROM_WHY"
        return 1
    fi
    virsh_ detach-disk "$DOMAIN" "$DISK" --config >/dev/null 2>&1 || :
    if disk_in_definition "$DISK"; then
        provision_stop first-boot "$DISK is still in $DOMAIN's definition after detaching it for the first boot"
        return 1
    fi
    ATTACHED=false
    if ! remove_guard; then
        provision_stop first-boot "the live system's guard cannot be taken out of the definition: $GUARD_LEFT"
        return 1
    fi
    GUARD_OPTIONAL="" GUARD_CONFIRMED=false GUARD_RESULT="not booted" SILENT=false
    define_guard
    attach_disk 1
    if ! attach_cdrom "$PAYLOAD_ISO" sdc 2; then
        provision_stop first-boot "$CDROM_WHY"
        return 1
    fi
    progress start start "booting the new OS from $DISK"
    start_guarded
    PROVISION_NEW_STARTED=true
    progress start ok "the new OS is booting"
    if ! wait_guest_ready "$AGENT_SECS" first-boot; then
        provision_halt first-boot
        return 1
    fi
    progress first-boot start "proving the new OS"
    if guest_sh 30 'uname -r' && [[ "$GSH_RC" == 0 ]]; then
        KERNEL="$(printable "${GSH_OUT//[[:space:]]/}")"
        progress kernel ok "$KERNEL"
    else
        provision_stop first-boot "cannot read the running kernel: ${GSH_WHY:-$(printable "$GSH_OUT")}"
        return 1
    fi
    if ! guest_until "$FIRSTBOOT_SECS" 'cat /run/das-recovery-state/status'; then
        provision_stop first-boot "${UNATTENDED_WHY:-the sync unit wrote no status within $(format_duration "$FIRSTBOOT_SECS"): $(printable "$GSH_OUT")}"
        return 1
    fi
    status="$(printable "${GSH_OUT%$'\n'}")"
    # p2 is kept: the drive may already hold state snapshots (the state pass
    # sends them), and the sync unit takes the newest complete one. Its status
    # must agree with what the drive holds, either way.
    if ! guest_sh 120 "$(proof_newest_state)" || [[ "$GSH_RC" != 0 ]]; then
        provision_stop first-boot "cannot read the drive's state snapshots: ${GSH_WHY:-$(printable "$GSH_OUT")}"
        return 1
    fi
    newest=${GSH_OUT##*newest=}
    newest=${newest%%[[:space:]]*}
    case "$status" in
        "no state snapshot")
            synced_said="no state yet"
            if [[ "$newest" != none ]]; then
                provision_stop first-boot "state sync found no state snapshot, but the drive holds $newest"
                return 1
            fi
            log "state sync: no state snapshot (as expected before the next backup)"
            if ! guest_sh 30 'test ! -e /var/lib/das-backup/backup-index.db' || [[ "$GSH_RC" != 0 ]]; then
                provision_stop first-boot "a database exists after the first boot: the sync unit copied something it should not have (${GSH_WHY:-exit status $GSH_RC})"
                return 1
            fi
            log "no backup index yet (as expected: the sync unit copied nothing)"
            ;;
        "synced "*)
            synced=${status#synced }
            synced=${synced%%;*}
            synced_said="state synced from das-state.$synced"
            if [[ "das-state.$synced" != "$newest" ]]; then
                provision_stop first-boot "state sync says it synced das-state.$synced, but the newest complete state snapshot on the drive is $newest"
                return 1
            fi
            if ! guest_sh 30 'test -e /var/lib/das-backup/backup-index.db' || [[ "$GSH_RC" != 0 ]]; then
                provision_stop first-boot "state sync says synced, but there is no backup index (${GSH_WHY:-exit status $GSH_RC})"
                return 1
            fi
            log "state sync: synced das-state.$synced, the newest complete state snapshot on the drive; the backup index is there"
            ;;
        *)
            provision_stop first-boot "state sync says '$status'"
            return 1
            ;;
    esac
    if ! guest_until "$FIRSTBOOT_SECS" 'pgrep -x kwin_wayland' || ! guest_until "$FIRSTBOOT_SECS" 'pgrep -x plasmashell'; then
        provision_stop first-boot "${UNATTENDED_WHY:-kwin_wayland or plasmashell is not running $(format_duration "$FIRSTBOOT_SECS") after the agent answered: the desktop did not come up}"
        return 1
    fi
    DESKTOP_PROVEN=true
    shot="$STATE_DIR/provision-$PROVISION_STAMP-desktop.png"
    if take_screenshot "$shot"; then
        log "desktop: kwin_wayland and plasmashell running; screenshot $shot"
    else
        warn "desktop: kwin_wayland and plasmashell running; no screenshot ($SHOT_WHY)"
    fi
    progress first-boot ok "kernel $KERNEL, desktop up, $synced_said"
    if ! run_stage delete-replaced 600 "$(step_prov_delete_replaced)"; then
        provision_halt delete-replaced
        return 1
    fi
    progress poweroff start "provisioned"
    power_off_guest "the provision is done"
    progress poweroff ok
}

# Give everything back and say how it ended (every provision that took the
# lock ends here, or in on_exit).
provision_giveback() {
    local undo="" line status kernel capture="none (undo)" needs=""
    check_guard off
    progress giveback start
    trap '' INT TERM HUP
    if cdrom_defined "$P_ISO"; then detach_cdrom "$P_ISO" sdb || warn "$CDROM_WHY"; fi
    if [[ -n "$PAYLOAD_ISO" ]] && cdrom_defined "$PAYLOAD_ISO"; then detach_cdrom "$PAYLOAD_ISO" sdc || warn "$CDROM_WHY"; fi
    if ! return_disk; then
        keep_after_failure
        DONE=true
        session_exit 4
    fi
    DONE=true
    rm -f -- "${PAYLOAD_ISO:?}" || warn "cannot remove the payload image $PAYLOAD_ISO"
    progress giveback ok "detached; $HOLDER_RESULT; egress rule $EGRESS_RESULT"
    if [[ "$P_UNDO" == true && -n "$UNATTENDED_FAILED" ]]; then
        line="Undo of $LABEL ($PROVISION_STAMP) stopped at $UNATTENDED_STAGE: ${UNATTENDED_FAILED#*: }"
    elif [[ "$P_UNDO" == true ]]; then
        line="Undone $LABEL ($PROVISION_STAMP): the old OS is back; the next backup run records it"
    elif [[ -n "$UNATTENDED_FAILED" ]]; then
        case "$UNATTENDED_STAGE" in
            egress | payload | capture | boot) undo="nothing on the drive was changed" ;;
            delete-replaced) undo="the new OS booted and is proven; the old OS stays set aside as *.replaced.$PROVISION_STAMP until delete-replaced runs again -- inside the new OS, as root: DAS_INSTALL_UUID=$P_UUID DAS_INSTALL_STAMP=$PROVISION_STAMP /usr/lib/das-backup/recovery-os-install.sh delete-replaced" ;;
            *) undo="the old OS is set aside as *.replaced.$PROVISION_STAMP; $SELF provision $LABEL --undo --iso $P_ISO renames it back" ;;
        esac
        line="Provision of $LABEL stopped at $UNATTENDED_STAGE: ${UNATTENDED_FAILED#*: }; $undo"
    else
        line="Provisioned $LABEL: back in service only after the next backup run records it (its record must read \"btrbk at boot: no\")"
    fi
    status="$(session_status)"
    kernel=${KERNEL:-unknown}
    [[ "$PROVISION_NEW_STARTED" == true ]] || kernel="not read (the new OS was not booted)"
    [[ -z "$CAPTURE_FILE" ]] || capture="$(dirname -- "$CAPTURE_FILE")"
    if [[ "$status" == 5 ]]; then
        local cause
        for cause in $(exit5_causes); do needs+="${needs:+; }$(cause_text "$cause")"; done
        needs=$'\n'"  Needs a look  $needs"
    fi
    cat <<EOF
Provision done -- $LABEL ($PROVISION_STAMP)
  Disk          $DISK ($DISK_DEV)
  Live system   ${PROVISION_LIVE_GUARD:-not booted}
  Guard         $GUARD_RESULT
  Kernel        $kernel
  Given back    detached; $HOLDER_RESULT; btrfs device scan $SCAN_RESULT; $MOUNT_RESULT
  Egress rule   $EGRESS_RESULT
  Capture       $capture$needs
$line
EOF
    session_exit "$status"
}

# --undo: the live system boots (the old OS cannot while set aside, and the
# new root must not), and the installer renames the set-aside OS back. No
# egress rule: nothing is downloaded.
provision_undo() {
    VERDICT=no
    build_guard
    SESSION_START=$SECONDS
    arm_session_traps
    take_lock
    SESSION_EPOCH=$(date +%s)
    HISTORY_ARMED=true
    HISTORY_MODE=undo
    progress preflight ok "lock taken; undo $PROVISION_STAMP"
    clear_host_mounts
    if ! start_holder; then
        refuse "could not hold $DISK ($HOLDER_FAILURE)"
    fi
    provision_payload
    define_guard
    attach_disk 2
    if [[ "$(readlink -f -- "$DISK")" != "$DISK_DEV" ]]; then
        refuse "$DISK no longer leads to $DISK_DEV (the drive re-enumerated) -- start again"
    fi
    attach_cdrom "$P_ISO" sdb 1 || refuse "$CDROM_WHY -- nothing was booted"
    attach_cdrom "$PAYLOAD_ISO" sdc 3 || refuse "$CDROM_WHY -- nothing was booted"
    GUARD_OPTIONAL=1
    progress start start "booting the CachyOS live system in $DOMAIN"
    start_guarded
    progress start ok "the live system is booting"
    provision_install UNDO_STEPS || :
    provision_giveback
}

cmd_provision() {
    RESULT_CONTEXT=true
    provision_parse_args "$@"
    if [[ "$DETACH" == true ]]; then
        run_detached provision "$@"
    fi
    check_own_unit
    provision_preflight
    if [[ "$P_UNDO" == true ]]; then
        if [[ "$DRY_RUN" == true ]]; then
            if [[ -n "$HOST_MOUNT_LIST" ]]; then
                log "a real run clears these host mounts by the stop policy (a writer refuses); this dry run holds no lock and clears nothing"
            fi
            log "undo the provision of $LABEL stamped $PROVISION_STAMP (also set aside: ${P_ALSO[*]:-none}): boot the live system, run the installer's undo -- allowed until delete-replaced has started; the new root is set aside, never deleted"
            print_result 0
            exit 0
        fi
        provision_undo
    fi
    PROVISION_STAMP="$(date +%Y%m%d-%H%M%S)"
    if [[ "$DRY_RUN" == true ]]; then
        if [[ -n "$HOST_MOUNT_LIST" ]]; then
            log "a real run clears these host mounts by the stop policy (a writer refuses); this dry run holds no lock and clears nothing"
        fi
        provision_plan_text
        print_result 0
        exit 0
    fi
    # The new OS is the one the guard must prove (Phase 3); its record is
    # not the old OS's, so no unit of that record is masked beyond the
    # defaults. VERDICT=no: a guard that does not confirm is a stop of this
    # run's own (exit 7), never the session's shutdown on a "will" record.
    VERDICT=no
    build_guard
    SESSION_START=$SECONDS
    arm_session_traps
    take_lock
    SESSION_EPOCH=$(date +%s)
    HISTORY_ARMED=true
    HISTORY_MODE=provision
    progress preflight ok "lock taken; provision $PROVISION_STAMP"
    clear_host_mounts
    if ! start_holder; then
        refuse "could not hold $DISK ($HOLDER_FAILURE)"
    fi
    provision_capture_dir
    provision_payload
    define_guard
    attach_disk 2
    if [[ "$(readlink -f -- "$DISK")" != "$DISK_DEV" ]]; then
        refuse "$DISK no longer leads to $DISK_DEV (the drive re-enumerated) -- start again"
    fi
    attach_cdrom "$P_ISO" sdb 1 || refuse "$CDROM_WHY -- nothing was booted"
    attach_cdrom "$PAYLOAD_ISO" sdc 3 || refuse "$CDROM_WHY -- nothing was booted"
    if [[ "$EGRESS_HELD" != true ]]; then
        egress_add
    fi
    GUARD_OPTIONAL=1
    progress start start "booting the CachyOS live system in $DOMAIN"
    start_guarded
    progress start ok "the live system is booting"
    if provision_install PROVISION_STEPS; then
        provision_first_boot || :
    fi
    provision_giveback
}

main() {
    (($# >= 1)) || usage
    local command=$1
    shift
    case "$command" in
        -h | --help | help)
            usage_text
            exit 0
            ;;
    esac
    check_knobs
    case "$command" in
        define)
            (($# == 0)) || usage
            cmd_define
            ;;
        session) cmd_session "$@" ;;
        provision) cmd_provision "$@" ;;
        session-end)
            if (($# != 1)) || [[ -z "$1" ]]; then usage; fi
            cmd_session_end "$1"
            ;;
        status)
            (($# == 0)) || usage
            cmd_status
            ;;
        screenshot)
            if (($# != 2)) || [[ -z "$1" || -z "$2" ]]; then usage; fi
            cmd_screenshot "$1" "$2"
            ;;
        console-socket)
            if (($# != 2)) || [[ -z "$1" || -z "$2" ]]; then usage; fi
            cmd_console_socket "$1" "$2"
            ;;
        history)
            (($# <= 1)) || usage
            cmd_history "${1:-}"
            ;;
        clean-runs)
            if (($# != 1)) || [[ -z "$1" ]]; then usage; fi
            cmd_clean_runs "$1"
            ;;
        *) usage ;;
    esac
}

# Sourced (the test suite's classifier checks): define, never run.
if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
