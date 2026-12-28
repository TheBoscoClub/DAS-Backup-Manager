# DAS-Backup-Manager — Architecture

**Version**: 0.7.25.0

This document describes the system architecture, data flows, design decisions, and security posture of the DAS-Backup-Manager project.

## Scope

This project manages backups to **Direct-Attached Storage (DAS)** using the **BTRFS** filesystem. That's it. That's the scope.

The following are permanently out of scope and will never be added:

- **NAS** (Network-Attached Storage)
- **SAN** (Storage Area Network)
- **Cloud storage** (S3, Azure Blob, GCS, Backblaze, etc.)
- **Any filesystem other than BTRFS** (ext4, XFS, ZFS, NTFS, etc.)
- **Maintenance of non-backup (host-native) filesystems** — scrubbing, balancing, or
  otherwise servicing the host's own NVMe/SATA filesystems belongs to system-scope
  tooling (`btrfs-scrub@` timers), never to this project

The boundary is exclusive in both directions (by design): this project is
the **only** thing that scrubs the backup-media filesystems — their scrub must be tied to
the backup lifecycle (mounts, maintenance lock), which no calendar-driven system timer can
do — and this project never touches filesystems that aren't backup media.

Every architectural decision in this document — from the database schema to the installer templates — assumes DAS + BTRFS. This is not a general-purpose backup tool. Suggestions and contributions within this scope are very welcome.

## Every Subvolume Must Be Declared — `btrfs send` Does Not Descend

**A snapshot of a parent subvolume contains an empty directory wherever a child
subvolume is mounted.** The stream carries nothing, the run reports success, and
every observable signal agrees. This is the single easiest way to lose data with
this system, so it is stated here rather than left to be rediscovered.

Consequently `config.toml` declares each subvolume individually; being inside a
directory that is already backed up counts for nothing. The
backup run writes those entries itself (`btrdasd subvol sync`), so the
declaration cannot be forgotten. `btrdasd doctor --check-drift` stays as an
independent alarm on that mechanism: a subvolume it reports as missing means
sync failed, and the weekly timer is what makes it a control rather than a
good intention.

A typical trap: a `@srv/VirtualMachines` subvolume created nested inside an
already-backed-up `@srv` holds a large VM image that appears in no backup for as
long as it exists. A read-only snapshot of the parent shows **0 bytes** at that
path. See `.claude/rules/backup.md` for the reproduction and the
per-filesystem command that finds coverage gaps.

## Component Overview (v0.7.25.0)

```text
┌─────────────────────────────────────────────────────────────┐
│                    User Space                               │
│  ┌──────────┐    ┌──────────────────────────────────────┐   │
│  │ btrdasd  │    │         btrdasd-gui (Qt6/KF6)        │   │
│  │  (CLI)   │    │  File Browser │ Config │ Monitor      │   │
│  └────┬─────┘    └──────────┬───────────────────────────┘   │
│       │    ┌────────────────┴──────────────┐                │
│       │    └────────────────┬──────────────┘                │
│  ┌────┴─────────────────────┴──────────────────────┐        │
│  │          libbuttered_dasd (Rust library)         │        │
│  │  adopt      │ backup     │ btrbk_conf │ caldate   │        │
│  │  config     │ db         │ doctor     │ expire    │        │
│  │  forget     │ fsutil     │ health     │ indexer   │        │
│  │  maintenance│ mount      │ progress   │ reconcile │        │
│  │  recovery_os│ report     │ restore    │ scanner   │        │
│  │  schedule   │ scrub      │ subvol                 │        │
│  └──────────────────────┬───────────────────────────┘        │
│                         │ D-Bus (org.dasbackup.Helper1)      │
│  ┌──────────────────────┴────────────────────────┐           │
│  │  btrdasd-helper (privileged daemon, polkit)   │           │
│  │  btrbk │ mount │ DB write │ config write      │           │
│  │  SMART │ systemd-timer │ btrfs commands       │           │
│  └───────────────────────────────────────────────┘           │
└──────────────────────────────────────────────────────────────┘
```

The system has six major components:

| Component | Language | Binary | Purpose |
| --- | --- | --- | --- |
| Backup scripts | bash | N/A | btrbk orchestration, verification, boot archival |
| Rust library | Rust 2024 | `libbuttered_dasd.rlib` | One module per `pub mod` in `indexer/src/lib.rs` (`grep '^pub mod ' indexer/src/lib.rs` lists them): single source of truth for all business logic |
| Content indexer / CLI | Rust 2024 | `btrdasd` | SQLite FTS5 database, full subcommand CLI |
| D-Bus privileged helper | Rust 2024 | `btrdasd-helper` | polkit-authorized daemon (29 methods, 8 polkit actions). No method accepts a path from the caller — the daemon reads `CANONICAL_CONFIG` only (since 0.7.20.0) and opens only the index database named in it (since 0.7.21.0) |
| KDE Plasma GUI | C++20 | `btrdasd-gui` | Full backup management: file browser, backup ops, health, config |
| Interactive installer | Rust 2024 | `btrdasd setup` | Config-driven 9-step setup wizard with template generation |

## Data Flow

### Backup Pipeline

```text
1. systemd timer fires (das-backup.timer)
         │
         ▼
2. backup-run.sh (orchestrator)
         │
         ├──▶ singleton lock (/run/das-backup.lock: held by a backup → skip, exit 0; held by setup or a config edit → wait ≤ 15 min, then go on or skip; unusable → exit 1), then the claim (/run/das-maintenance-claim.lock, shared, held only while waiting: a scrub holding the lock yields), then maintenance lock (/run/das-maintenance.lock, blocking)
         ├──▶ mount sources, verify_sources_before_write()   → every source volume is the expected filesystem
         │                                   (one already mounted, as fstab mounts a data volume, is used as found)
         ├──▶ btrdasd subvol sync          → adopts new subvolumes, retires vanished ones, edits config.toml in place when the plan changes it (unknown keys and comments kept), and btrbk.conf whenever it differs from what config.toml renders to
         │                                   (then: reload config, verify_sources_before_write() again for any source sync added;
         │                                    under --dryrun nothing is written and btrbk reads a temporary rendered btrbk.conf instead)
         │                                   then the subvolume coverage check (--record-coverage --db: the (volume, subvolume, target) pairs config.toml
         │                                    schedules, compared with the last recorded run and recorded; a pair dropped while its subvolume still exists is a
         │                                    WARN on every run until restored, gone or accepted (`btrdasd subvol coverage accept`); never a failure, never an
         │                                    exit code; the same check runs inside `backup run` (CLI, GUI), and a dry run compares without recording)
         ├──▶ create snapshot dirs, mount targets (by mount_uuid, else by serial), verify_targets_before_btrbk(), create target dirs
         │                                   (a target an earlier job left mounted: identity checked, unmounted — 5 tries; still busy, its holders
         │                                    cleared by `btrdasd backup clear-target --leftover` and 5 tries again; then umount -f — and mounted
         │                                    afresh; one that will not come down, a writer holding it, or not the target, aborts with 3 before btrbk,
         │                                    bd jgm, su1b.12)
         │                                   (a RAID-1 target — mount_uuid and two or more serials — is mounted by `btrdasd backup
         │                                    mount-target` with fd 8 handed down: the guard, below; REFUSED aborts with 3, bd su1b.10)
         │                                   (every target with a mount_uuid, RAID-1 or a single drive: first `btrdasd backup clear-target` clears
         │                                    another program's mounts of it — holders stopped by the stop policy, each mount unmounted, never
         │                                    bound or written through; REFUSED leaves it unavailable, a FAIL row, bd su1b.12, eg4j.19)
         ├──▶ btrbk run                    → one run_btrbk call: snapshots + send/receive to the backup targets (`btrbk dryrun` under --dryrun; --full changes only the boot-subvolume step below)
         ├──▶ btrdasd subvol expire        → deletes retired subvolumes' backups past their window, while the targets are still mounted (a dry run only, when this run's sync failed)
         ├──▶ btrdasd backup static        → sends the `[[source.static]]` subvolumes (read-only subvolumes somebody else made) to the primary targets as they are, while the targets are still mounted; nothing is written on the source (a dry run prints the plan)
         ├──▶ btrdasd recovery-os status   → reads each mounted mirror target's own OS under @ (never writes to it), including what it starts at boot and whether that runs btrbk; STALE, or a WARNING that its boot will or may run btrbk, is a WARN, not a FAIL; records the reading in recovery-os.json for `btrdasd health` (not under --dryrun); the Rust `backup run` (CLI, GUI) does the same in process for the mirror targets it selected (`backup::recovery_os_step`), and `btrdasd recovery-os record` does it without a backup
         ├──▶ update_boot_subvolumes()     → creates missing @/@home on non-mirror targets; archives + recreates them only on --full runs
         ├──▶ btrdasd walk                 → indexes new snapshots on the primary target into SQLite
         ├──▶ growth log, boot-archive-cleanup.sh → prunes expired @.archive.*/@home.archive.* snapshots
         ├──▶ capture_report_data()        → capacity, growth and latest-snapshot data read while the targets are still mounted;
         │                                   decide_run_counts() then settles the snapshot counts, before the run status
         ├──▶ unmount_all()                → each target unmount retried 5 times, 2 s apart; a target left mounted is a FAIL in the report,
         │                                   and so is one the mountpoint probe cannot tell about (unmounted anyway): "DAS can be safely
         │                                   disconnected" only on the gate's OK, else NOT safe and why (bd DAS-Backup-Manager-jug6);
         │                                   of the sources, only the mount points this run mounted, each once (one that will not
         │                                   unmount is a WARN with umount's message) — never one it found mounted
         │                                   (bd DAS-Backup-Manager-8cf)
         ├──▶ mailx                        → sends email report (local relay, 127.0.0.1:25), bounded: TERM after 60 s, KILL 10 s later;
         │                                   report written to last_report first (a write that fails is logged, and the journal has it)
         └──▶ btrdasd backup record-run    → adds the run to backup_runs, an uncountable snapshot count as NULL (--counts-unknown),
                                             an unmeasured size as NULL (--bytes-unknown: a target read before btrbk and not
                                             after, e.g. a run stopped while btrbk ran; bd DAS-Backup-Manager-3lpr)
```

The report goes out before the run is recorded, because the record carries the report's own
outcome (a delivery failure fails the run). If recording then fails, the run is missing from the
history, so the record step marks the run FAIL (`run_history`) and writes and sends the report
again: `FAILURES DETECTED`, with a `RUN HISTORY` section saying the run is not recorded and why.

A run that aborts before its report (exit 3: no primary target, a target or source failing
verification, a command failing under `set -e`) never reaches those steps. Its EXIT trap,
`cleanup()`, records it as failed (`--counts-unknown`, the reason in the errors), sends one short
report with the subject `ABORTED` through the same relay path, and only then unmounts — the
unmount can hang on a drive that went away. A dry run sends and records nothing. A stop by a
signal (HUP, INT, USR1, PIPE, ALRM, TERM) keeps its own code (128 + its number), is recorded as
a stop once the run holds the maintenance lock, and sends no report.

A `--dryrun` stops after the expiry preview and the recovery OS check: it previews the archive pruner and
unmounts, and sends, records and archives nothing. It may create a missing, empty
target directory (for example for a pending adoption), as the real run would.

