---
paths:
  - "indexer/src/maintenance.rs"
  - "indexer/src/holders.rs"
  - "indexer/src/mount.rs"
  - "indexer/src/raid_guard.rs"
  - "indexer/src/scrub.rs"
  - "indexer/src/backup.rs"
  - "indexer/src/reconcile.rs"
  - "indexer/src/doctor.rs"
  - "indexer/src/config.rs"
  - "indexer/src/main.rs"
  - "indexer/src/btrbk_conf.rs"
  - "indexer/src/subvol.rs"
  - "indexer/src/restore.rs"
  - "indexer/src/recovery_os.rs"
  - "indexer/src/recovery_os/**"
  - "indexer/src/setup/**"
  - "indexer/src/bin/btrdasd-helper.rs"
  - "indexer/tests/scrub_loopback.rs"
  - "indexer/tests/subvol_cli.rs"
  - "scripts/backup-run.sh"
  - "scripts/backup-verify.sh"
  - "scripts/recovery-os-vm.sh"
  - "tests/test_backup_claim.sh"
  - "tests/test_backup_exit_semantics.sh"
  - "tests/test_maintenance_lock.sh"
  - "tests/test_recovery_os_vm.sh"
---

# Backup System Rules — Maintenance Interlock (Locks, Claim, Stop Policy)

Detail per section: `.claude/docs/rules-reference/backup.md` §Maintenance Interlock (NOT auto-loaded) — **read that section before changing anything this file governs.** Split out of `backup.md` 2026-12-25; loads only when a matching file is touched. The overlap rule and the lock order stay in `backup.md` §Maintenance Interlock.

