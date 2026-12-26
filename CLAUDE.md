# DAS-Backup-Manager

DAS backup manager: btrbk orchestration, SQLite FTS5 content indexing, KDE Plasma GUI.

## Project Rules

- **PUBLIC, GENERIC PROJECT** — no installation-specific values (serials, UUIDs, hostnames, paths, addresses) in tracked files; use placeholders (`SERIALnn`, `example.org`).
- **Rust** — Library (`buttered_dasd`) + CLI (`btrdasd`): Rust 2024 edition, rusqlite (bundled FTS5), clap, walkdir
- **C++20** — GUI (`btrdasd-gui`): Qt6, KF6 (minimums Qt 6.6, KF 6.0, CMake 3.25)
- **BTRFS** — backup targets on a DAS enclosure; RAID-1 primary, independent recovery drives

## Key Paths

- **Backup DB**: `/var/lib/das-backup/backup-index.db`
- **Config**: `/etc/das-backup/config.toml` (source of truth); `/etc/btrbk/btrbk.conf` is generated from it — never hand-edit
- **Email**: local relay `127.0.0.1:25`, unauthenticated; this project stores **no** mail credential — `.claude/rules/backup-email.md`
- **Growth log**: `/var/lib/das-backup/growth.log`

## Build

```bash
# Rust is built by CMake into build/cargo-target/ (see build.md)
cmake -B build -DCMAKE_BUILD_TYPE=Release
cmake --build build
# Rust tests (build output on fast scratch, not the project disk)
cd indexer && CARGO_TARGET_DIR=/tmp/das-backup-target cargo test --features dbus
```

## Detailed Rules

- `esp-safety.md` — **CRITICAL**: recovery-drive ESPs
- `build.md` — CMake, Qt6/KF6, C++20, Rust build conventions
- `backup.md` — btrbk, install interlock, nested subvolumes, DAS, targets, exit codes, supervisor, mount guard, lock order
- `backup-locks.md` — **[scoped: lock, mount, scrub, setup, recovery-OS code and scripts]** locks, claim, stop policy
- `backup-raid.md` — **[scoped: raid_guard, mount, scrub, doctor, helper, GUI raid dialog, backup-run.sh]** RAID-1 target guard
- `backup-static.md` — **[scoped: static_send.rs, config.rs, backup-run.sh]** `[[source.static]]` sends
- `backup-coverage.md` — **[scoped: coverage/adopt/subvol, backup-run.sh]** subvolume coverage check
- `backup-boot-archive.md` — **[scoped: backup-run.sh, backup.rs, forget.rs]** boot subvolume archival, pruner
- `backup-restore.md` — **[scoped: restore code, config.rs]** restore destination policy
- `backup-email.md` — **[scoped: backup-run.sh, report.rs, scrub.rs]** email reports
- `backup-cli-gui.md` — **[scoped: backup.rs, main.rs, helper, gui/]** CLI/GUI selection and truthful records
- `fail-silent.md` — which error suppressions are legitimate here
- `test-safety.md` — task cap, no self-calling stubs, no real mailer in tests
- `tracking.md` — where a new bd issue goes; orphan check
- `local-host-identifiers.md` — (gitignored) real serials/UUIDs behind the placeholders
- `local-installation.md` — (gitignored) this installation's targets, enclosure, ESPs, mail