`btrdasd backup run` and the GUI (through `btrdasd-helper`'s `BackupRun`, which takes the
ticked sources, targets, a mode (`full` or `incremental`) and a steps dictionary of exactly
five booleans: `snapshot`, `send`, `boot_archive`, `index`, `email`) run the same
job through one library entry point, `backup::run_backup_job`: locks (decline if a
backup holds the singleton, wait for the maintenance lock), mount sources, subvolume
sync, mount targets (`mount::verify_write_targets()` before btrbk), `run_backup`, capture
the report data while mounted, unmount (same 5 × 2 s retry; a mount point left mounted
fails the run with `still mounted: …`), then report and record. A failed sync never
stops the run, but marks it failed in the result, the report and `backup_runs`. After btrbk
the run reads the USB link (`run_steps::check_usb_link`, FAIL below
`[das].expected_link_mbit_s`), appends `growth.log` and `throughput.jsonl`, and — only
when the selection is everything the configuration declares and the run sends — expires retired
subvolumes (`run_steps::expire_at`, a dry run when the sync failed); the boot-archive
pruner runs only in `backup-run.sh`, which the timers start. In the helper, a job's
progress goes through one ordered queue (`progress::OrderedProgress`) and ends with
exactly one `JobFinished`. `JobCancel` stops the work at its next safe boundary
(`progress::CancelToken`, checked between stages): a lock wait stops at once, holding
nothing; a stage in progress — a btrbk send, a btrfs operation, a config or database
write, an unmount — runs to its end, and the job stops before the next one, still
unmounts what it mounted, lets go of its locks and records itself, the counts of
unfinished steps unknown. It then ends `JobFinished(false, "cancelled after <stage>;
not done: …")`; a cancel that came after the last stage ends with the real outcome
and says it came too late. The CLI's jobs carry no token and are never cancelled.

This project never synchronizes ESPs to recovery drives. `backup-run.sh` has no ESP/rsync step.

Both orchestrators verify their targets before invoking btrbk, and they must:
`backup-run.sh` via `verify_targets_before_btrbk()`, the Rust path (D-Bus/GUI and
manual `btrdasd`) via `mount::verify_write_targets()`. The Rust guard was missing
until 0.7.21.0, and `run_backup` deliberately skips re-checking mount status when
targets are named explicitly — which the GUI always does — so `bd DAS-Backup-Manager-9on`
was reachable from the GUI for as long as the GUI has existed
(`bd DAS-Backup-Manager-aea`).

**Sources are verified too, since 0.7.22.1.** `verify_sources_before_write()` runs
between `mount_sources` and `create_snapshot_dirs` — the latter being the first
thing in the run that writes to a source path. Per source it requires a real
mountpoint, a filesystem UUID matching what the source's `device` resolves to, and
`FSROOT=/`, the top-level view that `mount -o subvolid=5` produces and that
btrbk.conf's subvolume paths are relative to.

The mountpoint check is not redundant with the UUID check, and the reason is worth
keeping: the `nvme` source's filesystem **is** the root filesystem — the source is
merely its `subvolid=5` view — so on a bare `/.btrfs-nvme` the fallthrough resolves
to the same UUID and a UUID-only guard passes. Verified on the live host: with
`mountpoint -q /.btrfs-nvme` false, `findmnt --target` still reported the expected
UUID. A regression case exists specifically to go red if anyone "simplifies" the
guard down to the UUID comparison.

Two sources declare `device` as a path rather than `UUID=`, and for those this is a
**consistency check, not an identity check** — the expected UUID is resolved from the
device node at verification time, which cannot detect that the path now refers to a
different disk. `/dev/nvme1n1p2` is also one leg of a two-device RAID-1, so it names
a *member*, not a filesystem. The remedy is a config change (declare them by `UUID=`),
not a code change; until then the mountpoint check is their only guarantee — and it is
the one that catches the defect this guard was written for
(`bd DAS-Backup-Manager-zlv`).

### RAID-1 Target Mount (bd su1b.10)