1. **Singleton lock**, non-blocking: `/run/das-{backup,scrub,reconcile,doctor}.lock`. Held ⇒ skip; a
   backup lock that cannot be opened or taken is "could not start", exit 1 (bd `ismb`).
   - Every holder of `/run/das-backup.lock` writes `<who> pid <pid>` into it and empties it (never removes it) before release: `backup-run.sh`, `btrdasd backup …`, `btrdasd recovery-os record`, `recovery-os-vm.sh define` (bd `o1re`), `btrdasd setup …`, `config edit` (`subvol add`/`remove`, `schedule set`, a hand-run `subvol sync`/`expire`, the helper's edits) (`backup::SingletonHeld`, bd `al9`).
   - `backup-run.sh` hands its hold to the `subvol sync` and `subvol expire` it runs (`DAS_BACKUP_LOCK_FD=9`, those two calls only); the child proves it (`SingletonHeld::delegated_at`) or fails, never takes the lock, never touches the record (bd `5237.9`).
   - Open the singleton `<>`, never `>` (a run that does not get the lock must not empty the holder's record).
   - `backup-run.sh` finds it held by setup or a config edit → waits, `SINGLETON_WAIT_SECS` (900 s), saying whom; still held → skip, exit 0, a WARN that this backup did NOT run.
   - `/run/das-scrub.lock` carries its holder's record too (`btrdasd scrub run pid N`, or `btrdasd setup … pid N` while setup writes; bd `su1b.2`). A scrub pass finding it held by setup → waits `SETUP_WAIT_SECS` (900 s), saying whom; still held → skip, exit 0, a WARN that this pass did NOT run. Held by anything else → skip, naming the holder. `scrub cancel` refuses setup's hold, cancelling nothing.
   - Held by a backup → skip, exit 0, naming it. No record, no pid, or the pid gone → skip, exit 0, with the same WARN; never a silent skip.
2. **Maintenance lock**: `/run/das-maintenance.lock`, shared by all sides; one holder at a time, and only its
   holder mounts or unmounts. Backup and scrub **wait** for it, never skipped; `reconcile` and `doctor` defer.
3. **The claim** (bd `su1b.2`, operator 2026-11-22): `/run/das-maintenance-claim.lock`, 0600. Only backups
   claim — `backup-run.sh` (dry runs too), `btrdasd backup run|snapshot|send`, the helper's `BackupRun`
   (`backup::acquire_claiming_locks_at`); never `walk`, `restore`, index jobs or `backup boot-archive`.
   - A backup holds it shared (`flock -s`, `backup-run.sh` fd 7, `7<&-` on every child meanwhile) from after
     its singleton until it holds maintenance, then lets it go; a cancelled GUI wait lets it go too.
   - The scrub only probes it (`LOCK_EX|LOCK_NB`, never waits): before it first takes maintenance, right after,
     before each mount, at each 5 s poll. Claimed → stop the child (`stop_child`, SIGTERM, reaped), confirm
     the kernel stopped (`live_scrub_state` = `NotRunning`, else leave the mount and do not resume that
     filesystem), unmount its own mount, write `yielded`, only then release maintenance; wait (singleton held,
     signals answered), retake, re-read `config.toml`, `btrfs scrub resume` the same filesystem.
   - A claim nobody answers in `YIELD_ANSWER_SECS` (180 s): one WARN naming the holder, the backup keeps
     waiting, exit status unchanged (`Scrub yield` report row). A probe that cannot look costs one pause.
   - A pass that yielded and dies before resuming reads `interrupted` (health FAIL, operator Q3).
4. **Pause by hand** (bd `su1b.15`): `btrdasd scrub pause` writes `/run/das-scrub-pause` (0600) only while a pass holds `/run/das-scrub.lock`, then takes the claim shared.
   - A pass that sees the request in its yield wait → files the cut filesystem `paused`, ends exit 0, its locks released; never a SIGTERM to the pass, never `systemctl stop`.
   - The request alone makes a pass yield at checkpoints 3 and 4; the waits for the maintenance lock never wait on it.
   - A pass that starts while the request exists → runs nothing, removes nothing, exits 0; one that ran to its end without meeting it removes it.
   - `pause` waits at most 240 s (`PAUSE_ANSWER_SECS`), kills nothing; not ended → exit 1, request left.
   - `btrdasd scrub resume` → refuses while the singleton is held; else removes the request and `systemctl start --no-block das-scrub.service`.
   - The pass it starts → leaves out each filesystem the paused pass scrubbed to the end (state file `paused_pass`, bd `su1b.24`), only within 7 days of the pause; anything doubtful scrubs: a result with engine errors, a RAID-1 record owing a scrub or unreadable (bd `su1b.25`).
   - `paused` is not in progress and not a failure: health WARN (FAIL only past `fail_age_days`), status `PAUSED`.

- **Every target mount needs it** — `mount::ensure_targets_mounted` takes a `MaintenanceHeld` (bd `frb`);
  `walk`/`restore` (CLI, GUI) wait, `--no-wait` exits 75; a holder that runs them hands its hold down
  (`DAS_MAINTENANCE_LOCK_FD`) or they fail.
- **A target left mounted by an earlier job is taken down by the next** (bd `jgm`, operator 2026-11-09):
  shown to be the target (UUID, else serial), it is unmounted — 5 tries; still busy → its holders cleared by
  the stop policy below and the plain tries again; then one `umount -f` — and mounted afresh; only if that
  fails too, or a writer holds it, does the job refuse (`backup-run.sh`: exit 3, ABORTED). A foreign
  filesystem at the path refuses, never unmounted. Never `umount -l`. A handed-down hold uses it as found.
- **The stop policy** (bd `su1b.12`, operator 2026-11-23; `holders::clear_holders`, script `btrdasd backup clear-target`):
  a process holding a file there open for writing (fdinfo `O_WRONLY`/`O_RDWR`, a shared writable map, a use
  that cannot be read) → never signalled, the target refused, the holders named; PID 1, a kernel thread,
  the job or an ancestor → refused; else SIGTERM, 10 s, SIGKILL, 5 s, the start time read again before each
  signal, every signal named in the job's log (the script's report row too; the scrub report's
  `PROCESSES STOPPED` rows, `ProgressCallback::on_stopped`, bd `su1b.32`). Never in a test build.
  btrfs maintenance on it (`exclusive_operation` not `none`, a running scrub, a `btrfs`/`btrbk` process) → a
  writer: refused. A cwd/root/exe counts by its mount id (statx), never its path. A dry run (`--report-only`,
  `ensure_targets_mounted_dry_run`) → says "would stop"/"would unmount", touches nothing; such a target is not mounted.
  Only a job that writes under the target stops readers (operator 2026-11-25; `raid_guard::Job::stops_readers`:
  backup, send, boot-archive, forget/purge, scrub, `backup-run.sh`); every other job (doctor, walk, index, reindex,
  reconcile, restore, browse, recovery-OS record, raid accept) → signals nothing, any holder refuses it, named.
- **Every path that meets another program's mount of a target or a recovery drive's partition uses that one stop policy**
  (bd `eg4j.19`, operator 2026-11-27), never a second copy and never a refusal alone:
  - A target with a `mount_uuid`, RAID-1 or a single drive → another program's mount of its filesystem is cleared before the job mounts it (`mount::clear_elsewhere_with`; `backup-run.sh` `clear_target`, `btrdasd backup clear-target`), never bound, never written through; a target with no `mount_uuid` keeps the bind fallback (bd `804`'s WARN).
  - Under a handed-down hold → nothing cleared and never bound: the target is NOT available (the parent owns the mounts).
  - The scrub of a single-drive target → clears first as a writing job (`mount::clear_filesystem_elsewhere`); refused → that filesystem is not scrubbed, named.
  - The scrub of a RAID-1 target → the same, before the guarded mount (`mount::mount_guarded_target_clearing`, bd `eg4j.20`); refused, or any such mount under a handed-down hold → not scrubbed, named, never mounted beside it.
  - A recovery-OS session or provision (`recovery-os-vm.sh`) → `btrdasd recovery-os clear-drive --label <label>` under the lock the run holds and before the disk holder claims the drive: every mount of any partition of the drive found by the target's configured serial, and of the disk itself, cleared as a writing job; OK → the re-read of the mount table must show none, else refuse; REFUSED (3) or CANNOT-RUN (2) → refuse naming why; a dry run → `--report-only`, never continues beside a mount; a provision dry run holds no lock and only lists. Each line and the result are in the history line's `host_mounts`.
  - A mount is a partition's → by its mountinfo device number (`major:minor` equal to the partition's `st_rdev`, a partition path that is no block device → CANNOT-RUN), never by the source text; a `fuse*` mount is never the drive's (any user can FUSE-mount a source named `/dev/sdX1`); a btrfs mount keeps the `mounts_of` source match.
  - Before each `umount` → the mount table is read again and the topmost mount at the mount point (the last there) must still carry the scanned mount id, device number, root and filesystem type (an id is given out again, bd `eg4j.22`), else refuse, naming what is there; a same-path mount over one of ours is stacked, a refusal; `umount --no-canonicalize <mount point>`.
