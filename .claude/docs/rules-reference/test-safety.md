<!-- markdownlint-disable-file MD025 MD029 -- verbatim excerpts moved from .claude/rules/; reformatting would break the lossless-move proof -->
# Test Safety — Reference

Binding rules: `.claude/rules/test-safety.md`. Tracker: bd `DAS-Backup-Manager-29sv`.
The maintainer's host timeline of the incident is local-only (`.claude/docs/local/test-safety.md`, gitignored).

## The incident, in mechanism

A trimmed copy of the recovery-os-vm suite wrote a PATH stub `mkdir` as `#!/bin/sh` + `mkdir -p "$@"`, with the
stub directory first on `PATH`. The stub found itself: every copy started another. Roughly 99,000 processes
exhausted RAM and swap, and the OOM policy killed the whole cgroup holding the session.

### Why each defence failed

1. **The stub called its own name.** A PATH stub is a program named like the real one; any call to that name
   inside it resolves to itself. A pass-through stub must name the real binary by absolute path — or, better,
   not exist: the proof script's `mkdir -p "$top"` was safe to run for real.
2. **Nothing bounded a suite.** `RLIMIT_NPROC` was effectively unlimited; no `timeout`, no cgroup task cap.
3. **A terminal multiplexer protects nothing from a cgroup kill.** The OOM policy kills a whole cgroup; every
   pane and the runaway shared one scope.
4. **The re-run.** A suite that stops at the same line twice is a finding, not a flake. Look at the process
   tree (`pstree -ap <pid>`) before running it again.
5. **The cleanup nearly made it worse.** An unbracketed `pkill -f 'pbin/mkdir'` matched the shell running it.
   Kill by exact name (`pkill -x mkdir`) or with a bracketed pattern (`'[p]bin/mkdir'`).

## What now prevents it

| Layer | Where | Proof |
| --- | --- | --- |
| Stub removed; the proof run under `timeout 30` | `tests/test_recovery_os_vm.sh` | full suite passes |
| Every suite capped at the user's tasks + 1024 (`RLIMIT_NPROC`), sourced before anything else runs | `tests/lib/bound.sh`, sourced by all `tests/test_*.sh` | — |
| The cap is present and holds | `tests/test_suite_bounds.sh`, ctest `shell-suite-bounds` | uncapped, the depth-limited stub reaches 300; capped at +50 it stops short. Seen red with the `ulimit` neutered, and with one suite's source line removed |

`RLIMIT_NPROC` counts every task (thread) of the real user, so the cap is measured at start, not fixed. Root is
exempt; a suite run as root says so and runs uncapped. A new or changed suite run by hand is also wrapped in
`systemd-run --user --scope -p TasksMax=<n>`, which bounds the cgroup and keeps the OOM policy's target narrow.

# Test Safety — This Repository's Task Cap

<!-- full original lines moved from the rule file, 2026-11-01 -->
The general rules (no self-calling stubs, bounded suites, no blind re-runs, killing a runaway) are
global for the maintainer's sessions. The incident started here: a PATH stub named like a command it called
forked until the host ran out of memory; its write-up is `.claude/docs/rules-reference/test-safety.md`
(NOT auto-loaded). bd `DAS-Backup-Manager-29sv`.
Installation specifics: `.claude/rules/local-installation.md` (gitignored, this machine only).

## Here

<!-- full original lines moved from the rule file, 2026-11-01 -->
4. **No test reaches a real mailer** (bd `DAS-Backup-Manager-1x76`: a mutant once mailed through the
   live relay). Rust: a report send takes a `report::Mailer`; tests pass a recording one with a fixed
   `context()`, and `report::MAILX` refuses in every test build — feature `test-overrides`, which the
   crate's dev-dependency on itself gives every target `cargo test` builds; never remove it there.
   `tests/test_builds_never_mail.rs` and the unit tests named `*never_spawns_mailx` prove the refusal;
   `tests/test_report_mail.sh` proves a built `btrdasd` mails, and that both shipped binaries carry the
   live send and not the refusal — texts it reads from the source, never copies (a stale copy passes
   silently). A test never sends through `MAILX` to check what it is (`dyn Any` downcast instead), and a
   test config that reaches a mailer names an unreachable relay (`127.0.0.1:1`), never port 25.
   Shell: a suite that runs a real send stubs `mailx` on an `env -i` `PATH`
   (`test_backup_exit_semantics.sh`, `test_report_mail.sh`); a suite that extracts functions stubs
   `send_report` itself or never defines it.

## A stand-in recovery drive

Proves a `recovery-os-vm.sh` change on a real systemd-boot recovery OS without touching a recovery drive
(bd `fgeq`). The driver itself builds the OS, so the stand-in matches the drives by construction. About 6 minutes a build.

1. **Image.** `truncate -s 60G` a sparse file under `/var/lib/libvirt/images/`. Never format it on the host: attach it
   to a shut-off test VM's live domain (`virsh attach-disk ... --serial STANDIN-A --live`) and run
   `tests/lib/make-recovery-standin.sh STANDIN-A <config> <index>` as root in there. An index: `btrdasd walk` over an
   empty directory with `--db`. Shut the VM down before the host attaches the file.
2. **Configuration.** A `config.toml` of its own whose only `role = "mirror"` targets are stand-ins, with the image's
   filesystem UUID as `mount_uuid`, every state path beside the image, and mail off. One source must hold both `@` and
   `@/var/lib/das-backup` (`after_index = true`): `btrdasd config dump-env` must print `DAS_RECOVERY_SUBDIR`,
   `DAS_RECOVERY_ROOT_SERIES` and `DAS_RECOVERY_STATE_SERIES`. The root backup must hold this file and the state backup
   an index, or the first boot reports the state sync failed. `DAS_RECOVERY_OS_STATE` names a boot record with an entry
   per stand-in: copy a recorded one and set its label and `mount_uuid`.
3. **Run.** `losetup -fP --show` the image, then `recovery-os-vm.sh define` and `provision <full label>` with
   `DAS_CONFIG`, `DAS_RECOVERY_OS_STATE` and `DAS_RECOVERY_VM_TEST_LOOP=<loop>` set. A provision holds the real
   maintenance lock: not near a backup's time. A timezone in `[recovery_os]` that is not the host's makes the zone provable.
4. **A second drive.** Copy the image while no loop holds it, then in the VM give the copy new ids
   (`sfdisk --disk-id`, `--part-uuid`; `btrfstune -u`), add its target, and provision it too: the installed OS names its
   own UUIDs. Two-drive runs take `DAS_RECOVERY_VM_TEST_LOOPS="<label>=<loop> <label>=<loop>"`.
5. **Clean up.** `virsh undefine --nvram` the stand-ins' domains by exact name, `losetup -d`, delete the image directory
   and the stand-ins' `das-provision-*` files.