One implementation, `raid_guard::mount_guarded`, for every job that mounts a
RAID-1 target (`mount_uuid` and two or more serials): `ensure_targets_mounted`
(backup run, doctor, walk, restore, the GUI helper), the scrub engine, and
`backup-run.sh` through the hidden `btrdasd backup mount-target` (which prints
`RAID GUARD: <STATUS>  (<detail>)` and exits 0 mounted, 1 not mounted, 3
refused, 2 could not run) and `backup-verify.sh` through the same subcommand
with `--read-only` (`Job::VerifyMount`, bd su1b.23), which also adds `ro` to
`[das].mount_opts`, so the guard writes no record or witness and the look
writes nothing (bd su1b.30). Single-device targets are
mounted as before. Every
caller names its job (`raid_guard::Job::<job>`, its intent and whether it may stop readers both from that table, never inferred):
`ReadOnly` only for a job that persists nothing derived from the target's
contents (restore file, restore snapshot, browse, the doctor's report,
`backup-verify.sh`'s read-only look);
`Write` for everything else — backups, boot archiving, forget/purge, the
scrub, and walk, index walk, reindex, reconcile and the recovery-OS reading,
which write the index or a state file from what they read.

At the end of every job that mounted a RAID-1 target read-write and not
degraded, before the
unmount (`MountGuard`, the scrub engine, `backup-run.sh` through hidden
`btrdasd backup raid-check`), the kernel's view is read again: a member missing,
or a view that cannot be read, is recorded as a degraded period on the members
present, so the next mount with both owes a scrub. A mount that turns a
degraded record into scrub-owed reports `REJOINED`, and the job that made it
starts `das-scrub.service` (`systemctl start --no-block`) once its maintenance
lock is released (`MaintenanceHeld`'s drop; the script's `start_owed_scrub`
after closing fds 7, 8 and 9); the pass scrubs every `[scrub].targets`
filesystem, and a backup preempts it by the claim.

```text
blkid -c /dev/null -t UUID=<fsid> -o device   → the members, never found by serial alone
btrfs device scan <each member path>          → never unscoped, never --forget
dump-super <each member>                      → fsid, devid, dev_uuid, generation, num_devices
all num_devices present?
   yes → mount -o <mount_opts minus degraded> UUID=<fsid>
           ok   → devinfo/*/missing all 0 and devices/ one entry per devid not missing,
                  else unmount and REFUSE
                  record degraded → scrub-owed (both copies); scrub-owed → WARN
           fail → keep polling (below); still failing with all present → REFUSE
   no  → poll every 5 s for [das].member_wait_secs, rescanning
         still absent, a configured serial absent:
           mount ro,degraded,rescue=nologreplay → read the witness → unmount
           split-brain verdict (primary + witness):
             a copy unreadable → REFUSE (every job)
             present ⊄ last period's members (split brain):
               Intent::Write    → REFUSE
               Intent::ReadOnly → mount <mount_opts>,ro,degraded,rescue=nologreplay,
                                  nothing written → STALE-READ-ONLY (WARN, data date)
           write primary record → mount <mount_opts>,degraded → write witness → DEGRADED (WARN)
         still absent with every configured serial attached → REFUSE
```

A dead drive behind a split brain: `btrdasd raid accept <label>` (root; the
GUI's Health dashboard (Drives tab) through the helper's `RaidAccept`, polkit
`org.dasbackup.raid.accept`, `auth_admin`), under the backup singleton and the
maintenance lock:

```text
split_brain_now (one look, no wait)   → refused for split brain now? else nothing to accept
explanation (present member, period given up, runs in it from backup_runs)
typed label == target label?          → else nothing written
accepted_record: degraded period on the present members from now,
                 every member of the old period in rejected=
write primary → mount <mount_opts>,degraded rw → write witness → unmount
logger -t btrdasd; raid_accepted row (schema 9)
```

Every member present, superblock generations differing, no primary record
(bd su1b.21): `diverged_now` (each member's own view read alone), then the
operator types the label AND the serial of the member to keep (terminal only; the
helper refuses and names the CLI); the other member is forgotten by exact path,
the kept one mounted read-only by its own path (never `UUID=`), `/sys/fs/btrfs/<fsid>/devices/` required to list only it, then remounted read-write, `rejected=` holds the
other. Same steps after the mount as above.

A rejected member is refused for every job, alone or beside the others: each
superblock is read before its device is scanned, a rejected one is never
scanned (primary copy); a rejection only the witness carries takes the normal
mount straight down. The scrub that pays the debt after a replacement keeps
the rejection (`state=settled`).

The record (`format=das-backup-raid-record 1`, `key=value`: `fsid`, `state`
(`degraded`, `scrub-owed`, `settled`), `member=<devid> <dev_uuid>
<generation>`, `rejected=` the same, `since`, `last`, `rejoined`) lives in
`/var/lib/das-backup/raid/<fsid>.record` (`DAS_RAID_RECORD_DIR`) and in
`.das-backup-raid.record` at the target's top level. A completed scrub begun
after `rejoined`, nothing uncorrectable, removes both (witness first);
`btrdasd doctor` reports any record as drift (exit 1), and a Rust run's
report carries one `RAID-1 <label>  WARN` row per record. After every mount,
an unreadable kernel view is refused; a member the kernel shows missing is
refused by `verify_targets_before_btrbk` unless the guard mounted the target
degraded this run, and by `verify_write_targets` while every configured drive
is attached.

### Scrub Pipeline

```text
1. systemd timer fires (das-scrub.timer, monthly OnCalendar from [scrub].on_calendar)
         │
         ▼
2. btrdasd scrub run (indexer/src/scrub.rs)
         │
         ├──▶ /run/das-scrub.lock         non-blocking singleton, recorded — a second pass skips, never queues; held by setup → wait ≤ 15 min, then skip with a WARN
         ├──▶ /run/das-maintenance.lock   blocking, shared with backup-run.sh — deferral, not cancellation
         ├──▶ mount + resume-or-start     sequential, per configured [scrub].targets
         └──▶ /var/lib/das-backup/scrub-state.json   consumed by health checks
```

**Priority** (bd `DAS-Backup-Manager-su1b.1`, `DAS-Backup-Manager-su1b.5`): a scrub runs at the highest
I/O priority that cannot hold writes back without a bound, and nice -20. `das-scrub.service` sets
`Nice=-20`, `IOSchedulingClass=best-effort`, `IOSchedulingPriority=0` for `btrdasd` and the `btrfs`
main thread. btrfs-progs' per-device worker threads, which do the scrub's I/O, call `ioprio_set`
themselves (default class idle) and ignore what they inherit, so every `btrfs scrub start`/`resume`
argv also carries `-c`/`-n` (`btrfs_scrub_args` in `indexer/src/scrub.rs`), chosen per filesystem just
before each start, resume or forced start by `choose_scrub_io_class`:

- **real-time, level 0 (`-c 1 -n 0`)** only when every member device listed in
  `/sys/fs/btrfs/<fsuuid>/devices/` (a partition is judged by its disk) runs mq-deadline (the bracketed
  name in `queue/scheduler`) and exposes `queue/iosched/prio_aging_expire`: mq-deadline then dispatches
  a lower class's request once it has waited that long (10 000 ms, 10 s, by default), so real-time can
  delay writes by at most that bound;
- **best-effort, level 0 (`-c 2 -n 0`)** otherwise: any device on BFQ (where real-time preempts
  everything, writes included, with no bound), on another scheduler, on mq-deadline without
  `prio_aging_expire`, or anything unreadable or unexpected (the cautious default).

One log line per filesystem names the class and why, e.g. `Scrub priority on /mnt/x: realtime I/O,
level 0 (-c 1 -n 0): every device runs mq-deadline (sdX, sdY; starvation bounded at 10 s)` or
`... best-effort I/O, level 0 (-c 2 -n 0): sdY runs bfq`. The scrub's I/O touches only the target's own
disks. The CPU side stays nice -20: the work runs in kernel btrfs workers, and a real-time CPU policy
could freeze the desktop. The backup and doctor units stay idle/nice 19. The two flags are listed
under "Deprecated options" in `man btrfs-scrub` (v7.3) because ioprio only works with some I/O
schedulers, naming mq-deadline as one it does not; that is outdated (mq-deadline honours I/O classes,
kernel 7.3.5), and the per-worker `ioprio_set` leaves no other way to lift the workers. A btrfs-progs
that dropped them would fail every scrub on an unrecognised option while the pass still exited 0, so
the weekly doctor checks they are still listed (bd `DAS-Backup-Manager-su1b.3`). `btrdasd setup
--check` reads `das-scrub.service`'s effective `Nice` / `IOSchedulingClass` / `IOSchedulingPriority`
back from systemd and reports any difference from what setup writes — a unit not yet upgraded, or a
drop-in that lowers it. A scrub already running keeps the priority it started with; the unit is
refreshed between runs (`setup --upgrade` refuses while a pass is alive: it holds `/run/das-scrub.lock` for its whole life), and a later start or
resume picks it up.

**Resume-or-start** (bd `DAS-Backup-Manager-292`): each target does not blindly `btrfs scrub start`.
`decide_scrub_start_mode` reads the prior `/var/lib/btrfs/scrub.status.<fsuuid>` record and, when it
is `Aborted` (`canceled:0 finished:0` — what a reboot or an unmount that kills a scrub mid-write
leaves behind) *and* the kernel confirms no scrub is running, issues `btrfs scrub resume -B` (plus the priority flags above) to
continue from the saved position rather than restarting from zero — unless 72 hours have passed since
that scrub first began: resumed, it could no longer count as one complete pass (below), so it starts
afresh with `btrfs scrub start -B -f` (bd `DAS-Backup-Manager-zyz6`). A `finished` or deliberately
`canceled` record, a running scrub, or unreadable liveness all fall through to a plain start — the
decision never acts on a guess. Starting an interrupted scrub over logs a warning
naming any errors the interrupted scrub had found, since the fresh one counts from zero (bd `DAS-Backup-Manager-su1b.39`). If `resume` finds no resumable state after all ("nothing to resume"),
the runner falls back to `btrfs scrub start -B -f` (same flags), which also clears a genuinely stale record. This
matters specifically because the DAS targets are unmounted between backup runs: the position record
lives on the host root keyed by FS UUID, so it survives the unmount, and the next monthly pass
finishes what an interruption left undone instead of silently abandoning it. The decision is a pure
`decide_from(outcome, live_state, counts_until, now)` function so every combination is unit-testable; end-to-end resume
across an unmount/remount is proven by `indexer/tests/scrub_loopback.rs`.

**Reading the record** (bd `DAS-Backup-Manager-zyz6`): the `scrub.status` file is parsed and judged by the
`btrfs-scrub-verdict` crate, shared with other tools that read the same records; `parse_scrub_status`
is a thin adapter and this project keeps the policy (what passes, warns, fails or pays an owed scrub).
The format comes from btrfs-progs, not the kernel, so nothing here is tied to a kernel version. A record
with a missing, duplicated or non-numeric field, another filesystem's row, a cut-off end or an
impossible time is refused whole. btrfs's `duration` leaves out the pauses of a resumed scrub, so such
a scrub's finish is the record file's modification time, not `t_start + duration`. A resumed scrub is one
complete pass only when it finished within 72 hours of its first start. That is a rule about one
filesystem's scrub; the 7 days a paused *pass* can wait (`RESUME_WINDOW_SECS`) is a separate one.

`das-scrub.service` is deliberately dumb (`Type=oneshot`, unbounded `TimeoutStartSec=infinity`,
no `Conflicts=`, no `ExecStopPost` cancel, no `RuntimeMaxSec=`). All ordering against a running
backup is enforced by the engine's own blocking maintenance lock — identical to a manual
`btrdasd scrub run` invocation, so there is no unit-layer special case. The timer default
(`*-*-01 03:05:00`) deliberately fires five minutes after the 03:00 daily
backup on the 1st: the backup already holds the maintenance lock, so the scrub blocks and then
starts the moment the backup finishes. A backup that fires while a pass is running does not wait
for the pass: it claims the lock and the pass yields to it (below, "The scrub yields to a
backup"). The three DAS filesystems are scrubbed **sequentially** in
`[scrub].targets` list order because they share one USB path; the host's native NVMe/SATA
filesystems are scrubbed by the system-scope `btrfs-scrub@` timers outside this project and may
run in parallel with each other and with this engine. `[scrub].enabled` gates
only whether `das-scrub.timer` is enabled by `btrdasd setup`; the engine still honors a manual
run regardless (warn-only). See `.claude/rules/backup.md` for the design rationale.

*Superseded 2026-11-22: a caught-up scrub no longer delays a backup by hours — the pass yields to it;
see bd `DAS-Backup-Manager-su1b.2`.* **Operational note — a caught-up boot scrub can legitimately delay a backup by hours.**
`das-scrub.timer` sets `Persistent=true`, so a monthly fire missed while the host was off (or the
DAS enclosure was disconnected) runs as soon as the timer unit is next active, not just at the next
`OnCalendar=` match. Combined with the service's unbounded `TimeoutStartSec`, a catch-up scrub that
starts shortly before `das-backup.timer` fires can still be mid-pass (a large RAID-1 pass can take
many hours) when the backup would normally start. The blocking maintenance lock makes the
backup wait rather than collide with the scrub — `backup-run.sh` defers, it does not fail — so the
visible symptom is a backup that starts hours late with `journalctl` "waiting on maintenance lock"
lines in between, not a missed or broken backup. This is the designed trade-off (deferral over data
races), not a bug; see the "Locking" section of the `scrub` module doc comment
(`indexer/src/scrub.rs`) for the lock-acquisition order.

**The scrub yields to a backup** (bd `DAS-Backup-Manager-su1b.2`, operator decision 2026-11-01; the
2026-11-01 nightly waited 8 h 28 m behind a pass and a reboot ended it having written nothing). The
maintenance lock stays a single-occupancy room — one holder at a time, and only the holder mounts or
unmounts — but a scrub pass hands the key back when a backup knocks:

- *The knock* is a third lock, `/run/das-maintenance-claim.lock` (root's alone). A backup —
  `backup-run.sh` (dry runs included), `btrdasd backup run|snapshot|send`, the helper's `BackupRun`,
  and nothing else — takes it **shared** after its singleton and holds it only while it waits for the
  maintenance lock (`backup-run.sh` on fd 7, closed for every child it starts meanwhile). A flock,
  not a request file or a signal: it ends with its holder, so a backup killed by SIGKILL leaves no
  request behind and no pid steers the scrub.
- *The scrub* never waits on it: it probes (`LOCK_EX|LOCK_NB`, let go at once) before it first takes the
  maintenance lock and right after, before each filesystem's mount, and at every 5 s poll of its
  `btrfs scrub` child. Lock order stays singleton → (claim) → maintenance, and the claim adds no wait
  anywhere a cycle could form.
- *The yield*: stop the child with SIGTERM and reap it (on kernel 7.3.5 / btrfs-progs 7.3 that leaves a
  `canceled:0 finished:0` record, which resumes; SIGINT and `btrfs scrub cancel` leave `canceled:1` —
  proven by the A1 loop rig), confirm the kernel stopped (else leave the mount and do not resume that
  filesystem), unmount its own mount, write a `yielded` attempt (pid, boot id, claimant, count,
  pause), and only then release the lock. The pass waits outside with its singleton, answers signals,
  takes the lock back once nobody claims, reads `config.toml` again, and runs the same filesystem
  again: `btrfs scrub resume`, keeping the original `t_start`. The backup mounts afresh — no mount
  is handed over, so every job owns the mount it uses.
- *Unanswered*: a holder that is not a yielding scrub (a recovery-OS VM session, doctor, an older
  binary) — after `YIELD_ANSWER_SECS` (180 s) the backup logs one WARN naming it and keeps waiting;
  its exit status does not change. The report's `Scrub yield` row says `OK (scrub yielded after N s)`,
  `WARN`, or `N/A`.
- *Failure shapes*: a pass that yielded and then died reads `interrupted` (health FAIL) — never a
  silent lost month; the next pass resumes. A claim probe that cannot look costs one pause. A dying
  claimant costs at most one pause. Option B (backup and scrub sharing the lock with counted mounts)
  was rejected: its safety would rest on every unmount site, in two languages, obeying a refcount
  protocol, where A keeps one holder by construction.
- By hand: `sudo flock -s /run/das-maintenance-claim.lock <command>` pauses a pass for as long as the
  command runs.

**Pause and resume by hand** (bd `DAS-Backup-Manager-su1b.15`, operator 2026-11-22: pause the scrub,
install, reboot, resume). `btrdasd scrub pause` rides the yield above and then ends the pass instead
of letting it wait:

- *The request* is a file, `/run/das-scrub-pause` (0600 root, `requested_by …`, `requested_epoch …`),
  written only while a pass holds `/run/das-scrub.lock` (no pass, or `btrdasd setup` holding it: nothing
  is written). The command then takes the claim shared, as a backup does.
- *The pass* yields exactly as for a backup (child stopped by SIGTERM, so btrfs keeps a resumable
  `canceled:0 finished:0` record; unmount; `yielded`), and at the top of its wait sees the request: it
  files the cut filesystem `paused` (who asked, when; the last success kept), skips the rest, and ends
  0, its locks released — `das-scrub.service` ends inactive, not failed. The request alone also makes a
  pass yield at checkpoints 3 and 4, so a request left behind still pauses it at its next look; the
  waits for the maintenance lock never wait on the file.
- *The command* holds the claim until the scrub singleton is free, up to `PAUSE_ANSWER_SECS` (240 s);
  then it reads the state: a filesystem `paused` → done, exit 0; none (the pass finished first) → the
  request is taken away, exit 0; not ended in time → exit 1 naming the holder, the request left. It
  never kills anything.
- *While paused* a pass that starts (the timer) does not run: it removes nothing, writes nothing, and
  ends 0 as `paused`. A pass that ran to its end without meeting a request removes it.
- *`btrdasd scrub resume`* refuses while anything holds the singleton (exit 0, nothing changed),
  else removes the request and runs `systemctl start --no-block das-scrub.service`; the pass resumes the
  paused filesystem by its btrfs record (`decide_scrub_start_mode`). A reboot empties `/run`, so after
  one the request is gone and the next start (resume or the timer) runs; the `paused` record stays
  until then.
- *Continuing the paused pass* (bd `DAS-Backup-Manager-su1b.24`): a pass that ends paused writes
  `paused_pass` into the state file — the FS UUIDs it scrubbed to the end (kernel `finished`, whatever
  it found), its first part's start, the pause time; a pass paused again carries it forward, a pass run
  to its end removes it. The next pass to start within `RESUME_WINDOW_SECS` (7 days) of the pause
  leaves those filesystems out (`labels_already_scrubbed`: a log line each, a `DONE` report row) and so
  begins at the paused one. Anything doubtful scrubs: no marker, a stale one, a clock gone back, an
  unreadable state file, a UUID that cannot be resolved.
- *Unread figures* (bd `DAS-Backup-Manager-su1b.22`): an `interrupted` attempt files the counters, bytes and duration its
  btrfs status record held at the interruption (the record must be this run's, the same freshness anchor as a
  finished pass). A scrub that ends while it waits behind a backup (`paused`, interrupted, lock not regained) files
  what its last segment that ran left: btrfs sums a resumed scrub in its record, so nothing is added up
  (bd `DAS-Backup-Manager-su1b.28`). A record that is missing, unreadable or stale, or a scrub paused before it ran, files
  `counters_unknown: true` (counters and `bytes_scrubbed` are then placeholders, absent in older files = measured):
  `scrub status` (`--json`: `figures_unknown: true`) and the report print `unknown`, health's `error_total` is `null`, never 0 or "no errors".
  The duration comes from the same record (bd `DAS-Backup-Manager-su1b.35`). No key marks it unread:
  `duration_secs` stays a number for every reader, and a 0 is a measurement only under an outcome read from a
  record (`finished`, `canceled`, `aborted`); under any other it reads `unknown` (`--json`: `null`).
- *Sizes in the Drives tab* (bd `DAS-Backup-Manager-su1b.29`): a target that is not mounted, or could not be
  read, has `total_bytes: 0` in the `HealthQuery` JSON, meaning "not measured". The table then shows the newest
  reading in the same JSON's `growth` series (from `growth.log`), with its date in the tooltip; a dash when the
  log holds none.
- *In the GUI* (bd `DAS-Backup-Manager-su1b.18`): the Health dashboard's Drives tab has **Pause Scrub** (offered
  while the reply's `scrub_running` is true or a target's latest attempt reads `running` or `yielded`) and
  **Resume Scrub** (offered while one reads `paused` and neither says a pass runs). They call the helper's `ScrubPause` / `ScrubResume`, which call `pause_pass_at` /
  `resume_pass_at` directly (resume starts `das-scrub.service`, `--no-block`); each has its own polkit
  action (`org.dasbackup.scrub.pause`, `org.dasbackup.scrub.resume`, `auth_admin_keep` for an active
  session, nothing for an inactive one). The client calls them asynchronously on the long-timeout
  interface, because a pause waits up to `PAUSE_ANSWER_SECS` (240 s); a pass that does not end in time is
  an error naming the request left in place, as on the command line. The `HealthQuery` JSON's `scrub`
  object carries `paused_since_epoch` and `paused_by` for a paused target; the Scrub column then reads
  `Paused` (amber) with since and by in the tooltip. A failed request is shown as
  `Pause Scrub failed: …` or `Resume Scrub failed: …`.
- *Reading it*: `paused` is not in progress and never `interrupted`; `scrub status` shows `PAUSED`
  with since and by; health is a WARN naming since, how long and by whom (a FAIL only when the last
  success is older than `fail_age_days`); the report's status line reads `PAUSED`. The resumed pass
  starts from the first `[scrub].targets` entry, so a filesystem that finished before the pause is
  scrubbed again.

**Health integration** (`indexer/src/health.rs`, bd `DAS-Backup-Manager-5kb`): `TargetHealth::scrub`
reports per-filesystem age (days since the last `finished`, zero-error scrub), WARN/FAIL against
`[scrub].warn_age_days` / `fail_age_days`, and an immediate FAIL for any aborted/canceled/errored
latest attempt or nonzero error counter — regardless of how recent or clean an earlier success was.
A `finished`, error-free attempt that read no data (metadata alone does not count) is **unproven** (bd `DAS-Backup-Manager-nsvh`): WARN, never
OK, and no success age is taken from it, including one an earlier version filed as a success; `scrub status`
shows `UNPROVEN` and the pass report reads `COMPLETED WITH WARNINGS` when nothing failed. A resumed scrub
that finished more than 72 hours after its first start (`late` in `scrub-state.json`, bd
`DAS-Backup-Manager-zyz6`) is unproven too; errors it found still fail.
A scrub is recorded `running` (pid and boot id) before it starts and replaced by its result as soon as
its filesystem is done; a pass caught by SIGTERM/SIGINT/SIGHUP stops its `btrfs scrub`, records
`interrupted` with the signal, skips the remaining targets, unmounts, and dies of that signal, so the
unit's exit status is unchanged (bd `DAS-Backup-Manager-weo`). A `running` record whose process is gone or
whose boot has passed reads as `interrupted` in `scrub status` and health (immediate FAIL, like an
aborted scrub); a live one is judged by the age of the last success. Readers also know `yielded`, a pass
paused for a backup and waiting to resume the same filesystem (bd `DAS-Backup-Manager-su1b.2`): it carries
pid and boot id like `running` and is read the same way (`YIELDED` with its holder and time in `scrub status`,
judged by age in health; `interrupted` once its process is gone). The pass writes it as it gives the lock up
(below); the scrub report lists
each yield of a target as information, never as a problem.
It reads **only** `scrub-state.json` (mode `0644`), never the raw per-device
`/var/lib/btrfs/scrub.status.<fsuuid>` record (mode `0600`, root-only, and the exact record type
that made an aborted `system-recovery-A` scrub look healthy for 64 days). This keeps `btrdasd health`
(any user) and the GUI's `HealthQuery()` (root, via `btrdasd-helper`) in agreement — see the
`ScrubHealth` doc comment in `health.rs` for the full rationale.

**Snapshot numbers** (bd `DAS-Backup-Manager-5237.16`): one pass over a mounted target
(`health::read_snapshots`) gives its snapshot count; a target that was
not read has no count (`None` / `null`), never 0. `btrdasd health` and a run's report read live. The
helper does not walk a target while a job holds the backup singleton or the maintenance lock — a
directory read on a filesystem btrbk is receiving into waits for minutes — and serves the last reading
it took (`health::KeptSnapshots`, in memory, by target label) with its age, or unknown. It finds a
lock held by reading, never by trying it: the holder's record in the lock file names a running
process, or `/proc/locks` lists a flock on the file. Calls that arrive while a `HealthQuery()`
reply is being made share that reply.

The `HealthQuery()` reply carries these readings (`btrdasd-helper.rs`, from `health::HealthReport`):

- `targets[].snapshot_reading_age_secs`: age in seconds of that target's `snapshot_count` when it is the kept reading served because a job held the targets; `null` when the count was read for this reply
- `services.targets_busy`: `true` when a backup, scrub or other job held the targets, so their snapshot directories were not walked
- `scrub_running`: `true` while a scrub pass (or `setup`, which takes the same lock) holds `/run/das-scrub.lock`, read without taking it; the GUI offers **Pause Scrub** on it, also before any target of the pass has an attempt recorded
- `last_backup`, and the same value under `services.last_backup`: when the newest successful run ended, `YYYY-MM-DD HH:MM` in UTC; `null` when none has succeeded or the history could not be read
- `services.last_backup_age_secs`: seconds from `last_backup` to now, computed by the helper; `null` when `last_backup` is `null` (the GUI's `Last Backup` line says so rather than showing a number)

**Last backup** (bd `DAS-Backup-Manager-5237.18`): the time the newest successful run in the run
history ended (`db::newest_successful_run_read_only`), not a reading of the targets, so it is known
while they are unmounted. An unreadable history is a warning.

**Recovery OS reading** (bd `DAS-Backup-Manager-5237.21`): the same rule. A mirror target is read
live only when it is mounted and no job holds the targets; while one does, the helper answers from
the record the last run kept (`recovery_os::health_reading`), and a drive with no record is said to
be held, not unmounted.

### Indexing Pipeline

```text
btrdasd walk /mnt/backup-target
         │
         ├──▶ discover_snapshots()       Scan target for source/name.timestamp dirs
         │         │                     Parse dirname with regex: ^(.+)\.(\d{8}T\d{4,6})$
         │         ▼
         │    Filter out already-indexed snapshots (by source, name and timestamp —
         │    a copy on another target is recorded in snapshot_targets, not re-indexed)
         │
         ├──▶ For each new snapshot:
         │         │
         │         ├──▶ scan_directory()   walkdir recursive traversal (soft-fail on errors)
         │         │         │
         │         │         ▼
         │         │    Vec<FileEntry> { path, name, size, mtime, file_type }
         │         │
         │         └──▶ index_snapshot()   Span-based deduplication:
         │                   │              - Unchanged file → extend span (last_snap = new)
         │                   │              - Changed file   → upsert file, new span
         │                   │              - New file       → insert file + span
         │                   ▼
         │              SQLite DB updated
         │
         └──▶ Print summary (discovered/indexed/skipped + per-snapshot stats)
```

### GUI Read Path

```text
btrdasd-gui
         │
         ├──▶ DBusClient (org.dasbackup.Helper1)
         │         │
         │         ├──▶ IndexListSnapshots()  → SnapshotModel (tree: date groups → snapshots)
         │         ├──▶ IndexListFiles()      → FileModel (paginated, 10k per page)
         │         ├──▶ IndexSearch()          → SearchModel (FTS5 results with span info)
         │         ├──▶ IndexStats()           → Stats display
         │         ├──▶ IndexBackupHistory()   → BackupHistoryView
         │         ├──▶ IndexSnapshotPath()    → Snapshot path resolution
         │         ├──▶ HealthQuery()          → HealthDashboard (SMART, growth, services)
         │         ├──▶ RecoveryOsStatus()     → RecoveryPanel (recovery drives: records, schedules, sessions)
         │         ├──▶ RecoveryOsRecord()     → RecoveryPanel Record button (a job: the CLI's `recovery-os record` for one drive; org.dasbackup.recovery-os)
         │         ├──▶ PanelConfigGet()       → BackupPanel (labels, boot.enabled, from the parsed config)
         │         ├──▶ ConfigCheck()          → ConfigDialog (unknown-key warnings before a save)
         │         ├──▶ ConfigGet()            → ConfigDialog (the file's text, as it is)
         │         ├──▶ CoverageList()         → CoverageDialog (pairs no longer backed up; org.dasbackup.index.read)
         │         ├──▶ CoverageAccept(v,s,t)  → CoverageDialog (accept one pair, named whole; org.dasbackup.config)
         │         ├──▶ RaidAcceptPreview(l)   → RaidAcceptDialog (what `raid accept` would show; org.dasbackup.raid.accept)
         │         ├──▶ RaidAccept(l, typed)   → RaidAcceptDialog (the typed label compared again; org.dasbackup.raid.accept, auth_admin)
         │         ├──▶ ScrubPause()           → HealthDashboard Pause Scrub (async; scrub::pause_pass_at, up to 240 s; org.dasbackup.scrub.pause)
         │         └──▶ ScrubResume()          → HealthDashboard Resume Scrub (async; scrub::resume_pass_at; org.dasbackup.scrub.resume)
         │
         ├──▶ SnapshotTimeline            Custom QPainter widget (visual timeline)
         ├──▶ SnapshotWatcher             QFileSystemWatcher → auto-detect new snapshots
         ├──▶ IndexRunner                 D-Bus IndexWalk → trigger index walk
         └──▶ RestoreAction               KIO::copy file restore with destination chooser
```

## Database Architecture

### Schema

The SQLite database at `/var/lib/das-backup/backup-index.db` (schema version 8, kept in
`PRAGMA user_version`) uses four index tables, two history tables, three coverage tables and an FTS5
virtual table:

```sql
snapshots (id PK, name, ts, source, path UNIQUE, indexed_at)
files     (id PK, series, path, name, size, mtime, type)  -- UNIQUE(series, path); series = snapshot name + source
spans     (file_id FK, first_snap FK, last_snap FK, PK(file_id, first_snap))
snapshot_targets (snapshot_id FK ON DELETE CASCADE, target_root, path,
                  PK(snapshot_id, target_root))   -- schema v3, which targets hold a snapshot
files_fts (FTS5 virtual: name, path — synced via triggers)
backup_runs  (id PK, timestamp, success, mode, snaps_created, snaps_sent, bytes_sent,
              duration_secs, errors)              -- run history, read by the GUI; schema v4: a
                                                  -- count the run could not take is NULL; v6: so
                                                  -- is a size it could not measure
coverage_state    (id PK = 1, first_recorded, last_recorded, checks)   -- schema v5: no row = no record yet
coverage_baseline (volume, subvolume, target, target_identity, source_label, first_covered,
                   last_covered, dropped_since, dropped_checks, drop_rule, subvol_uuid,
                   volume_uuid, PK(volume, subvolume, target))  -- the pairs scheduled at the last recorded run, and
                                                  -- dropped ones until restored, gone or accepted;
                                                  -- v7: subvol_uuid follows a renamed subvolume;
                                                  -- v8: volume_uuid a volume mounted elsewhere
coverage_accepted (id PK, volume, subvolume, target, drop_rule, dropped_since, accepted_at)  -- accept log
```

The schema-5 tables are added by `CREATE TABLE IF NOT EXISTS` after schema 4's (nothing existing is
rebuilt), a schema-4 binary opening a schema-5 database never reads them, and `reindex --rebuild` keeps
them with the run history (bd `DAS-Backup-Manager-sp78.1`). Schema 6 makes `backup_runs.bytes_sent`
nullable by the same one-transaction rebuild as schema 4 (every row, id and value kept; a stored 0 stays
0, since nothing tells an old measured nothing from an old unknown). A run's size is each target's growth
across btrbk, summed; a target read once and not twice, or unreadable, makes the whole size unknown — never
0, and never that target's whole used space (bd `DAS-Backup-Manager-3lpr`). A schema-5 binary opens a
schema-6 database without migrating it and fails to read a NULL size (see `INSTALL.md`).

### Span-Based Deduplication

Instead of recording every file in every snapshot (which would produce millions of rows), spans compress consecutive identical file appearances:

```text
File: /home/user/document.pdf (unchanged across snapshots 5–12)

Naive model:  8 rows in a join table (1 per snapshot)
Span model:   1 row → spans(file_id=42, first_snap=5, last_snap=12)
```

When snapshot 13 arrives:

- If the file is unchanged → `UPDATE spans SET last_snap=13` (extend)
- If the file changed → new span `(file_id=42, first_snap=13, last_snap=13)` + update file metadata
- If the file is gone → no action (span accurately records last appearance)

### FTS5 Synchronization

Three triggers keep the FTS5 index consistent:

| Trigger | Event | Action |
| --- | --- | --- |
| `files_ai` | `AFTER INSERT ON files` | Insert into FTS5 |
| `files_ad` | `AFTER DELETE ON files` | Delete from FTS5 |
| `files_au` | `AFTER UPDATE ON files` | Delete old + insert new in FTS5 |

### Performance Indexes

| Index | Columns | Query Pattern |
| --- | --- | --- |
| `idx_snapshots_source_name` | (source, name) | Group snapshots by source during walk |
| `idx_snapshots_ts` | (ts) | Chronological ordering |
| `idx_spans_file_id` | (file_id) | Lookup spans for a file |
| `idx_files_name` | (name) | Direct file name lookups |
| `idx_files_series_path` | (series, path) UNIQUE | File deduplication within one subvolume series |
| `idx_spans_last` | (last_snap) | Span extension queries |
| `idx_snapshot_targets_snap` | (snapshot_id) | Which targets hold a snapshot |
| `idx_backup_runs_ts` | (timestamp) | Run history ordering |

### Concurrent Access

- **WAL journal mode** enables simultaneous reads and writes
- The indexer (`btrdasd walk`) holds a write connection
- The GUI accesses the database through `btrdasd-helper` D-Bus methods (no direct database connection)
- `PRAGMA optimize` runs on connection close (via Rust `Drop` impl)

## Installer Architecture

### Config-Driven Design

`Config::save` (a `Config`) and `Config::save_text` (the GUI editor's whole text, via the helper's `ConfigSet`) are the only writers of `config.toml`; both go through one private edit step (`edited_into_with`). It parses the file with its spans (`toml_edit::Document`), compares what this version knows of it with the `Config` saved — array elements matched on unchanged content, then `label` / `name`, a rename never inferred — and turns each difference into a splice on the original bytes (`config::splice`): a value's bytes replaced, a key's line or an entry's own text taken out, new text indented like the line it follows and ending as that line does. Text is only looked into between the parser's spans or inside a decor span, so a comma or `#` inside a string is never taken for punctuation, and every byte outside a splice — comments, unknown keys, blank lines, line endings inside multi-line strings, a BOM, a missing final newline, dotted-key order — is copied as it is. A removed array-of-tables element takes its header's line to its last line (its own sub-tables and entries included); the comment and blank lines around it stay, one blank line where two would meet; one that held keys this version does not read (checked against `key_schema`) or comments of its own is named, by its index in the file, in a warning `Config::save` prints on stderr once the new file is in place (`Config::save_reporting`, bd DAS-Backup-Manager-m0pr.2). A kept element in a new order moves with the comment blocks touching it. The edit also writes out the backup-scoping keys the file leaves out (`splice::PINNED`: what is backed up, where, for how long, and the restore allow-list) and every subvolume entry's snapshot name as btrbk.conf's renderer derives it today (`Config::with_pinned_snapshot_names`); a new top-level table goes at the end of the file. A missing file is written fresh, an unreadable one refused unchanged, and the result must read back as exactly the `Config` saved. `ConfigGet` returns the file's text as it is. The one `config.toml` written whole is a recovery drive's, regenerated from the host's at each boot by `das-recovery-state-sync.sh` (bd DAS-Backup-Manager-28il, DAS-Backup-Manager-5237.4).

The installer uses a TOML configuration file (`/etc/das-backup/config.toml`) as the single source of truth:

```text
wizard → Config struct → config.toml (save)
                              │
                              ▼
                    GeneratedFiles::generate()
                              │
                              ▼
                    installer::install() → write files + manifest
```

Every file setup writes is replaced whole — `fsutil::write_atomic_mode`, which every writer of
`config.toml` and `btrbk.conf` uses too: a temp file of the write's own (`.NAME.PID.N.tmp`, made only
under a free name), given its mode (scripts 0755, any other file the mode it had) and, written by
root, the old file's owner and group, flushed, renamed over the old one, the directory flushed — so
a backup already reading a script keeps the old file, and two writers never meet. Every mode that writes or removes these files (install,
`--modify`, `--force`, `--upgrade`, `--uninstall`, `--uninstall-all`) does it holding
`/run/das-backup.lock`, `/run/das-scrub.lock` (a scrub pass holds it for its whole life, also while
it waits for maintenance) and then `/run/das-maintenance.lock`, taken without waiting before the first
write, or refuses with exit 75 on stderr, changing nothing; `--modify` also refuses when
`config.toml` changed while its wizard was open. `install`, `uninstall` and `uninstall_all` take the
proof of that hold (`installer::SetupLocks`) as an argument, and `setup::dispatch` reaches the host
only through `SetupHost`, so tests drive every mode on a scratch tree.

### Config Sections

| Section | Fields | Purpose |
| --- | --- | --- |
| `general` | version, install_prefix, db_path, log_file, growth_log, last_report, btrbk_conf | Global settings |
| `init` | system (systemd/sysvinit/openrc) | Init system selection |
| `schedule` | incremental, full, randomized_delay_min | Backup timing |
| `das` | model_pattern, expected_link_mbit_s, io_scheduler, nr_requests, mount_opts, member_wait_secs | DAS enclosure match, I/O scheduler and request queue size, target mount options, the RAID-1 guard's wait for a late member |
| `boot` | enabled, subvolumes[], archive_retention_days | Boot subvolume archival + pruning (`boot-archive-cleanup.sh`) |
| `scrub` | enabled, on_calendar, targets[], warn_age_days, fail_age_days | Scheduled BTRFS scrub (`btrdasd scrub`, `das-scrub.timer`) |
| `doctor` | exclude[], max_snapshot_age_days | Older exclusion list, still read and merged with `[subvolumes].exclude`; the delivery check's age limit (default 3) |
| `subvolumes` | exclude[] | Glob patterns the backup run must not adopt (`btrdasd subvol sync`); a pattern also covers everything nested under it; only the exact pattern `/` excludes a volume's top level (entry `.`, adopted primary-only) |
| `restore` | allowed_roots[] | Where a restore may write (an unoverridable denylist is checked first) |
| `recovery_os` | max_age_days | Age past which a mirror target's own OS is reported STALE (`btrdasd recovery-os`) |
| `recovery_os` | package, package_sha256 | The das-backup-manager package an unattended recovery-drive session installs when given none; shape checked by `config::recovery_package_path_is_valid` and `sha256_is_valid`, both or neither; printed by `dump-env` as `DAS_RECOVERY_OS_PACKAGE` and `DAS_RECOVERY_OS_PACKAGE_SHA256` only when set; `recovery_os::warn_of_older_package` compares a drive's version with the one in the file name through `vercmp` |
| `recovery_os` | timezone | The new recovery OS's time zone, an IANA name checked by shape and against `/usr/share/zoneinfo` by `config::timezone_error`; printed by `dump-env` as `DAS_RECOVERY_OS_TIMEZONE` always (the configured zone, else the host's own via `config::host_timezone_at`, else UTC); `provision` hands it to `recovery-os-install.sh` as `DAS_INSTALL_TIMEZONE`, which checks the zone file in the new OS |
| `recovery_os` | local_docs_dir | The installation's own recovery documents, carried to a rebuilt drive by `provision` and refreshed from the newest root snapshot at every recovery boot (`das-recovery-state-sync`); their marked lists, subvolume tables and filesystem blocks filled by `local_docs::refresh_dir` (one cached `local_docs::Probe` for the read-only commands; a `filesystem target=` block is read only when `mount::target_mounted_on_host` finds that target mounted with its `mount_uuid`, and is kept otherwise; the `devices` inventory, one table over every source volume and target, is read only when every target is; nothing is mounted) (`btrdasd docs refresh`, run by `backup-run.sh` before btrbk); unset, `<config dir>-docs`, resolved once by `config::local_docs_dir` and printed by `dump-env` for the scripts; never inside the config's directory; the three guides installed under `share/das-backup/docs/` are rendered into it first by `doc_templates::refresh_all` (`{{name}}` filled from config.toml or one read-only `findmnt`, a name nothing supplies left as `[FILL IN: name]`; written atomically 0644 only when the text differs; a symlink at the destination refused; `author-*.md` never templates) |
| `source[]` | label, volume, device, snapshot_dir, target_subdirs[], target_labels[], subvolumes[] (name, snapshot_name, adopted, retired, after_index) | BTRFS sources; `adopted` / `retired` dates are written by the backup run; empty `target_labels` = every target |
| `target[]` | label, serials[], mount_uuid, mount, role (primary/mirror), display_name, esp_partuuid (mirror only), retention (daily, weekly, monthly, yearly) | Backup targets; mounted by `mount_uuid` when set, else by serial; a mirror's `esp_partuuid` names its own ESP for the recovery-OS reading's read-only loader check |
| `email` | enabled, smtp_host, smtp_port, from, to | Email reports |
| `gui` | enabled (bool) | GUI installation toggle |

**Removed section**: `[esp]` (enabled, source_path, method, packages[]) — ESP/boot mirroring
is no longer part of the project. Old
`config.toml` files with a leftover `[esp]` section are silently ignored by serde on load.

### Template Engine

Templates are rendered programmatically (no external template files):

| Function | Output | Description |
| --- | --- | --- |
| `btrbk_conf::render_btrbk_conf()` | `btrbk.conf` | Per-source volume blocks with target retention; retired entries are left out. In the library because the backup run, the `subvol` commands and the GUI helper's saves regenerate it too |
| `render_systemd_service()` / `render_systemd_timer()` | `das-backup{,-full}.{service,timer}` | ExecStart with full flag support, `SuccessExitStatus=3` (a run that began and failed); OnCalendar with RandomizedDelaySec |
| `render_systemd_scrub_service()` / `render_systemd_scrub_timer()` | `das-scrub.{service,timer}` | Monthly scrub from `[scrub].on_calendar` |
| `render_systemd_doctor_service()` / `render_systemd_doctor_timer()` | `das-backup-doctor.{service,timer}` | Weekly drift check, `SuccessExitStatus=1` |
| `render_udev_udisks_ignore()` | `/etc/udev/rules.d/99-das-backup-udisks-ignore.rules` | Hides every target from udisks2 by serial and `mount_uuid`; names each configured `esp_partuuid` ESP `RECOVERY` so fwupd never mounts it |
| `render_udev_io_scheduler()` | `/etc/udev/rules.d/99-das-backup-io-scheduler.rules` | Pins `[das].io_scheduler`, then `[das].nr_requests` (a scheduler switch resets it; bd `su1b.8`), on each target's whole disk (`ID_SERIAL_SHORT`, `add\|change`) so it holds between runs and beats the host's generic rotational rule; `None` (no file, a stale one pruned by the manifest diff) when empty; `Config::validate` and `generate` refuse a name outside `IO_SCHEDULERS`. `setup --check` compares the file with the render and reads each drive's live `queue/scheduler`; `setup` re-applies it with a `udevadm trigger` matched on the serials (bd su1b.4) |
| `render_cron_entry()` | cron lines | For sysvinit/OpenRC systems |
| embedded scripts (`include_str!`) | `backup-run.sh`, `backup-verify.sh`, `boot-archive-cleanup.sh` | Real production scripts installed flat at `${prefix}/lib/das-backup/` (same layout as cmake's install) |

No email config file is generated because this project stores no mail
credential: reports are submitted unauthenticated to the local relay named by
`[email].smtp_host`/`smtp_port`. No ESP sync hook is generated.

The generated units are files in a directory of their own beside the config's, `<config dir>-units`
(`/etc/das-backup-units`; `unit_links::units_dir`, derived, never a config key), and systemd reads each
through a link of the same name in `/etc/systemd/system/` (bd `DAS-Backup-Manager-5237.7`): the
directory holds nothing but this project's units, so it can be versioned whole. Every write, enable,
disable and removal of them goes through `indexer/src/unit_links.rs`, because systemd treats a linked
unit differently from a file in its own directory (systemd 262, observed):

- `systemctl disable` removes the unit's link as well as its `timers.target.wants` link, so a unit that
  is to stay (`schedule disable`, a scrub timer switched off in the config) is linked again afterwards.
- A unit whose link goes at a reload while it is active is left `failed` — the state a supervisor
  restarts. `disable --now` does exactly that (unlink, reload, then stop), so it is never used on these
  units: the timer is stopped first and the disable is `--no-reload`.
- A unit written before as a regular file in `/etc/systemd/system/` is replaced by its link in one
  rename; a timer armed from it keeps its next elapse across that and the reload.
- A masked unit (a link to `/dev/null` at its name) or any foreign link refuses the install before
  anything is written. Drop-ins stay in `/etc/systemd/system/<unit>.d` and `/run/systemd/system/<unit>.d`;
  one inside the units directory is not read.

The recovery-OS schedule units the helper writes (`das-recovery-os-update-<label|both>.{service,timer}`, in no manifest) are placed the same way, through `unit_links` only: a file each in the units directory, systemd's name the link. The helper's set refuses a masked or foreign link before it writes or asks anything of systemd, and its undo and clear stop the timer, disable the pair in one `--no-reload` call, remove both units' files and links, then reload. `setup --upgrade` moves a pair an older version left as regular files; `setup --uninstall` retires and removes a pair in either layout.

The manifest lists each unit's file and its link. They are the only copies: CMake installs
just `btrdasd-helper.service`. Until bd `DAS-Backup-Manager-7rf` it also installed its own
`das-backup{,-full}.{service,timer}` under `<prefix>/lib/systemd/system` — a second writer of the
same units, which systemd ran whenever setup's were gone, with a USB-glob condition and a
six-hour timeout setup's never had. `setup --upgrade` removes the copies older versions left under
`/usr` and `/usr/local`, only those whose bytes are a version this project installed
(`src/setup/retired_units.rs`). Every service is ordered
`After=local-fs.target`; the backup and scrub services are also ordered after
`time-sync.target`, because retirement and expiry dates come from the clock.
Default schedules (`btrdasd setup` installs these; adjust via the timer units):

| Unit | Schedule | Runs |
| --- | --- | --- |
| `das-backup.timer` | daily 03:00, up to 30 min random delay | `backup-run.sh` |
| `das-backup-full.timer` | Sunday 04:00, up to 30 min random delay | `backup-run.sh --full` |
| `das-scrub.timer` | 1st of the month 03:05, no random delay | `btrdasd scrub run` |
| `das-backup-doctor.timer` | Sunday 02:00 | `btrdasd doctor --check-drift --email` |

All four timers are `Persistent=true`. `btrdasd-helper.service` (`Type=dbus`,
bus name `org.dasbackup.Helper1`) is installed by CMake, not generated; it is
enabled by setup and is also D-Bus-activatable.

### System Detection

The `detect` module auto-discovers the host environment:

| Detection | Method | Output |
| --- | --- | --- |
| Block devices | `lsblk --json` parsing | USB/SATA/NVMe devices with size, serial, partitions |
| BTRFS subvolumes | `btrfs subvolume list` parsing | Subvolume paths and IDs |
| Init system | `which systemctl`, `which rc-service`, `/etc/init.d` existence | systemd/openrc/sysvinit (systemd if none match) |
| Package manager | Binary existence checks | pacman/apt/dnf/zypper/apk |
| Dependencies | `which` checks for btrbk, btrfs, smartctl, etc. | Missing dependency report |

### Manifest Tracking

Every install writes `/etc/das-backup/.manifest` — a plain-text list of generated file paths. This enables:

- `--uninstall`: Remove exactly the files that were installed
- `--upgrade`: Regenerate the same files from updated config
- `--check`: Verify all manifest files exist (presence only, not content), alongside config validation, relay reachability, targets without `mount_uuid`, the udisks hiding read back from udev, and dependencies

## Recovery Drive Provisioning

A recovery drive's OS is rebuilt by two scripts. `scripts/recovery-os-vm.sh provision` runs on the host: it checks that the other recovery drive is a usable fallback, builds a payload cdrom (the installer and the pinned package) with xorriso, boots the drive's own VM from the CachyOS live ISO, and runs the installer's steps through the guest agent; then it boots the new OS under a freshly defined session guard, proves it (kernel, sync-unit status, desktop processes, a screenshot) and only then has the new OS delete the set-aside names. `scripts/recovery-os-install.sh` runs as root inside the live system: it renames the OS subvolumes on partition 2 to `*.replaced.<stamp>` by an exact allowlist recorded in a manifest, copies and reformats partition 1, installs the baseline and the project package, and writes the loader entries; `undo` renames the set-aside names back. The host writes nothing to the drive, partition 2 keeps every received backup, and `das-recovery-state-sync` (extended with the splash messages and the boot measurement) runs in the new OS. The installer's package step writes into the drive's marker where the host's snapshots are (`target_subdir=`, `root_series=`, `state_series=`, from `btrdasd config dump-env` run on the host's config in the target by `btrbk_conf::recovery_series`); the sync reads them from the marker alone and refuses, changing nothing, when one is missing or not a plain name (bd DAS-Backup-Manager-pzj6). Since its 2.0.0 the drive's live state is a writable snapshot of the newest received `das-state`, `.das-recovery-state/current` at partition 2's top level, mounted at `/var/lib/das-backup`: outside every OS root the installer renames, and not shaped `<name>.<stamp>`, so `indexer::discover_snapshots` on the host never takes it for a backup (bd DAS-Backup-Manager-eg4j.10). The procedure is in the disaster recovery guide, "Building a recovery drive".

## Privilege Boundary

`btrdasd-helper` is a root daemon on the system bus, reachable by unprivileged local clients. Polkit answers *may this caller perform this action* — it says nothing about *which object*. Four rules follow. The first three were introduced in 0.7.20.0 after an independent review found each one violated; 0.7.21.0 found rule 1 violated a second time in a different parameter, and added rule 4:

1. **No path arrives from the caller.** The daemon reads and writes exactly one configuration file, `CANONICAL_CONFIG`, and opens exactly one index database, `canonical_db_path()` (resolved from `general.db_path` in that config). Seventeen methods previously took a `config_path` and passed it to `Config::load`/`save` as root, so `ConfigGet` — whose action `org.dasbackup.config.read` the installed policy grants to any active session with **no prompt**, so the GUI can list sources at startup — doubled as an unauthenticated root-privileged read of any TOML-parseable file (`bd DAS-Backup-Manager-wd7`).

   The same defect survived one indirection further out until 0.7.21.0: seven `Index*` methods took a `db_path` and handed it to `Database::open` as root. That is **not a read** — `Connection::open` creates the file when absent, `journal_mode=wal` creates `-wal`/`-shm` sidecars, and `execute_batch(SCHEMA_SQL)` + `migrate()` write into it, so an existing SQLite database anywhere on the host would be opened and *migrated*. Six of the seven sit behind `org.dasbackup.index.read`, which is `allow_active=yes` — **no authentication prompt at all** (`bd DAS-Backup-Manager-gko`). Fixing one parameter did not fix the class; a path parameter on a root daemon is the defect, whatever it is called.
2. **A destination is policy, not a parameter.** Restore paths are checked against `[restore] allowed_roots` and an unoverridable denylist before anything is created, and writes use `O_NOFOLLOW` (`bd DAS-Backup-Manager-s05`) at every directory on the way, each reached by fd one name at a time, so no link swapped in after the check carries a copied file anywhere (`restore::DirFd`, bd `DAS-Backup-Manager-fcmk`; the `btrfs receive` fast path gets the held directory as `/proc/<pid>/fd/<n>`, bd `DAS-Backup-Manager-sp78.18`). The denylist covers the paths where a restored file becomes executable code or changes system identity, and since 0.7.22.0 also `/srv/http` and `/srv/ftp` — a file restored into a document root is *served*, which is the same property reached by a network path rather than an exec path.
3. **Authorization of an action is not authorization over an object.** `JobCancel` checks polkit *and* that the caller owns the job; job ids are broadcast on every progress signal, so the action check alone let any authorized client abort anyone's work (`bd DAS-Backup-Manager-h2s`).
4. **A source is policy too, not just a destination.** Rule 2 constrained where a restore may *write* and left unconstrained where it may *read*, so an authorized caller could have root copy `/etc`, `/root`, or another user's home into a permitted destination and then read it unprivileged. `restore::check_source_allowed()` requires the snapshot to resolve inside a configured backup target before anything is read, and fails closed when no targets are configured (`bd DAS-Backup-Manager-7ra`).

The daemon also participates in the same singleton + maintenance lock interlock as `backup-run.sh` and the scrub engine. It did not until 0.7.20.0: `bd DAS-Backup-Manager-pe6` fixed the CLI in 0.7.15.0 and never reached the daemon the GUI actually calls (`bd DAS-Backup-Manager-dca`). The singleton locks are `/run/das-backup.lock` (backup, any path), `/run/das-scrub.lock`, `/run/das-doctor.lock` and `/run/das-reconcile.lock`, all non-blocking. Every side takes its singleton first, then the shared `/run/das-maintenance.lock`: backup and scrub wait for it, doctor and reconcile defer if it is held. The `IndexWalk`, `RestoreFiles` and `RestoreSnapshot` jobs take only the maintenance lock, as the CLI's `walk` and `restore` do (`bd DAS-Backup-Manager-frb`): they wait for it, logging one line that names the holder, and a job cancelled while it waits ends `cancelled` at once, having mounted nothing. Mounting a target needs the proof that the lock is held — `mount::ensure_targets_mounted` takes a `maintenance::MaintenanceHeld` — so no path can skip it.

## Build System

### CMake + ExternalProject

The root `CMakeLists.txt` orchestrates both C++ and Rust builds:

```cmake
option(BUILD_GUI     "Build KDE Plasma GUI (requires Qt6/KF6)" ON)
option(BUILD_INDEXER "Build btrdasd Rust binary via cargo"      ON)
option(BUILD_HELPER  "Build btrdasd-helper D-Bus daemon"        ON)
```

- `BUILD_INDEXER=ON`: Uses `ExternalProject_Add` to invoke `cargo build --release` for all Rust targets
- `BUILD_HELPER=ON`: Builds `btrdasd-helper` D-Bus daemon and installs polkit/D-Bus configuration
- `BUILD_GUI=ON`: Uses `add_subdirectory(gui)` with standard KDE/Qt6 CMake modules
- `BUILD_GUI=OFF`: Skips Qt6/KF6 dependency entirely (headless CLI-only build)

## Security & Design Decisions

### Memory Safety

**Rust for the indexer**: The content indexer processes untrusted filesystem data (file paths, names, sizes from backup snapshots). Rust eliminates buffer overflows, use-after-free, and data races at compile time. `unsafe` is confined to single-call `libc` FFI wrappers — `geteuid`, `flock`, `statvfs`, `syncfs`, `gethostname`, `time`/`localtime_r` — plus `std::env::set_var`/`remove_var` in tests; `btrdasd-helper` has none.

**C++20 for the GUI**: The GUI uses Qt6/KF6 which requires C++. It holds no database connection and no privileged code — everything goes through `DBusClient`. Its components use:

- Qt parent-child ownership for widget and object lifetime (objects are created with `new` and a parent, and released with `deleteLater()`; the one manual `delete` frees layout items Qt has handed back from a layout)
- Compiled with `-Wall -Wextra -Wpedantic -Werror` — zero warnings policy

**Bash scripts**: All scripts use `set -euo pipefail` for fail-fast behavior.

### SQL Injection Prevention

Every database operation uses parameterized prepared statements exclusively:

```rust
// Rust (rusqlite) — parameterized query
conn.query_row("SELECT id FROM snapshots WHERE path = ?1", params![path], |row| row.get(0))
```

The GUI issues no SQL at all; every query runs in the Rust library, behind `btrdasd-helper`.
No string concatenation is used to build SQL queries anywhere in the codebase.

### File Permission Hardening

| File | Mode | Owner | Reason |
| --- | --- | --- | --- |
| `/etc/das-backup/config.toml` | `0o644` | root | No secrets — mail submission is unauthenticated; the relay's upstream key lives in `/etc/postfix/sasl_passwd` (root-only) |
| Generated scripts | `0o755` | root | Executable by system |
| `/var/lib/das-backup/backup-index.db` | `0o644` | root | Writable by the indexer (root); readable by any local user — the GUI itself reads it only through `btrdasd-helper` |

### Database Integrity

- **WAL journal mode**: Prevents corruption from concurrent access, provides atomic commits
- **Foreign keys enabled**: `PRAGMA foreign_keys = ON` enforces referential integrity between spans/files/snapshots
- **PRAGMA optimize on close**: the Rust `Database` `Drop` impl runs `PRAGMA optimize` to maintain query planner statistics (the GUI has no database connection)
- **Unique constraints**: File paths (per subvolume series) and snapshot paths have unique indexes preventing duplicates

### Input Validation

- **Snapshot names**: Validated with regex `^(.+)\.(\d{8}T\d{4,6})$` — rejects malformed directories
- **TOML configuration**: Deserialized via `serde` with strongly-typed structs — invalid config fails at parse time
- **FTS5 queries**: `Database::search` wraps a bare search term in `"` delimiters so punctuation is literal; a query containing `*`, `:` or `"` is passed through as FTS5 syntax. Either way it is a bound parameter, so a malformed query is an FTS5 error, never SQL
- **File paths**: All path operations use `std::path::PathBuf` (Rust) or `QString` (C++) — no raw C string manipulation
- **Restore sources and destinations**: Both ends are checked against policy before anything is read or created, on the fully resolved path so a symlinked ancestor cannot smuggle either past the check — destinations against `[restore] allowed_roots` plus an unoverridable denylist, sources against the configured target mounts
- **Backup write targets**: `mount::verify_write_targets()` asserts every target btrbk will be told to write to is a real mount point carrying the expected filesystem UUID, before btrbk is invoked. Writing to a bare mount point falls through to the underlying filesystem — normally the NVMe root — and fills it (`bd DAS-Backup-Manager-9on`)

### Efficiency

- **Span-based deduplication**: A file unchanged across 100 snapshots = 1 file row + 1 span row (not 100 rows)
- **Incremental indexing**: `btrdasd walk` skips already-indexed snapshots (checked by source, name and timestamp)
- **Performance indexes**: 9 targeted indexes for common query patterns (see Database Architecture)
- **Bundled SQLite**: Compiled from source with FTS5 enabled — no dependency on system SQLite version

### Stability

- **Soft-fail indexing**: In `backup-run.sh`, indexing errors are logged but never abort the backup. The backup pipeline always completes regardless of indexer state.
- **Error propagation**: Rust `?` operator propagates errors cleanly up the call chain with descriptive error types
- **Graceful degradation**: The GUI has no database connection of its own. If `btrdasd-helper` cannot be reached, `DBusClient` reports it once and the GUI still launches with an empty state.

### Privacy

- **Metadata only**: The database stores file paths, names, sizes, and timestamps — never file contents. No user data is read or stored beyond filesystem metadata.
- **No email credential at all** reports are submitted unauthenticated over loopback to a local mail relay, which holds the upstream key under `/etc` and authenticates by envelope sender. Neither sender reads, stores, or transmits a password. This also closed a real exposure — both paths previously placed the SMTP password on a child process's command line, readable in `/proc/<pid>/cmdline` by any local process for the duration of the send.
- **No telemetry**: No analytics or usage tracking of any kind. The only outbound network activity is the backup report, and only as far as `127.0.0.1:25`; forwarding it off-host is the relay's job, and its provider sees report contents (drive serials, capacities, SMART status, snapshot paths).

### Database Encryption Assessment

The backup index database stores file paths (e.g., `/home/user/Documents/tax-return-2025.pdf`), names, sizes, and timestamps. While no file contents are stored, file paths can reveal personal information about what files exist on a system.

**Current protections**:

- Filesystem permissions: root-owned, mode 0644
- Database lives at `/var/lib/das-backup/backup-index.db` — local filesystem only
- Not network-exposed in any configuration

**For high-sensitivity deployments**, SQLCipher provides full-database AES-256-CBC encryption:

```toml
# In indexer/Cargo.toml, replace:
rusqlite = { version = "0.40", features = ["bundled"] }
# With:
rusqlite = { version = "0.40", features = ["bundled-sqlcipher"] }
```

This requires a passphrase on every database open (the indexer and `btrdasd-helper`), adds approximately 30% query overhead, and increases the binary size.

**Recommendation**: Not enabled by default. Most backup systems (btrbk, rsnapshot, restic, borgbackup) do not encrypt their metadata indexes. The database is local-only and root's alone: `Database::open` creates it, and narrows an older one and its `-wal`/`-shm`, to mode `0600` (bd `DAS-Backup-Manager-pxl`; it used to be `0644`, readable by every local user). Every reader runs as root — the backup, the D-Bus helper, the CLI's index commands. For users with high-sensitivity requirements (e.g., shared systems, compliance mandates), the SQLCipher path is documented and straightforward to enable.

## Module Reference

### Rust Indexer (`indexer/src/`)

| Module | File | Lines | Purpose |
| --- | --- | --- | --- |
| `adopt` | `src/adopt.rs` | ~3940 | Subvolume sync: lists each verified source volume (its top level included), adopts new subvolumes, retires and revives entries, replaces `config.toml` and `btrbk.conf` together (`btrdasd subvol sync`) |
| `backup` | `src/backup.rs` | ~11720 | `run_backup_job` (the one backup job for CLI and GUI), btrbk snapshot/send orchestration with volume deduplication, boot archival |
| `btrbk_conf` | `src/btrbk_conf.rs` | ~2150 | `btrbk.conf` renderer (shared by setup, `subvol` commands and sync); retired entries are not rendered |
| `caldate` | `src/caldate.rs` | ~450 | `YYYY-MM-DD` calendar-date arithmetic for adoption and retirement dates; local date and time for schedules (the zone read again on every call) |
| `config` | `src/config.rs` | ~4780 | TOML config types, DAS/source/target models |
| `coverage` | `src/coverage.rs` | ~2950 | Subvolume coverage run over run: the pairs a config schedules, compared with the record of the last backup run inside every sync; why each dropped pair is no longer backed up, the `SUBVOLUME COVERAGE` section, `btrdasd subvol coverage accept/list`, and the helper's `CoverageList` / `CoverageAccept` (`list_json`, `accept_pair`: one pair, named whole) |
| `db` | `src/db.rs` | ~4150 | Database connection, schema, CRUD, FTS5 search, stats, pagination |
| `doctor` | `src/doctor.rs` | ~1550 | Subvolume drift detector (`btrdasd doctor --check-drift`) — compares configured subvolumes against what's actually on disk, checks that every target holds a recent snapshot of every declared pair (`delivery_check`), checks that `btrfs scrub start --help` still lists `-c`/`-n` (`scrub_tool_check`), and presents the recorded recovery-OS reading as a drift item (judged by `recovery_os::judge_records`, which calls `assess`; reads no drive) |
| `expire` | `src/expire.rs` | ~2430 | Expiry of retired subvolumes' backups per target and location, with its safety refusals (`btrdasd subvol expire`) |
| `static_send` | `src/static_send.rs` | ~2300 | Static subvolumes: planner (identity rule, incremental parent, series) and executor behind the `CommandRunner` seam, with its two deletes (`btrdasd backup static`) |
| `fsutil` | `src/fsutil.rs` | ~1260 | Atomic file replacement and the `CommandRunner` seam for host commands |
| `forget` | `src/forget.rs` | ~800 | Snapshot selection for `forget` / `purge` with a live-series guard, deletion of every copy on the targets (and, for `purge`, the source), and the index records of the copies that remain |
| `health` | `src/health.rs` | ~2250 | Drive health (SMART), mountpoint checks, serial→device resolution, scrub health, recovery OS lines |
| `holders` | `src/holders.rs` | ~1250 | Who holds a target's filesystem (bd su1b.12): its mounts by member device from mountinfo, each mount's origin (udisks, a `.mount` unit, a hand mount), every process using one (fds by `mnt_id` with their open modes, mappings, cwd, root), and the operator's stop policy: writers never signalled (refused), readers SIGTERM then SIGKILL only for a job that writes under the target (`Job::stops_readers`; any other job refuses, naming them), start time re-read before each signal, a pidfd-based signaller that refuses in test builds |
| `indexer` | `src/indexer.rs` | ~610 | Snapshot discovery, span logic, walk orchestration |
| `maintenance` | `src/maintenance.rs` | ~1500 | The DAS maintenance lock: `MaintenanceHeld`, the proof every target mount requires; holder records; the wait of `walk`, `restore` and the GUI's index and restore jobs (`--no-wait`, cancel) |
| `mount` | `src/mount.rs` | ~6000 | Source and target mounting by `mount_uuid` or serial, RAII `MountGuard`, unmount retry, `verify_write_targets()` (with the RAID-1 kernel-view check), the read-only mount of a mirror's own ESP by `esp_partuuid` (`read_recovery_esp`), and the host side of the RAID-1 guard (`SystemMembers`, `mount_guarded_target`) |
| `raid_guard` | `src/raid_guard.rs` | ~2000 | The guarded mount of a multi-device (RAID-1) target (bd su1b.10): members by filesystem UUID and drive serial (a partition on an unconfigured or unreadable serial refuses the target, bd su1b.27), scanned by path, mounted without `degraded`, a bounded wait for a late member, degraded only on a drive truly absent, the degraded-period record (primary under `/var/lib/das-backup/raid`, witness on the filesystem), the split-brain refusal, the scrub owed after a rejoin and its clearing, the kernel's devinfo view, cross-checked against `devices/` (one entry per opened bdev; bd su1b.12) |
| `progress` | `src/progress.rs` | ~770 | Progress reporting trait and `OrderedProgress`, the per-job ordered event queue (the D-Bus signal sink itself is in `btrdasd-helper`) |
| `reconcile` | `src/reconcile.rs` | ~1140 | Drops index rows for snapshots no longer on disk (`btrdasd reconcile`), mountpoint-gated; a row named by a source path goes only when the source and every configured target are verified and hold no copy, and is renamed when a target has one (of several, the copy whose target keeps it longest) |
| `recovery_os` | `src/recovery_os.rs` | ~7550 | Read-only inspection of the independent OS on each mirror target, its staleness verdict against the host, the `RECOVERY OS` report section and the record `btrdasd health` and `scripts/recovery-os-vm.sh` read, each drive's naming the filesystem it was read from and whether its QEMU guest agent runs at boot, and its systemd version (schema 4; `--unattended` sessions need it) (`btrdasd recovery-os`) |
| `recovery_os::boot::tmpfiles` | `src/recovery_os/boot/tmpfiles.rs` | ~960 | What the recovery OS's own `tmpfiles.d` makes under `/run` at boot (a file with its content, or a directory), declared only when one plain line names it, with at most one `w+` line appending to that file, and nothing else could change it; the boot reading reads such a path as that instead of unknown. Read within a step budget of its own |
| `recovery_os::boot` | `src/recovery_os/boot.rs` | ~15800 | Whether booting a recovery OS would run btrbk, and when: the units its boot starts, what they run (shell scripts included), its cron, and the btrbk config each would use, down to one verdict (`will`, `may`, `no`) |
| `recovery_os::hold_disk` | `src/recovery_os/hold_disk.rs` | ~760 | `btrdasd recovery-os hold-disk`: the `O_EXCL` claim on a whole recovery disk that keeps the host from mounting it while `scripts/recovery-os-vm.sh` has lent it to that drive's `recovery-os-updater-<label>` VM; held until SIGTERM/SIGINT/SIGHUP |
| `recovery_os::panel` | `src/recovery_os/panel.rs` | ~2190 | The drive panel's rules and `RecoveryOsStatus` document: per drive the record, history, schedule (`pending`, `fired`, `running`, `missed`) and session, each with its own `history_error`/`schedule_error`/`session_error` key when its read failed; `orphans` (schedule timers of labels no longer in the configuration, through `PanelReads::schedule_bases`, with `orphans_error` when the units cannot be listed; clearable by label through `RecoveryOsScheduleSet` time 0, bd `epmw`); re-exports `recovery_os::schedule` |
| `recovery_os::schedule` | `src/recovery_os/schedule.rs` | ~1140 | The panel's schedules: the generated `das-recovery-os-update-<label\|both>.{service,timer}` pair, the validation of a schedule and what became of one |
| `recovery_os::esp` | `src/recovery_os/esp.rs` | ~300 | The files a recovery drive's `loader/entries/*.conf` name that its ESP, mounted read-only by `mount::read_recovery_esp`, does not hold: `BOOT PROBLEM` rows |
| `recovery_os::lines` | `src/recovery_os/lines.rs` | ~230 | The parser of the script's `PROGRESS`/`OUTPUT`/`RESULT`/`DRIVE` lines |
| `recovery_os::session` | `src/recovery_os/session.rs` | ~1290 | `recovery-os-vm.sh session` as a helper job: built environment, lines to the job's signals, one SIGINT to the script's process group on cancel |
| `report` | `src/report.rs` | ~1640 | Backup report formatting, and the `Mailer` seam every report send (backup, scrub, doctor) goes through; `MAILX` runs `mailx`, and refuses in a test build |
| `restore` | `src/restore.rs` | ~1980 | File and snapshot restore via btrfs send/receive, gated by `[restore] allowed_roots` and an unoverridable denylist |
| `run_steps` | `src/run_steps.rs` | ~600 | The steps `backup-run.sh` does around btrbk, as pure functions the CLI/GUI run calls through `StepEnv`: USB link check over a sysfs root, `throughput.jsonl` and `growth.log` lines, the retired-subvolume expiry step |
| `scanner` | `src/scanner.rs` | ~135 | walkdir-based filesystem traversal |
| `schedule` | `src/schedule.rs` | ~430 | systemd timer management (show/set/enable/disable) |
| `scrub` | `src/scrub.rs` | ~3570 | Scheduled BTRFS scrub engine — locking, target resolution, pass tracking, exit-code split |
| `subvol` | `src/subvol.rs` | ~215 | Subvolume CRUD operations |
| `unit_links` | `src/unit_links.rs` | — | The systemd units kept in `<config dir>-units` and linked into systemd's directory: every writer, enabler, disabler and remover of the `das-*` units goes through it (bd `DAS-Backup-Manager-5237.7`) |
| `main` | `src/main.rs` | ~5020 | CLI entry point with clap subcommands |
| `setup/mod` | `src/setup/mod.rs` | — | Setup subcommand routing and root check |
| `setup/config` | `src/setup/config.rs` | — | Re-export of the library's `config` types |
| `setup/env_export` | `src/setup/env_export.rs` | — | `btrdasd config dump-env`: config as shell `DAS_*` variables for the scripts |
| `setup/detect` | `src/setup/detect.rs` | — | System detection (devices, init, packages) |
| `setup/templates` | `src/setup/templates.rs` | — | Render systemd units, cron, the udisks-ignore udev rule; embed the scripts (btrbk.conf comes from `btrbk_conf`) |
| `setup/installer` | `src/setup/installer.rs` | — | Install/uninstall/upgrade/check with manifest |
| `setup/retired_units` | `src/setup/retired_units.rs` | — | `setup --upgrade`'s one-time removal of the backup units older versions' `cmake --install` left under `/usr` (bd 7rf), recognised against `src/setup/retired_units/` — every byte but the install prefix in a service's `ExecStart=` — and kept when a link is above it or it was replaced while checked |
| `setup/wizard` | `src/setup/wizard.rs` | — | 9-step interactive dialoguer wizard |
| `btrdasd-helper` | `src/bin/btrdasd-helper.rs` | ~4820 | D-Bus daemon (feature `dbus`): 29 methods, 3 signals, polkit checks, job ownership |

### KDE Plasma GUI (`gui/src/`)

23 C++ components (one per `gui/src/*.cpp` apart from `main.cpp`) implementing full backup management (the previous read-only `Database`
QSqlDatabase wrapper was removed when the GUI's models were rewired to go through
`DBusClient`/`btrdasd-helper` exclusively — see `dbusclient.h/cpp` below):

| Component | Files | Purpose |
| --- | --- | --- |
| MainWindow | `mainwindow.h/cpp` | KXmlGuiWindow with sidebar + QStackedWidget, rich status bar, keyboard shortcuts |
| Sidebar | `sidebar.h/cpp` | QTreeWidget navigation (Browse, Backup, Config, Health, Recovery drives sections) |
| DBusClient | `dbusclient.h/cpp` | QDBusInterface wrapper; async method calls, JobProgress/JobLog/JobFinished signals |
| ProgressPanel | `progresspanel.h/cpp` | QDockWidget with progress bar, throughput, ETA, cancel, a Review Coverage button after a summary carrying the coverage warning, a recovery-OS session refused for its boot record shown as Not started with the Record remedy (not a red Failed), resizable raw log (native dock resize), smart auto-scroll |
| SnapshotModel | `snapshotmodel.h/cpp` | QAbstractItemModel tree (date groups → snapshots) |
| FileModel | `filemodel.h/cpp` | QAbstractTableModel with paginated loading (10k per page via D-Bus) |
| SearchModel | `searchmodel.h/cpp` | QAbstractTableModel for FTS5 search results |
| SnapshotBrowser | `snapshotbrowser.h/cpp` | Dolphin-style file browser; breadcrumb nav, detail/icon views, context menu, filter bar |
| BackupPanel | `backuppanel.h/cpp` | Mode selection, operation checkboxes, source/target selection, dry-run support |
| BackupSteps | `backupsteps.h/cpp` | The five operation ticks (snapshot, send, boot archive, index, email) as the `a{sv}` steps dictionary BackupRun carries |
| PanelConfig | `panelconfig.h/cpp` | Pure reader of the labels and `[boot] enabled` the Backup panel needs from config.toml (trailing comments tolerated); unit-tested in `gui-smoketest` |
| BackupHistoryView | `backuphistory.h/cpp` | QTableView of backup runs; auto-refresh on JobFinished |
| HealthDashboard | `healthdashboard.h/cpp` | Tabbed widget: Drives (D-Bus), Growth (chart with 30 days / 90 days / 1 year / All, wheel zoom, drag pan, Reset; retired targets behind "Show retired targets"; a table whose every row has its free space and full-by date), Status (timers/mounts); refreshes after a backup job this GUI started |
| GrowthMath | `growthmath.h/cpp` | Pure arithmetic of the Growth tab (QtCore/QtGui, no widgets): each row's full-by projection from the 14 days up to it, free space, retired series, colours, preset ranges, zoom, pan, value-axis ticks; unit-tested in `gui-growthmath` |
| RecoveryStatus | `recoverystatus.h/cpp` | Pure model (QtCore only) of `RecoveryOsStatus`'s document and the Recovery drives panel's enablement rules (`deriveActions`, `derivePairActions`); unit-tested in `gui-smoketest` against `gui/tests/fixtures/recovery-status.json`, which a `panel.rs` test writes and compares byte for byte |
| RecoveryPanel | `recoverypanel.h/cpp` | Recovery drives: one card per drive, a selector (one drive or both), attended/unattended, sequential/parallel, Now or a time; Upgrade / Record (re-reads the selected drive's OS and writes its boot record through `RecoveryOsRecord`, the CLI's `recovery-os record`; one drive at a time, and offered only while that record is missing, older than 8 days, dated in the future or made before the drive's last session ended — otherwise disabled with the reason, as it is when the record is current or while any session holds a drive; also the remedy the panel names when a session is refused for its record) / Schedule / Clear schedule / Open console (TigerVNC's vncviewer on the helper's console socket) / End session, every button bound to `{enabled, why}` |
| ConfigDialog | `configdialog.h/cpp` | KPageDialog TOML editor with reload/diff/save toolbar |
| CoverageDialog | `coveragedialog.h/cpp` | The subvolume/target pairs no longer backed up (`CoverageList`), each with the rule that dropped it, and Accept for one selected pair (`CoverageAccept`); the list is read again after each accept. Opened from Tools → Subvolume Coverage… and the progress panel's Review Coverage button; its rows and button rules unit-tested in `gui-smoketest` |
| SnapshotTimeline | `snapshottimeline.h/cpp` | Custom QPainter widget for visual snapshot navigation |
| IndexRunner | `indexrunner.h/cpp` | D-Bus IndexWalk trigger (was QProcess, now D-Bus) |
| SnapshotWatcher | `snapshotwatcher.h/cpp` | QFileSystemWatcher with 30s debounce |
| RestoreAction | `restoreaction.h/cpp` | KIO::copy with file dialog destination |
| SettingsDialog | `settingsdialog.h/cpp` | KConfigDialog for paths and preferences |
| StatusText | `statustext.h/cpp` | The main window's status line, assembled from one 60 s tick's stats, schedule and health replies and the refreshes that failed; a reading that did not come is said to be unknown or left out, never shown as 0 or as the previous tick's (bd `DAS-Backup-Manager-amsg`). Also the dashboard's `Last Backup` line from `last_backup_age_secs` |

### Tests

No test counts are kept here; `cargo test --features dbus -- --list` and the `gui-smoketest` ctest case list them.

| Suite | Framework |
| --- | --- |
| Rust unit tests | `#[cfg(test)]` modules in lib crate (`indexer/src/lib.rs`'s `pub mod`s, listed by `grep '^pub mod ' indexer/src/lib.rs`) |
| Rust CLI + setup tests | `#[cfg(test)]` modules in `main.rs` and `setup/` (`btrdasd` binary, not part of the lib crate) |
| D-Bus helper tests | `#[cfg(test)]` module in `src/bin/btrdasd-helper.rs` (built only with `--features dbus`) |
| Rust integration tests | `indexer/tests/integration_test.rs`, `subvol_cli.rs`, `recovery_os_cli.rs`, `record_run_contract.rs`, `derive_recovery_cli.rs`, `docs_refresh_cli.rs`, `purge_cli.rs`, `test_builds_never_mail.rs`, `setup_requires_root.rs` |
| Rust loopback tests (`#[ignore]`d, root-gated; CI's `loopback` job runs them on every push) | `indexer/tests/scrub_loopback.rs`, `subvol_sync_loopback.rs`, `boot_archive_loopback.rs` — real loop-device BTRFS, not run by plain `cargo test`; run as root by `.github/scripts/run-root-loopback-suites.sh`, which the `loopback` job of `.github/workflows/ci.yml` calls on every push, and by hand with `--ignored` |
| C++ GUI smoke tests | `gui/tests/smoketest.cpp` (QTest, `QT_QPA_PLATFORM=offscreen`, built with `BUILD_TESTING`): formatting, D-Bus error mapping, panels constructing without a helper, the Backup panel's button rules, the recovery status document's parser and enablement rules against the checked-in fixture. The click-simulation suites were removed 2026-03-01 |
