# DAS-Backup-Manager — Installation Guide

**Version**: 0.7.24.0

## Before You Begin

### Minimum Requirements

- Linux with BTRFS support (kernel 5.15+)
- DAS enclosure (any manufacturer, any interface -- USB, Thunderbolt, eSATA) in JBOD mode
- One or more BTRFS-formatted drives (any technology: HDD, SSD, NVMe)
- btrbk 0.32+, smartmontools
- Rust 1.99+ with Cargo (the scrub-record reader needs it) for building btrdasd

### Planning Your Backup

Before installing, work through the [Backup Planning Guide](OFFLINE-BACKUP-PLAN.md) to determine:

1. **What to back up** -- which BTRFS subvolumes contain irreplaceable data
2. **Retention depth** -- how many weekly/monthly snapshots to keep
3. **Target capacity** -- how much storage you need on your DAS drives
4. **Drive roles** -- which drives serve as primary backup, bootable recovery, or general storage

The planning worksheet in that guide helps you estimate capacity requirements before you buy hardware.

## Prerequisites

### Required

| Dependency | Version | Purpose |
| --- | --- | --- |
| Rust toolchain | **1.99+** | Edition 2024; `rust-version` in `Cargo.toml`, set by the `btrfs-scrub-verdict` crate |
| C compiler | gcc or clang | Required by `libsqlite3-sys` to build bundled SQLite |
| btrbk | 0.32+ | BTRFS snapshot creation and send/receive |
| btrfs-progs | system | BTRFS subvolume operations |
| smartmontools | system | Drive health and serial number detection |
| util-linux | system | Block device detection (`lsblk`), mount/umount |
| bash | 4.0+ | Runtime shell for backup scripts |

### Optional (for features)

| Dependency | Version | Purpose |
| --- | --- | --- |
| s-nail (mailx) | system | Email backup reports (when email reporting enabled) |
| rsync | system | Manual disaster-recovery restores (see [Disaster Recovery Guide](DISASTER-RECOVERY-GUIDE.md)) — not used by any automated backup path |
| mbuffer | system | Buffered btrbk stream transfers (improves throughput) |
| libvirt, QEMU with KVM, UEFI firmware (Arch, Fedora: `edk2-ovmf`; Debian: `ovmf`) | system (tested libvirt 12.8, QEMU 11.1.1) | The recovery-os-updater VMs, one per recovery drive — see [Recovery OS VM](#recovery-os-vm-optional) |
| virt-viewer | system | That VM's console |
| ImageMagick (`magick`) | 7 | `recovery-os-vm.sh screenshot` |
| jq | 1.6 or later | `recovery-os-vm.sh session` reads the recovery OS's boot record with it, and refuses without it; also the guest agent's answers, the egress rule's listing and the session history |
| iproute2 (`ip`) | system | `recovery-os-vm.sh session` routes the VM's subnet direct for the session (`ip rule … priority 5100`), and refuses to boot when it cannot |
| socat | system | `recovery-os-vm.sh console-socket`: a running session's console through a private one-time socket |
| qemu-guest-agent **in the recovery OS** | any | `recovery-os-vm.sh session --unattended`: installed in an attended session; the nightly read records it |
| systemd **in the recovery OS** | 256 or later | The VM session guard: older ones ignore it, and the session, finding no confirmation, shuts the recovery OS down (record `will`/`may`) or warns (`no`) |

### Optional (for GUI)

| Dependency | Version | Purpose |
| --- | --- | --- |
| Qt6 | 6.6+ (tested 6.11.2) | UI framework |
| Qt6 Charts | 6.6+ (tested 6.11.2) | Growth trendline chart (`qt6-charts` package) |
| KDE Frameworks 6 | 6.0+ (tested 6.30.0) | KXmlGuiWindow, KIO, KAboutData, Notifications, StatusNotifierItem |
| CMake | 3.25+ (tested 4.4.3) | Build system for GUI component |
| Extra CMake Modules (ECM) | ships with KF6 | KDE-specific CMake macros |

## Quick Start — Full Build (CLI + GUI + Helper)

The recommended installation method builds all components and runs the setup wizard:

```bash
# 1. Build everything (CLI, D-Bus helper, KDE GUI)
cmake -B build -DCMAKE_BUILD_TYPE=Release
cmake --build build

# 2. Install all components (binaries, scripts, the helper's unit, D-Bus, polkit, man page, icons).
#    The prefix is /usr unless the configure passed -DCMAKE_INSTALL_PREFIX;
#    `cmake --install build --prefix <dir>` relocates the whole install.
sudo cmake --install build

# 3. Run the interactive setup wizard
sudo btrdasd setup
```

This installs: `btrdasd` (CLI), `btrdasd-gui` (KDE GUI), `btrdasd-helper` (D-Bus daemon) and its systemd unit, backup scripts, D-Bus/polkit configs, shell completions, man page, and desktop entry. It installs no backup unit: the units that run the backups, the scrub and the drift check are written by `btrdasd setup` alone (see [Generated Files](#generated-files)).

The wizard auto-detects the init system, package manager, and installed dependencies
before it starts, then walks through the following on-screen steps (numbered `[1/9]`
through `[9/9]`; there is no ESP-mirroring step):

1. **Checking Dependencies** `[1/9]` — verifies btrbk, btrfs, smartctl, etc. against the
   auto-detected system info
2. **Backup Sources (BTRFS Subvolumes)** `[2/9]` — choose BTRFS subvolumes to back up
3. **Backup Targets** `[3/9]` — choose backup destination drives
4. **Retention Policy** `[4/9]` — weekly and monthly snapshot counts per target
5. **Backup Schedule** `[5/9]` — incremental and full backup times
6. **Email Notifications** `[6/9]` — optional; relay host/port and the
   from/to addresses (no credentials are requested or stored)
7. **Install Location** `[7/9]` — binary/script install prefix
8. **KDE Plasma GUI** `[8/9]` — GUI desktop entry install toggle
9. **Review Configuration** `[9/9]` — shows generated config, writes files

## Installer Modes

Every mode below that writes or removes installed files — a fresh install, `--modify`, `--upgrade`, `--uninstall`, `--uninstall-all` and `--force` — refuses while a backup, a scrub pass or another job holding the DAS maintenance lock runs. Before its first write it takes `/run/das-backup.lock`, then `/run/das-scrub.lock` (a scrub pass holds it for its whole life, also while it waits for the maintenance lock), then `/run/das-maintenance.lock`, without waiting; if any is held it writes and removes nothing, says on stderr which lock is held (and, for the maintenance lock, by whom) and exits **75** — run it again once that job has finished. Otherwise it holds all three until it is done and lets them go however it ends; a scrub the timer starts meanwhile finds `/run/das-scrub.lock` held, reads in it that setup holds it, and waits for it the same way, up to 15 minutes, before it skips that pass with a WARN that it did not run (exit 0, no state written); `btrdasd scrub cancel` refuses while setup holds it, as there is no pass to cancel; a backup the timer starts meanwhile finds `/run/das-backup.lock` held, reads in it that setup (or a configuration edit) holds it, and waits for it — up to 15 minutes, saying whom — instead of losing the day's run; only if the hold outlasts that does it skip, exit 0, with a WARN that this backup did not run. A lock held by a backup, or by a holder that recorded nothing, is a skip as before (the latter with the same WARN). The wizard's and the uninstall's questions come first: the locks are taken once they are answered, so a backup that started meanwhile can refuse the wizard — it then says what holds the lock and asks whether to wait and try again, keeping the answers. `--force` reads `config.toml` only once it holds them; `--modify` compares the file with what it read before the wizard opened, and if something else wrote it meanwhile (the GUI, a subvol sync) it writes nothing and exits **75**, so that change is not lost under the wizard's answers — run `--modify` again. `--check` changes nothing and takes no lock.

Every file setup writes is replaced whole: a new file, given its mode before it is renamed over the old one — scripts 0755, any other file the mode it had. A backup already reading a script keeps reading the old file to its end; a write that fails leaves the old file as it was and names it.

### Fresh Install (default)

```bash
sudo btrdasd setup
```

Runs the full 9-step wizard, generates all configuration files, and enables backup timers.

### Modify Existing Config

```bash
sudo btrdasd setup --modify
```

Re-opens the wizard with your current configuration pre-filled from `/etc/das-backup/config.toml`. Change any settings, then regenerate files. The source step lists the sources already configured and asks whether to add another (default: no); asked for one, it offers only the detected subvolumes no source lists yet. To change which subvolumes a configured source lists, use `btrdasd subvol add` and `btrdasd subvol remove`.

### Upgrade After Binary Update

```bash
sudo btrdasd setup --upgrade
```

Regenerates all files from the existing config without re-running the wizard, then restarts the D-Bus helper (`btrdasd-helper.service`) so it runs the binary just installed — it runs as root for as long as the system does, and nothing else restarts it. Use this after updating the binaries (`cmake --install` or a package).

- **Nothing is written while a backup runs.** The upgrade takes its three locks (above) before it edits `config.toml` (the version stamp and any migration; your comments and keys it does not know stay), and holds them through every file it writes and the helper restart. A backup holds `/run/das-backup.lock` from its start, also while it still waits for the maintenance lock. The scripts themselves are safe to replace (setup renames a whole new file over each, and they end with `main "$@"; exit $?`), but a run that has started would call the new sibling scripts, units and `btrdasd` for its later steps — so the upgrade waits for a moment when no backup, scrub pass or maintenance job holds any of them. Any held: exit **75**, nothing written.
- **The helper restart, under those locks.** No job in the helper is mounting a target the restart would kill — each holds the maintenance lock while it does. A backup asked of the GUI meanwhile finds `/run/das-backup.lock` held and is declined; a restore or index job waits for the maintenance lock — in the new helper, until the upgrade lets go. One that is already waiting in the **old** helper is cancelled when the restart stops it (the helper cancels every job as it stops) and ends without a `JobFinished` signal; the GUI watches the helper's bus name and, when it loses its owner, ends each job it was waiting on with "The job ended without a result: the D-Bus helper restarted while it ran" — check the backup history before running it again (bd `DAS-Backup-Manager-hoh`). The hold through the restart is bounded by the unit's own timeouts, read with `systemctl show`: twice `TimeoutStopUSec` (SIGTERM, then the SIGKILL wait), plus `TimeoutStartUSec`, plus 30 s, never less than 300 s; `infinity`, or a value that cannot be read, waits 30 minutes. A `try-restart` that has not returned by then is reported as failed and the locks let go.
- **The backup units older versions installed are removed.** Until bd `DAS-Backup-Manager-7rf`, `cmake --install` and the packages also installed `das-backup{,-full}.{service,timer}` under `<prefix>/lib/systemd/system`; systemd ran them whenever setup's own units in `/etc/systemd/system` were gone (after `setup --uninstall`, for one), and they skipped a run silently when no USB disk was attached and killed one after six hours. Before regenerating, the upgrade removes those four files from `/usr/lib/systemd/system` and `/usr/local/lib/systemd/system` — each only if its bytes are a version this project installed: a service's `ExecStart=` may name any install prefix, and nothing else may differ. Anything else at those paths is kept and named, for you to judge: an edited file, a link, a directory, a copy reached through a linked directory, a file replaced while it was being checked. A path it cannot read, or a file it cannot remove, ends the upgrade with an error, exit **1**, once everything else is done.
- **A unit that refuses a manual stop is restarted by signal.** A drop-in with `RefuseManualStop=yes` (this project ships none; a host may add one so other tools' restarts cannot kill a running job) makes systemd refuse the `try-restart`. When the refusal comes and the unit's `RefuseManualStop` reads `yes`, the upgrade — still under both locks, so no job is mounting — runs `systemctl kill --wait btrdasd-helper.service` (SIGTERM to the unit's processes, as a stop would send, with no stop job, waiting until they are gone), then `systemctl start btrdasd-helper.service`, and says so. Each call is bounded at 300 s. Any other refusal is not signalled (bd `DAS-Backup-Manager-sp78.15`).
- A restart that fails (by signal too) or does not return in time, or a unit state that cannot be read, ends the upgrade with an error, exit **1**.
- A helper that is not running is left alone (exit 0): D-Bus starts it from the new binary when it is next needed. On an init system other than systemd the upgrade cannot restart it: restart a running `btrdasd-helper` yourself; the upgrade exits **3**.

Exit status: **0** files upgraded and the helper restarted (or not running); **3** files upgraded, the helper is yours to restart (not systemd); **75** refused — a backup, a scrub pass or a maintenance job was running, nothing written; **1** something failed. Treat 3 as "upgraded, restart the helper" and 75 as "try again later", not as failed installs. Nothing in this repository's packaging runs `setup --upgrade`; a script of your own that does should handle 3 and 75 the same way.

**Keep `btrdasd`, `btrdasd-helper` and the scripts at one version.** Since schema 4 the backup history stores a snapshot count a run could not take as unknown (NULL), and the first open by a schema-4 binary migrates the database to it. A `btrdasd` or `btrdasd-helper` built before schema 4 cannot read a run with unknown counts: its history fails — `btrdasd backup report` prints `Error: InvalidColumnType(4, "snaps_created", Null)`, and the GUI's error dialog reads `IndexBackupHistory: History query failed: Invalid column type Null at index: 4, name: snaps_created` (as the code formats it; not observed) while the history stays empty. That is why the helper is restarted. Rolling back to such a binary needs the database as it was before the upgrade, or accepts that error while any such run is in the history (an old binary can still record runs). Schema 5 (the subvolume coverage record) only adds tables: a schema-4 binary opens a schema-5 database and never reads them, and the next run of a schema-5 binary compares with the record as it was left. Schema 6 makes a run's size (`bytes_sent`) nullable the same way, by the same rebuild: a schema-5 binary opens a schema-6 database without touching it, and its history fails on the first run whose size is unknown — `btrdasd backup report` prints `Error: InvalidColumnType(6, "bytes_sent", Null)` (observed with 0.7.23.2). A recovery drive's own `btrdasd`, if it predates schema 6, fails the same way on the index it syncs from the host. Schema 7 adds one nullable column to the coverage record (`coverage_baseline.subvol_uuid`, each pair's subvolume by its own btrfs UUID): the first open by a schema-7 binary adds it, existing rows keep NULL, and an older binary opens the database, never reads the column and writes rows without it (the next schema-7 record fills it again). Schema 8 adds the same kind of column, `coverage_baseline.volume_uuid` (the source volume's filesystem UUID), with the same consequences.

**Going back to 0.7.23.3 or older.** Those versions write the `das-*` unit files straight into `/etc/systemd/system`; newer ones keep them in `<config dir>-units` and link them there. An older `setup --upgrade` run over a newer installation removes the files in the units directory as stale, leaves their eight links pointing at nothing, and then fails at `systemctl enable`. List the dangling links with `find /etc/systemd/system -maxdepth 1 -name 'das-*' -xtype l`, remove them, `sudo systemctl daemon-reload`, and run the older `sudo btrdasd setup --upgrade` again.

**Never run `cmake --install` while a backup or a scrub runs.** Unlike `setup`, it takes no lock. It does not rewrite a script in place — CMake 4.4.3 unlinks each file and creates a new one, executable only once it is complete, so a run already going keeps its old script, though it calls the new sibling scripts and `btrdasd` for its later steps. A run that starts in that instant mostly fails at once (systemd: `203/EXEC`), but after the exec bash opens the script again by its path, so it can find the new one still empty and exit 0 having done nothing — measured with CMake 4.4.3: 17 of 7,764 starts made during 2,000 installs. (The scripts end with `main "$@"; exit $?`, so even a copy in place — a plain `cp` — cannot reach a run once it is in `main`.) Check first:

```bash
busy=; for u in das-backup.service das-backup-full.service das-scrub.service; do case "$(systemctl show -P ActiveState "$u")" in inactive | failed) ;; *) busy=1 ;; esac; done; flock -n /run/das-backup.lock true || busy=1; [ -z "$busy" ] || echo "WAIT — do not install"
```

All three units are oneshot, so a running one reads `activating` — `systemctl is-active` is false for it, which is why an earlier form of this check (`systemctl is-active -q … || …`) could never fire on its first half. The lock covers a backup started by hand and a CLI or GUI backup; a `btrdasd scrub run` started by hand is not seen (the scrub unit is); what no check can see is a run started by hand in the sub-millisecond before it takes the lock.

Besides, the first open by a new binary migrates the database inside a write transaction that waits up to 30 s behind another writer, such as a running backup's indexer, and then fails that command with `database is locked` — leaving the database unchanged, for the next open to migrate.

### Uninstall

```bash
sudo btrdasd setup --uninstall
```

Removes all files listed in the install manifest (`/etc/das-backup/.manifest`):

- Generated btrbk.conf
- systemd/cron units (backup, scrub, doctor)
- Generated backup scripts

No credential file is touched, because none exists: mail submission is
unauthenticated and the relay's upstream key is the relay's own business.

Prompts whether to also remove the backup database at `/var/lib/das-backup/backup-index.db`. `config.toml` is listed in the manifest and is removed with the rest; add `--keep-config` to leave it (and its directory) in place for a reinstall.

Removing the Arch, Debian or Fedora package runs this for you (`pre_remove`, `prerm`, `%preun`; removal only, never an upgrade): `btrdasd setup --uninstall --force --keep-config`, which keeps the database and `config.toml` (removing a package is not purging the configuration). If a backup or scrub holds its lock (exit 75) the package still goes, the hook says so, and you run the command once that job ends. The Flatpak, Snap and AppImage builds ship the GUI only and never ran setup.

### Full Uninstall (everything)

```bash
sudo btrdasd setup --uninstall-all
```

Removes all generated files (same as `--uninstall`), then also removes cmake-installed components: binaries (`btrdasd`, `btrdasd-gui`, `btrdasd-helper`), D-Bus configs, polkit policy, the helper's systemd unit, man page, shell completions, desktop entry, and icon — and, under the configured prefix, the backup units and FFI files older versions installed. Prompts whether to remove the backup database.

### Non-Interactive Mode (`--force`)

Add `--force` to any setup mode for unattended operation:

```bash
# Uninstall everything, keep database
sudo btrdasd setup --uninstall-all --force

# Reinstall from existing config
sudo btrdasd setup --force

# Upgrade without prompts
sudo btrdasd setup --upgrade --force
```

The `--force` flag skips all interactive prompts and **never removes or overwrites the backup database**. Requires an existing config for install mode (use the interactive wizard for first-time setup).

### Check Installation

```bash
sudo btrdasd setup --check
```

Validates the current installation without changing anything:

- Loads and validates `/etc/das-backup/config.toml`
- Checks all dependencies are installed
- Verifies all manifest files exist on disk
- Reports any issues found: the lines that need you come first under `NEEDS ATTENTION` (status word first, `FAIL` or `WARN`, with their fix), the routine lines follow by topic, and a closing `RESULT` has one row per topic

## Manual Installation (without the wizard)

`cmake --install`, or a package, only puts files in place. What makes backups run is
`/etc/das-backup/config.toml`, and only `btrdasd setup` turns it into a configured host:

- `backup-run.sh` reads its whole configuration from that file and exits **1** without it —
  "could not start", which leaves the unit failed — so a timer enabled before the file
  exists starts a backup that stops at once, every time.
- Every backup run brings `/etc/btrbk/btrbk.conf` into line with it, so a hand-written
  `btrbk.conf` does not survive the next run.
- `btrdasd setup` writes from it the units that run the backups, the scrub and the drift
  check (cron entries on sysvinit and OpenRC), `btrbk.conf` and the udev rule that hides
  the targets from udisks2 (see [Generated Files](#generated-files)), creates the database
  directory, and enables the timers.

So `btrdasd setup` is required; what you can skip is its wizard. Write the config yourself
and let `setup --force` install from it without asking anything:

<!-- tests/test_install_doc_config.sh checks that the steps below create what they edit in -->
```bash
# Build and install all components
cmake -B build -DCMAKE_BUILD_TYPE=Release
cmake --build build
sudo cmake --install build

# Installing writes nothing under /etc, and sudoedit will not create a missing directory
sudo install -d -m 0755 /etc/das-backup

# Write the config (a minimal valid one is below) and check it; checking needs no root
sudoedit /etc/das-backup/config.toml
btrdasd config validate --config /etc/das-backup/config.toml

# Email needs no credentials — reports are submitted unauthenticated to a
# local mail relay ([email].smtp_host/smtp_port, default 127.0.0.1:25).
# Verify one is listening:  ss -ltn | grep ':25 '

# Generate every file from the config and enable the timers, with no questions
sudo btrdasd setup --force
```

A minimal config `btrdasd config validate` accepts. Edit the source and the target to
match your volumes and drives; every other key is in the
[Configuration Reference](#configuration-reference) below:

<!-- tests/test_install_doc_config.sh validates the block below with the btrdasd the build makes -->
```toml
[general]
version = "0.0.0.0"                  # set to the four-part version `btrdasd --version` prints
install_prefix = "/usr"              # the prefix btrdasd is installed under
db_path = "/var/lib/das-backup/backup-index.db"

[init]
system = "systemd"                   # or "sysvinit", "openrc"

[schedule]
incremental = "03:00"
full = "Sun 04:00"
randomized_delay_min = 30

[email]                              # reports stay off until `enabled = true`

[gui]

[scrub]                              # the monthly scrub, on unless `enabled = false`
targets = ["primary"]                # [[target]] labels to scrub (default: empty)

[[source]]                           # one per BTRFS volume to back up
label = "nvme-root"
volume = "/.btrfs-nvme"              # the volume's top level, mounted
device = "/dev/nvme0n1p2"
subvolumes = ["@", "@home"]

[[target]]                           # one per backup drive, or RAID-1 pair
label = "primary"
serials = ["YOUR-DRIVE-SERIAL"]      # smartctl -i /dev/sdX
mount = "/mnt/backup-primary"
role = "primary"
retention = { daily = 7, weekly = 4 }
```

The reference's Default column is what the wizard writes. A key the block leaves out takes
that default and the config still loads — but `[scrub].targets` has no built-in list of labels:
left out, it is empty, so with the scrub on nothing is scrubbed. The block sets it to its own
label; list each `[[target]]` you add. These keys have no default and may not be left out: `version`,
`install_prefix` and `db_path` in `[general]`, `system` in `[init]` and all three `[schedule]`
keys — and `[general]`, `[init]`, `[schedule]`, `[email]` and `[gui]` must all be present, even
empty. `setup --force` installs only from an existing config — without one it refuses — and
writes the file back in its own form, so comments are not kept. After a later edit,
`sudo btrdasd setup --upgrade` regenerates everything from it.

## CLI-Only Build (no GUI dependencies)

If you don't have Qt6/KF6 installed or don't need the GUI:

```bash
cmake -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_GUI=OFF
cmake --build build
sudo cmake --install build
sudo btrdasd setup
```

This installs everything except the GUI; `btrdasd setup` then configures the host, as in the Quick Start.

## CMake Build Options

| Option | Default | Description |
| --- | --- | --- |
| `BUILD_GUI` | `ON` | Build the KDE Plasma GUI (requires Qt6/KF6) |
| `BUILD_INDEXER` | `ON` | Build the `btrdasd` Rust binary via cargo |
| `BUILD_HELPER` | `ON` | Build the `btrdasd-helper` D-Bus daemon and install polkit/D-Bus config |
| `REQUIRE_ALL_SHELL_CASES` | `OFF` | `ctest` fails a shell suite that prints `NOT RUN`, a case its host could not run (no `en_US.UTF-8` locale, no built `btrdasd`); CI sets it |
| `CMAKE_INSTALL_PREFIX` | `/usr` | Installation prefix for binaries and scripts |
| `CMAKE_BUILD_TYPE` | (unset) | `Release`, `RelWithDebInfo`, or `Debug` |

### CLI-Only Build (no GUI dependencies)

```bash
cmake -B build -DBUILD_GUI=OFF -DCMAKE_BUILD_TYPE=Release
cmake --build build
```

This skips Qt6/KF6 entirely — no GUI libraries needed on the system.

### Indexer-Only Build (CLI without the helper)

```bash
cmake -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_GUI=OFF -DBUILD_HELPER=OFF
cmake --build build
# Binary at: build/cargo-target/release/btrdasd
```

Build through CMake rather than a bare `cargo build`: CMake passes `--target-dir build/cargo-target/`, which is where the install step looks for the binaries.

## Distribution Packages

Native packaging recipes are included under `packaging/`. The release workflow (`.github/workflows/release-packages.yml`) builds the Arch, Debian, Fedora, AppImage and Flatpak packages and a reproducible source tarball when a release tag is pushed, each on its own distribution or container. The Snap recipe is kept in `packaging/snap/` but is **not** built or tested by the release workflow: its job is disabled until a snapcraft base ships KF6 (bd `DAS-Backup-Manager-w49m` tracks packaging follow-ups).

| Distribution | Format | Directory | GUI Support |
| --- | --- | --- | --- |
| Arch Linux / CachyOS | PKGBUILD (`makepkg`) | `packaging/arch/` | Full |
| Debian 13+ / Ubuntu 24.10+ | dpkg (`dpkg-buildpackage`) | `packaging/debian/` | Full (KF6 required) |
| Fedora 43+ | RPM (`rpmbuild`) | `packaging/fedora/` | Full |
| AppImage | `build-appimage.sh` | `packaging/appimage/` | GUI only |
| Flatpak | Flatpak manifest | `packaging/flatpak/` | GUI only |
| Snap (not built by the release workflow) | snapcraft | `packaging/snap/` | Recipe only, untested |
| Ubuntu 24.04 LTS | cmake (CLI-only) | — | No (KF6 unavailable) |

The Arch, Debian and Fedora packages install `btrdasd`, `btrdasd-helper` and the GUI, with the shell completions (bash, zsh and fish) and the man page. The Flatpak and the AppImage hold the GUI alone: no `btrdasd`, no helper and none of its D-Bus, polkit or unit files (the GUI talks to the helper the host's package or `cmake --install` put on the system bus); the helper-free builds still carry the backup scripts and the man page. The Flatpak is built on the KDE runtime named by `runtime-version` in its manifest, and the release workflow's container image (`kde-<version>`) is kept at the same version.

The helper starts on its first D-Bus call and needs no enabling, so the Debian package, like the others, enables and starts nothing when it is installed or upgraded; `btrdasd setup --upgrade` restarts it after an update.

**Arch Linux example:**

```bash
cd packaging/arch
makepkg -si
```

A package puts the files in place and writes no `config.toml`: run `sudo btrdasd setup` after installing it, as after `cmake --install`, and `sudo btrdasd setup --upgrade` after each package upgrade.

**Minimum Rust version**: 1.99 (`rust-version` in `Cargo.toml`, set by the `btrfs-scrub-verdict` crate; Cargo refuses an older one by name). The build fetches that crate from GitHub, the others from crates.io. Distributions shipping older Rust (e.g., Debian 13 with 1.85) require [rustup](https://rustup.rs/) for compilation.

## Configuration Reference

The installer generates `/etc/das-backup/config.toml` with the following sections.

**Your edits survive every save.** Everything that writes `config.toml` — setup, `--upgrade`, `subvol sync` and expiry on every backup run, the `subvol` and `schedule set` commands, and the GUI's schedule and subvolume controls — edits the file in place: it changes only the values it means to change, adds or removes only the entries it means to, and leaves your comments, your formatting and every key it does not know exactly as they are. A key added by hand before the version that reads it is installed (or kept after a downgrade) is therefore never erased by an older `btrdasd`. A save changes only the bytes it means to: a removed key takes its own line, a removed entry its own lines (or, inline, itself, its comma and the comment ending its line), and the comment and blank lines around it stay, with one blank line where removing it would leave two; a new key goes on a line of its own, indented like the line above it and with that line's line ending; every other byte — your comments, blank lines, indentation, CRLF line endings, the order of dotted keys, a missing final newline — is written back exactly as it was. A renamed `[[source]]` / `[[target]]` / subvolume entry counts as removed and added, and loses keys this version does not know and its own comments: a removed element's keys are never moved onto an added one. Whenever an element goes with such keys or comments, the save still goes ahead and writes a `Warning:` naming the file, the element and the keys to stderr: on the terminal for a `btrdasd` command; for a backup run, in the journal of the unit that ran it (`journalctl -u das-backup`, `journalctl -u das-backup-full`); for a backup or subvolume change started from the GUI, only in the root helper's journal (`journalctl -u btrdasd-helper`). The GUI's configuration editor never gives this warning: it writes the text as you typed it. A file that is present but cannot be read as a configuration (not TOML, not a config this version understands, unreadable) is refused, unchanged, with an error naming it; only a missing file is written fresh.

The GUI's configuration editor shows the file exactly as it is on disk and saves what you typed, comments and unknown keys included, once it validates — plus, written into it, the pinned keys below that your text leaves out. After a save it reloads the file and says when such keys were added. Before saving it lists any key a known section does not have (a typo is kept but nothing reads it), with the nearest key it does have; `btrdasd config validate` and `btrdasd setup --check` print the same warnings. The save replaces the whole file: anything another writer changed after the editor loaded it (a backup run's adoption, a `subvol` command) is lost — press **Reload** before editing if a backup may have run. The Backup panel's source, target and boot settings come from the helper's parse of the file, not from its text.

**What is backed up, where and for how long is pinned in the file.** Every save writes out, with their current values, the keys deciding that which your file leaves out — `[general].btrbk_conf`, `[boot].enabled` / `subvolumes` / `archive_retention_days`, `[subvolumes].exclude`, `[doctor].exclude`, `[restore].allowed_roots`, each `[[source]]`'s `snapshot_dir` / `target_subdirs` / `target_labels`, each `[[target]]`'s `retention` periods, and each subvolume entry's `snapshot_name` (the name btrbk uses for it today; a bare `"@"` entry becomes `{ name = "@", snapshot_name = "root" }`) — so a later version changing one of those defaults cannot change your backups or rename a snapshot series. Every other key you leave out takes the running version's default. Comments stay with what they describe: one after an array element's comma stays with that element; a comment block directly below a table's last line (no blank line between) stays with that table; one separated from it by a blank line stays with the header below.

### `[general]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `version` | string | the running build's version, the four-part one `btrdasd --version` prints (e.g. `"0.7.24.0"`) | Config format version |
| `install_prefix` | string | `"/usr/local"` | Binary and script install prefix |
| `db_path` | string | `"/var/lib/das-backup/backup-index.db"` | SQLite database path |
| `log_file` | string | `"/var/log/das-backup.log"` | Backup log path |
| `growth_log` | string | `"/var/lib/das-backup/growth.log"` | Capacity growth trend log path: one line per mounted target per backup, `<time> <mount> <used bytes> <capacity bytes>` (the capacity is absent on lines written before it was recorded, or when it could not be read) |
| `last_report` | string | `"/var/lib/das-backup/last-report.txt"` | Most recent email report body, cached for the GUI |
| `btrbk_conf` | string | `"/etc/btrbk/btrbk.conf"` | btrbk config path |
| `recovery_drive` | boolean | `false` | Set by `btrdasd config derive-recovery` in the configuration a recovery drive's own OS carries: no sources, every target kept with the booted drive first, restores allowed only under the recovery roots (see `btrdasd(1)`); never set by hand on a host |

### `[init]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `system` | enum | `"systemd"` | Init system: `systemd`, `sysvinit`, or `openrc` |

### `[schedule]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `incremental` | string | `"03:00"` | Daily incremental backup time |
| `full` | string | `"Sun 04:00"` | Weekly full backup day and time |
| `randomized_delay_min` | u32 | `30` | Random delay (minutes) to avoid I/O spikes |

### `[das]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `model_pattern` | string | `""` (none) | Optional drive-model substring (spaces removed from both the pattern and the model or product string) that `backup-verify.sh` matches to identify DAS drives; `backup-run.sh` also reads the link speed of every USB device whose product string contains it; empty means no enclosure-model filter, and the link is not checked |
| `expected_link_mbit_s` | integer | `10000` | The USB link rate (Mbit/s) the enclosure should negotiate; `backup-run.sh` reports the USB link as FAIL below it (10000 = USB 3.2 Gen2; set 5000 for a Gen1 enclosure). The slowest device `model_pattern` matches is the one judged: an enclosure whose internal hub also shows up as a slower device with the same product name fails every run, and only an empty `model_pattern` turns the check off |
| `io_scheduler` | string | `"mq-deadline"` | I/O scheduler for the DAS drives: one of `mq-deadline`, `bfq`, `kyber`, `none`, or empty to leave them alone. Pinned by a generated udev rule at every add/change of a target drive (re-plug, enclosure power cycle, boot), so it holds between runs and overrides a host rule for rotational disks on those drives only; `backup-run.sh` also sets it during a run, on the disk under every partition carrying a target's filesystem UUID (both legs of a RAID-1 pair); a disk it cannot set is a WARN naming it |
| `nr_requests` | integer | `64` | Request queue size (`queue/nr_requests`) for the DAS drives, written right after the scheduler by the same udev rule and by `backup-run.sh`, because a scheduler switch resets it (to 2 on a drive that takes one command at a time). Measured on a 2 TB DAS drive: at 2 the I/O class does nothing and two competing readers fall from 185 to 54 MiB/s combined; at 64 the class holds and the rate stays (bd `DAS-Backup-Manager-su1b.8`). `0` leaves it alone; otherwise 4 to 4096 (the kernel silently raises anything below 4) |
| `mount_opts` | string | `""` (none) | Mount options for every backup-target mount, by `backup-run.sh` and by `btrdasd` (`MountGuard`) alike. On a RAID-1 target (`mount_uuid` and two or more serials) a `degraded` here is never used as given: the target is mounted without it, and with it only when a drive is still absent after `member_wait_secs` (the RAID-1 guard, `btrdasd(1)`). A target filesystem another program already holds mounted keeps that mount's options (btrfs applies filesystem-wide options such as `compress` on the first mount only); both paths warn and name the other mount point. `nodev,nosuid,noexec` are recommended: a target holds copies of every device node and setuid binary of the system, backups and restores keep them intact (the options restrict use from the mount, not what is stored), and nothing in a backup, restore, walk or scrub runs a program from a target |
| `member_wait_secs` | integer | `900` | How long a RAID-1 target's mount waits, polling every 5 s, for a listed drive that is not yet present (late USB enumeration) before mounting the surviving drive degraded; `0` decides at once; at most `3600` (an hour). The doctor's unit bound (`TimeoutStartSec`) is 600 s plus this wait for each RAID-1 target, so re-run `btrdasd setup --upgrade` after changing it |

### `[[source]]` (array)

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `label` | string | — | Human-readable name (e.g., `"nvme-root"`) |
| `volume` | string | — | BTRFS volume mount point (e.g., `"/.btrfs-nvme"`) |
| `device` | string | — | Block device path (e.g., `"/dev/nvme0n1p2"`) |
| `snapshot_dir` | string | `".btrbk-snapshots"` | Directory on the source volume that holds btrbk's local snapshots |
| `target_subdirs` | string[] | `[]` | Subdirectory on each target this source sends into |
| `target_labels` | string[] | `[]` (all targets) | `[[target]].label` values this source sends to; bulk data should name only the primary; a label no `[[target]]` has is refused |

Static subvolumes — read-only subvolumes somebody else made, such as VM pristines, whose names change at every refresh — are an array of tables, `[[source.static]]`, sent to the source's **primary** targets exactly as they are (`btrdasd backup static`, run by every backup run after the expiry):

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `dir` | string | — | Directory on the source's volume holding them, relative to it, one level read (never recursed); it must be, or be inside, a `.snapshots` or `.btrbk-snapshots` directory, because subvolume sync adopts every subvolume outside one (e.g. `".snapshots"`) |
| `pattern` | string | — | Glob on the subvolume NAME, `*` and `?` only, no `/`, at least one other character, never `.archive` (e.g. `"*.pristine-*"`) |
| `target_subdir` | string | — | Directory under each primary target's mount where the copies land (e.g. `"static/vm-pristines"`); relative, no `.`, `..` or `.incoming` component, and neither equal to, inside nor holding any directory a source sends snapshots to (every `target_subdirs` entry, else the label) or another table's |

Nothing is written on the source. A candidate that is not read-only is a WARN and is never sent or made read-only. A new one is sent incrementally against the newest read-only sibling on the source volume that the target holds, else in full, received at its final name and checked (received UUID, read-only) before it counts; a name already taken on the target by anything else is a FAIL for that one and nothing is overwritten. A copy whose pristine is gone from the whole volume is deleted only once a current subvolume of the same series (the name up to what the pattern's final `*` matched) has a checked copy and nothing of that series failed; one nothing replaces is kept and listed in the `STATIC SUBVOLUMES` section, and a pattern that does not end in `*` never deletes. The target filesystem must already hold at least one subvolume and be mounted at its top level.

```toml
[[source]]
label = "vm-images"
volume = "/mnt/vm-volume"
device = "UUID=00000000-0000-4000-8000-000000000001"
target_labels = ["primary"]

[[source.static]]
dir = ".snapshots"
pattern = "*.pristine-*"
target_subdir = "static/vm-pristines"
```

Subvolumes are an array of tables, `[[source.subvolumes]]`, one per subvolume (a bare string such as `"@"` is also accepted):

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `name` | string | — | Subvolume path on the volume (e.g., `"@home"`) |
| `snapshot_name` | string | derived | Overrides the snapshot name btrbk would derive (adopted entries always carry one) |
| `after_index` | bool | `false` | Snapshotted and sent only by the backup run's state pass, after the indexer: rendered into `/etc/btrbk/btrbk-state.conf` (beside `btrbk.conf`), never into `btrbk.conf`. For the state subvolume — commented example below |
| `adopted`, `retired` | date | absent | Written by the backup run; see `[subvolumes]` below |

The state subvolume (`/var/lib/das-backup`, nested in `@`) is sent after indexing, so the targets (and a recovery OS) hold an index as new as the data; one-time setup is in the [Disaster Recovery Guide](DISASTER-RECOVERY-GUIDE.md#the-state-subvolume-on-the-host):

```toml
[[source.subvolumes]]
name = "@/var/lib/das-backup"
snapshot_name = "das-state"   # the series name the state pass sends
after_index = true            # rendered into btrbk-state.conf, sent after the indexer ran
```

### `[[target]]` (array)

| Field | Type | Description |
| --- | --- | --- |
| `label` | string | Human-readable name (e.g., `"primary-22tb"`) |
| `serials` | string[] | Expected drive serials: one for a single drive, two for a RAID-1 pair. A legacy single `serial = "…"` is still read. Advisory — a missing serial warns, it does not abort |
| `mount_uuid` | string | BTRFS filesystem UUID. When set, the target is found and mounted by UUID on both the script and the CLI/GUI path, tolerating the loss of one RAID-1 member; `btrdasd setup --check` reports targets that lack it. A target needs at least one of `serial`, `serials`, `mount_uuid` |
| `mount` | string | Mount point (e.g., `"/mnt/backup-22tb"`) |
| `role` | enum | `"primary"` or `"mirror"` |
| `display_name` | string | Optional human-readable name for the target (e.g., `"Primary RAID-1 pair"`) |
| `esp_partuuid` | string | `role = "mirror"` only: the PARTUUID of that recovery drive's own ESP (`lsblk -o NAME,PARTUUID,LABEL` on the drive). When set, the recovery-OS reading mounts exactly that partition read-only and checks the files its loader entries name; refused when the drive does not list it, never discovered. Unset: the reading shows `ESP  not checked`. Refused on any other role and when not 8-4-4-4-12 hex digits |
| `retention.daily` | u32 | Number of daily snapshots to retain |
| `retention.weekly` | u32 | Number of weekly snapshots to retain |
| `retention.monthly` | u32 | Number of monthly snapshots to retain |
| `retention.yearly` | u32 | Number of yearly snapshots to retain |

Each retention count defaults to `0` when omitted. Targets are mounted by `backup-run.sh` or `btrdasd` for the duration of an operation and unmounted afterwards (a busy unmount is retried 5 times, 2 seconds apart; a target that is still mounted at the end fails the job with `still mounted: <path>`) — never by `/etc/fstab`.

### `[boot]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `true` | Enable boot subvolume archival (archive-then-recreate on `--full` runs) |
| `subvolumes` | string[] | `["@", "@home"]` | Subvolumes archived and recreated; each is listed by one source only (a second source listing one is refused) |
| `archive_retention_days` | u32 | `60` | Days to retain `@.archive.*`/`@home.archive.*` snapshots before `boot-archive-cleanup.sh` prunes them |

Snapshot names are read from `/etc/btrbk/btrbk.conf`, not derived from this section — if that file cannot be read, the boot-archive step declines rather than guessing. The replacement snapshot is located and built alongside the live subvolume **before** the live one is removed, so no failure path can leave `@` absent (`bd DAS-Backup-Manager-5ig`).

### `[restore]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `allowed_roots` | string[] | `["/home", "/tmp"]` | Roots a restore may write beneath. A destination must resolve to a path under one of these |

Restores run as root under `btrdasd-helper`, so the destination is policy rather than a free parameter. Two rules apply on top of `allowed_roots`, and neither is configurable:

- **A built-in denylist always wins.** `/etc`, `/usr`, `/boot`, `/bin`, `/sbin`, `/lib`, `/lib64`, `/root`, `/var/lib`, `/var/spool`, `/dev`, `/proc`, `/sys`, `/srv/http` and `/srv/ftp` are refused even if you list one in `allowed_roots` — the denylist is checked first. These are the paths where a restored file becomes executable code or changes system identity; the two `/srv` entries are the distro-default document roots, so a file restored into either is *served* to whoever can reach the listener. Comparison is component-wise, so a sibling such as `/srv/http-archive` is unaffected.
- **Writes use `O_NOFOLLOW`**, so a symlink pre-planted at the destination fails the open rather than being followed — at every directory on the way too, not only the last name: a restore reaches each directory one name at a time from `/`, so a link anywhere on the way, planted or swapped in while the restore runs, is refused rather than followed (a copied file or link is never written through a link, and the `btrfs receive` fast path receives into the directory the walk holds open).
- **One kind of link below the destination is followed**, and only below a destination a user owns (one the restore had to make is root's, and follows none): a link that user owns — not root's, since a restore makes root-owned links itself from the snapshot — whose target, each link on its way owned by root or that user, resolves to an existing directory that user owns, under an `allowed_roots` entry and no denied root. A home directory's `Music -> /srv/media/music` works once `/srv/media/music` is granted and is yours; the restore re-opens that directory by its real path, so the link itself is never written through. A link another user owns, a dangling one, one into another user's directory, or one into a root that is not granted is refused, and the refusal names the target and the grant that would allow it (`add '/srv/media/music' to [restore] allowed_roots`); a link into a denied root says no grant can.

Both roots are compared after the path is resolved, so a symlinked ancestor cannot get around them. To restore somewhere else — an external drive, a staging area under `/mnt` — add that root here rather than working around the check.

Grant a **subdirectory**, never a parent that also holds served or system content. For example, add `/srv/VirtualMachines` so a VM-image source can be restored in place — backing up something that cannot be restored is half a mechanism — and deliberately not `/srv`, which also contains the document roots denied above.

### `[subvolumes]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `exclude` | string[] | `[]` | Glob patterns (`*`, `?`; `*` also matches `/`) for subvolumes the backup run must not adopt, on top of the built-in `@tmp` and `@var-tmp`. The exact pattern `/` excludes each source volume's top level; an empty pattern and `.` are refused by validation (neither matches any subvolume) |

Every backup run adopts each subvolume that exists on a source volume and is not excluded (`btrdasd subvol sync`, run before btrbk), so creating a subvolume is enough to have it backed up. A pattern names the subvolume **without a trailing slash** and also covers everything nested under it: `@cache` excludes `@cache` and `@cache/anything`, while `@cache/` matches nothing. Anything under a `.snapshots` or `.btrbk-snapshots` directory is always skipped. A subvolume that has its own `[[source.subvolumes]]` entry is never skipped by a pattern. Every adoption and every exclusion, with the pattern that caused it, is listed in the run report (snapshot-tree skips as one count per volume); `sudo btrdasd subvol sync --dry-run` prints the same plan and changes nothing, and `backup-run.sh --dryrun` runs the sync step that way. Run by hand, `subvol sync` and `subvol expire` hold `/run/das-backup.lock` as `subvol add` does: while a backup or setup holds it they exit **75** and touch nothing (the backup run hands them its own hold, `DAS_BACKUP_LOCK_FD`). A nightly run that starts while a long hand-run `subvol expire` holds it waits up to 900 s (15 minutes) for it, then skips that night's backup, saying so. A dry run (`backup-run.sh --dryrun`, `btrdasd backup run --dry-run`) changes no configuration and sends nothing; the one thing it creates is a missing empty target directory — for instance the one a pending adoption's new `<source>-adopted` source will receive into — and it logs each one. `btrdasd backup run` and a backup started from the GUI run the same sync before btrbk; a sync failure does not stop that run, which is recorded as failed (report and history) and, from the CLI, exits non-zero at the end. They also expire retired subvolumes, as `backup-run.sh` does with `subvol expire`, but only when the selection is everything; a narrower run records the expiry as SKIP.

**A RAID-1 target whose drives are both present but disagree.** When every member is present, their superblock generations differ and no record exists, `sudo btrdasd raid accept <target label>` (a terminal; the GUI refuses and says so) lists each drive by serial and asks for the label and the serial of the drive to keep; the other is refused until wiped or removed from the filesystem (`btrdasd(1)`).

**A RAID-1 target whose other drive is dead.** When the only drive present lacks the writes of the last degraded period, the guard refuses every job that writes the target (`REFUSED  (split brain …)`), while restores and browsing still read it read-only (`STALE-READ-ONLY`, naming the date its data stops). If the absent drive is dead, `sudo btrdasd raid accept <target label>` shows what the present drive holds and what is given up, asks for the label typed exactly, and makes the present drive the target's history; the dead drive is refused from then on until it is wiped or removed from the filesystem. In the GUI: **Health dashboard → Drives → Accept Surviving RAID-1 Drive…** (polkit `org.dasbackup.raid.accept`, an administrator every time). A drive that drops while a job has the target mounted is recorded before the unmount, and the scrub owed after a rejoin starts by itself once the job that saw it ends (`btrdasd(1)`).

**Pausing the scrub before an install or reboot.** `sudo btrdasd scrub pause` ends the running pass cleanly (the unit is not failed; the filesystem is recorded `paused`) and `sudo btrdasd scrub resume` starts it again where it stopped. In the GUI: **Health dashboard → Drives → Pause Scrub / Resume Scrub** (polkit `org.dasbackup.scrub.pause` and `org.dasbackup.scrub.resume`, an administrator, remembered for a short while); a paused target reads `Paused` in the Scrub column (`btrdasd(1)`).

**A subvolume that stops being backed up while it still exists is reported on every run.** A pattern never skips a subvolume that has an entry, so it can only drop one whose entry is gone; removing a `[[source]]` or a `[[target]]`, or narrowing `target_labels`, drops pairs as well. After each sync the run compares the (volume, subvolume, target) pairs `config.toml` now schedules with the record the last backup run left in the index database, and the report's `SUBVOLUME COVERAGE` section lists every pair recorded then, not scheduled now and still on disk, with the rule that dropped it, the date and the exact command to accept it (it names `--db` when the index database is not `/var/lib/das-backup/backup-index.db`). It is a warning (`COMPLETED WITH WARNINGS`, exit 0), repeated on every run until the pair is scheduled again (`RESTORED`), its subvolume is deleted (counted, no warning), or you accept it — `sudo btrdasd subvol coverage accept '<volume>' '<subvolume>'` (`--target LABEL` for one target, `--all` for every pair listed); `sudo btrdasd subvol coverage list` shows what is reported and what was accepted. In the GUI, **Tools → Subvolume Coverage…** (or **Review Coverage…** in the progress panel after a backup that warned) lists the same pairs with the rule that dropped each, and accepts one selected pair at a time — volume, subvolume and target, never a pattern; reading the list needs only an active session (`org.dasbackup.index.read`), an accept asks for an administrator (`org.dasbackup.config`), and the list is read again afterwards. A target renamed with the same `mount_uuid` or serial carries its pairs over, and so does a subvolume renamed on disk (`mv @a @b`): each recorded pair holds its subvolume's own btrfs UUID (`btrfs subvolume list -u`), so a pair follows the subvolume to its new name — a rename into a name a pattern excludes is a drop, `renamed from '@a'; excluded by pattern …`, not a silent retirement. A source volume moved to another mount path on the same filesystem is followed the same way, by the filesystem UUID the sync already verifies (`findmnt`) — after you change `[[source]].volume`, its pairs are not `no [[source]] names volume … any more` plus new pairs; a drop on a moved volume says `volume moved from '<old path>'`. A pair with no UUID (recorded by an older binary, a top level, a volume read without one, a filesystem two read volumes both hold) is paired by its path, as before, and the next recorded run stamps the UUID. The first run after an upgrade records the first baseline and reports nothing. Only a real backup run records; a dry run and a hand `btrdasd subvol sync` compare and write nothing, and a drop only they have seen cannot be accepted yet — their report says so instead of printing an accept command, and the next backup run records it.

`/etc/btrbk/btrbk.conf` is generated from `config.toml`. A sync that changes `config.toml` writes both files together, even if some volume could not be read. A sync with nothing to change rewrites `btrbk.conf` whenever it differs from what `config.toml` renders to, and the report says so, except on a dry run or when the sync failed (a volume was not read) — then the file is left alone and the report says it is out of date; `btrdasd subvol add` / `remove`, every configuration change made from the GUI, and `btrdasd setup --upgrade` rewrite it too. A hand edit is lost the next time any of them does — change `config.toml` instead.

Two optional dates on a `[[source.subvolumes]]` entry are written by the run and never need editing by hand:

| Field | Description |
| --- | --- |
| `adopted` | `YYYY-MM-DD` (UTC) the run added the entry. Absent on hand-written entries |
| `retired` | `YYYY-MM-DD` (UTC) the subvolume was found gone. A retired entry is left out of `btrbk.conf`; `btrdasd subvol expire` deletes its snapshots once the retirement date plus the retention window has passed — per target the longest window of that target, on the source side the shortest window among the targets reached that run; a target with no retention keeps them and says so — then removes the entry. The field is cleared if the subvolume comes back |

A subvolume nested under a configured one joins that ancestor's source, so it takes the ancestor's targets, snapshot directory, and target subdirectory. One with no configured ancestor goes through the volume's `<first-source-label>-adopted` source, created on first need: it takes `device` and `snapshot_dir` from the first source on that volume, uses its own label as the target subdirectory, and sends to the primary target only (edit `target_labels` there if more targets are wanted). Each adopted entry gets an explicit `snapshot_name`: the name btrbk would have derived, made unique across the whole config with `-2`, `-3`, … Existing names never change.

**Each source volume's top level is backed up too.** The volume root itself (btrfs subvolume id 5 — e.g. `/.btrfs-data`, i.e. what `/data` shows) holds whatever was copied loose into it, outside any subvolume; `btrfs subvolume list` never names it, so sync adds it to every listing of a volume it has verified as mounted at its top level. It is adopted as an entry named `.` (btrbk's `subvolume .`) into the volume's `<first-source-label>-adopted` source — primary target only, because it has no configured ancestor — with `snapshot_name` `<volume basename without leading dots>-toplevel` (`/.btrfs-data` → `btrfs-data-toplevel`, `/data` → `data-toplevel`), made unique the same way. Its snapshots hold only the loose content: every nested subvolume appears in them as an empty directory and is backed up by its own entry. The top level is never anyone's ancestor, is never retired while its volume can be read (except by sync when its source reaches a mirror: then no target receives it, the primary included, and every run fails until that source is scoped to the primary), and is kept out only by the exact exclude pattern `/` (no wildcard reaches it). Validation refuses a `.` entry without an explicit `snapshot_name`, a second `.` entry on the same volume, and a live `.` entry in a source that sends to a `mirror` target; any other entry name with an empty, `.` or `..` path component is refused, and so is a `snapshot_dir` that is empty, absolute, `.` or has an empty, `.` or `..` component. The mirror rule is also enforced by the `btrbk.conf` renderer, so `btrdasd setup --upgrade` (which does not validate) refuses such a config and writes nothing. A top level whose adoption source, or whose own source, reaches a mirror is reported as not placed (the run fails, the drift check reports it missing) while the rest of the sync goes ahead; a live `.` entry there is retired by sync so the rest can be written (entry and backups kept, never expired) — from then on no target receives the top level, the primary included, and every run reports it as retired and why until the source is scoped to the primary target. **Retiring the `.` entry by hand does not stop the top level being backed up** — sync revives it; delete the entry *and* add the exclude pattern `/`.

The adoption source takes its `snapshot_dir` from the volume's first source, so the top level's source-side snapshots land wherever that source keeps its own. To choose another place, declare the `<first-source-label>-adopted` source yourself, with the `snapshot_dir`, `target_subdirs` and a primary-only `target_labels` you want, **before** the run that first adopts the top level; sync adopts into it. Changing `snapshot_dir` once the series exists strands its source-side snapshots and forces a full send.

`btrdasd subvol expire` looks for a retired entry's snapshots in each *location*: every target directory its source sends to, and the source's own snapshot directory. On a target they go once the retirement date plus that target's longest retention window has passed; on the source side, once the retirement date plus the **shortest** window among the targets reached that run has passed (an unattached target does not count). Two retired entries whose series share one directory and name both wait for the later retirement date. Directories are compared in one spelling (`/vol/` is `/vol`, `./ssd` is `ssd`).

A wrong date mostly costs a late deletion. Nothing of a retired entry is deleted while its source volume is not mounted (nobody can tell whether the subvolume is back), nor while a path with its name exists on its mounted source volume (sync will revive the entry), nor at a location whose newest snapshot of the series is dated more than a day after the retirement date (the clock was wrong at retirement, or the date was edited — correct `retired`). If the system clock reads before 2026-01-01, sync stamps no retirement and expiry deletes nothing; both report the clock and fail. Expiry also deletes nothing, and fails, while the index is there but cannot be read. While the clock reads more than 7 days after the newest backup run recorded in the index, as after the PC was off that long, expiry deletes nothing either, but only warns: the run records itself, and the next one expires as usual; with no index, or no run in it, only the 2026 check applies (live subvolumes are never touched by expiry). When a run's sync fails, `backup-run.sh` runs expiry as a dry run only.

### `[doctor]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `exclude` | string[] | `[]` | Still read, and merged with `[subvolumes].exclude`, so existing configs keep working. Prefer `[subvolumes].exclude` — it governs adoption as well as `btrdasd doctor --check-drift` |
| `max_snapshot_age_days` | integer | `3` | The delivery check: every target must hold a snapshot of every pair `btrbk.conf` declares for it, named `<snapshot name>.<timestamp>`, at most this many days old. At least `1` (`0` is refused). Three nights tolerates a missed run or two |

Because the backup run adopts new subvolumes itself, a **missing** or **stale** finding from the drift check now means the sync step failed or has not run since the subvolume appeared; the report advises `sudo btrdasd subvol sync --dry-run`.

**The delivery check.** After the source volumes, the drift check mounts the targets (under the maintenance lock it holds, never writing to one; a target found already mounted at its configured path, by hand too, is unmounted first and mounted afresh, and while a process holds that mount the check signals nothing and exits `3` every week until it is released), proves each is the drive `config.toml` names, and lists the directory of each pair `btrbk.conf` declares for it. A pair whose directory holds no snapshot (`<snapshot name>.<timestamp>`, in any of btrbk's timestamp formats) newer than `max_snapshot_age_days` is an **undelivered** finding (`UNDELIVERED` in the report, exit `1`) — a pair btrbk skipped while exiting 0, which the nightly run's own coverage check (intent, not delivery) cannot see. A target whose drive is attached but cannot be verified, mounted or listed is `TARGETS NOT CHECKED` (exit `3`): an unread target is never taken as fresh. A target whose drive is not attached — an unplugged recovery drive, the enclosure off — is `TARGETS NOT ATTACHED (not checked)`: none of its pairs is checked, and it is not a failure, so the weekly unit does not fail while a drive is away. The nightly run does not do this check; only the weekly doctor does. `btrdasd doctor --json` adds `undelivered`, `targets_failed` and `targets_absent` counts.

**The recovery OS check.** The doctor judges each `role = "mirror"` target's recorded reading (`/var/lib/das-backup/recovery-os.json`, written by the backup run) with the rule the backup report's `RECOVERY OS` section and `btrdasd health` use; it mounts nothing and reads no recovery drive. A stale one — last applied upgrade (or, never upgraded, the install) older than `[recovery_os].max_age_days`, a kernel series behind the host's, an older btrfs-progs, or an age that cannot be told — is `STALE RECOVERY OSES` by drive, with its reasons (`never upgraded since install on <date> (<N> days)`), and exit `1`. A drive with no reading to judge — none recorded, the file unreadable, the last reading failed or of another filesystem, or the reading more than 14 days old — is `RECOVERY OSES NOT CHECKED` with the reason: never counted current, never a failure (exit `0`, so the weekly unit stays green while a drive is away). `--json` adds `recovery_os_current` (a count) and the lists `recovery_os_stale` (`drive`, `checked`, `age_days`, `reasons`) and `recovery_os_not_checked` (`drive`, `why`). A configuration with no mirror target has no such item.

**The scrub tool check** (bd `DAS-Backup-Manager-su1b.3`). Every `btrfs scrub start`/`resume` the scrub pass runs carries `-c` and `-n` (`-c 1 -n 0`, real-time, when every device of the filesystem runs mq-deadline with `prio_aging_expire`; `-c 2 -n 0`, best-effort, otherwise; bd `DAS-Backup-Manager-su1b.5`), options btrfs-progs documents as deprecated. The doctor runs `btrfs scrub start --help` and `btrfs --version` (no scrub starts) and reads the option lines: when `-c` or `-n` is no longer listed, or the help cannot be read, it reports `SCRUB TOOL` with the btrfs-progs version and exits `1` — the next monthly scrub would fail on an unknown option on every target while `btrdasd scrub run` still exits 0, so only this check and the scrub email would show it. The fix is to find upstream's replacement (`man btrfs-scrub`), update `ScrubIoClass` in `indexer/src/scrub.rs`, or hold btrfs-progs at the last version that lists them. The probe is never part of `btrdasd scrub run`. `--json` adds `scrub_tool_finding` (a boolean).

**Exit codes**, because systemd cannot tell a finding from a malfunction:

| Code | Meaning | `das-backup-doctor.service` |
| --- | --- | --- |
| `0` | Ran clean, or deferred because a backup/scrub holds the maintenance lock | success |
| `1` | **Drift found** — missing or stale subvolumes, an undelivered pair, or a stale recovery OS. A successful check *with a result* | **success**, via `SuccessExitStatus=1` |
| `3` | At least one volume failed to mount/list while others were checked, or a target could not be read by the delivery check — those went unexamined | **failed** |
| `2` | Could not run at all — config load failure, lock I/O error, or every volume failed | **failed** |

`3` outranks `1` when both occur: an incomplete check cannot assert that its drift list is complete. Without
`SuccessExitStatus=1` systemd marked the unit `failed` on a mere finding, and a service watchdog may then have restarted it and
notified that the backup checker had failed — at the exact moment it had worked and had something to say. The finding
itself travels by email (`--email`) and the journal report, not by the exit code.

**Removed section**: `[esp]` (enabled, mirror, partitions, mount_points, hooks.enabled,
hooks.type) — ESP/boot partition mirroring is no longer part of the project. Old `config.toml` files with a leftover `[esp]` section
load as before: the section is ignored, and kept in the file by every save.

### `[email]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | Enable email backup reports |
| `smtp_host` | string | `"127.0.0.1"` | Local mail relay host |
| `smtp_port` | u16 | `25` | Local mail relay port |
| `from` | string | `"backup@localhost"` | Sender address — **also the SMTP envelope sender**, which is how a sender-dependent relay picks its upstream credential |
| `to` | string | `"root@localhost"` | Recipient address |

Submission is **unauthenticated plaintext** — btrdasd stores no mail credential
and never asks for one. Point `smtp_host`/`smtp_port` at a local relay (Postfix,
msmtp, or any SMTP listener) and let it own authentication, TLS, and retries.
`DAS_REPORT_FROM` / `DAS_REPORT_TO` override `from`/`to` at run time for testing.

Two behaviour changes came with the relay migration:

- **These keys are now read.** Before, both senders parsed Protonmail Bridge
  credentials and ignored `[email]` entirely, so editing this table changed
  nothing. `enabled = false` was likewise ignored by the shell path.
- **`auth` was removed.** Unauthenticated submission has no auth method to
  choose. An `auth = …` line in an existing config is ignored, not an error.
  `btrdasd setup --upgrade` rewrites the Bridge port `1025` to `25`; any other
  port is left alone, and `btrdasd setup --check` reports whether the relay is
  actually listening.

### `[gui]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | Install GUI desktop entry |

### `[scrub]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `true` | Enable `das-scrub.timer` (the scrub engine itself always allows manual `btrdasd scrub run`, warning-only when disabled) |
| `on_calendar` | string | `"*-*-01 03:05:00"` | systemd `OnCalendar=` expression consumed verbatim by `das-scrub.timer` (monthly, 03:05 on the 1st — deliberately trails the 03:00 backup so the maintenance lock starts the scrub immediately after it finishes) |
| `targets` | string[] | `[]` (none) | `[[target]].label` values scrubbed sequentially in list order |
| `warn_age_days` | u32 | `45` | Days since a target's last successful scrub before health checks warn |
| `fail_age_days` | u32 | `75` | Days since a target's last successful scrub before health checks fail |

### `[recovery_os]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `max_age_days` | u32 | `60` | Days since a recovery OS's last *applied* full system upgrade — or its install, when it was never upgraded — before it is reported `STALE`. At least 1 (`config validate` refuses 0) |
| `egress_org` | string | unset | What an unattended recovery-drive update must egress as: the start of ipinfo.io's org line for the VM's public address, normally your ISP's AS number (`AS64500`). Unset, the update's egress step refuses (`DAS_RECOVERY_VM_EGRESS_ORG` overrides) |
| `install_user` | string | unset | The account `recovery-os-vm.sh provision` gives a rebuilt recovery OS: a POSIX user name, not `root`. Unset, `provision` refuses before touching a drive |
| `timezone` | string | unset | The time zone `provision` gives a rebuilt recovery OS: an IANA name such as `Europe/Berlin`, or `UTC`, written as letters, digits, `_` `+` `-` and `/` (no dot), that is a zone file under `/usr/share/zoneinfo` on the machine running `config validate` (which refuses anything else) and again in the new OS before it is linked. Unset, the drive gets the host's own zone (where `/etc/localtime` points inside `/usr/share/zoneinfo`), else UTC when that cannot be read: there is no built-in zone |
| `repo_level` | string | unset | The CachyOS instruction-set level of the recovery OSes' repositories. Unset, a drive keeps the generic x86-64 repositories `provision` gives it and boots any 64-bit x86 machine. `"v3"` (the only level taken): each unattended session's `repo-level` step puts `[cachyos-v3]`, `[cachyos-core-v3]` and `[cachyos-extra-v3]` above `[cachyos]`, refusing on a CPU without x86-64-v3, so the drive follows a host on those repositories, kernel included, and no longer boots an older CPU. See the Disaster Recovery Guide, "Kernel, CPU level and hardware" |
| `package` | string | unset | The das-backup-manager package every unattended recovery-drive session that is given no `--package` also installs, scheduled and GUI ones and both drives of a two-drive run included: an absolute path of letters, digits, `.` `_` `-` `+` `/`, its file named `das-backup-manager-<version>-<arch>.pkg.tar.*`. Only together with `package_sha256`. `config validate` checks the shape, never the file: a session refuses before it takes anything when the file is missing, unreadable or of another sha256. With it set, the `RECOVERY OS` section warns when a drive's copy is older, or newer (unattended sessions then stop at `payload`). Unset, a drive's copy stays as it is. See the Disaster Recovery Guide, "Updating das-backup-manager on a drive" |
| `package_sha256` | string | unset | The sha256 `package` must have: 64 lower-case hex digits, as `sha256sum` prints them |
| `local_docs_dir` | string | the directory beside the config's own, `<config dir>-docs` (`/etc/das-backup-docs`) | Your own filled-in recovery documents (`*.md`, flat: no subdirectories), which `provision` carries to a rebuilt drive and installs at the same path, and every recovery boot then refreshes from the newest backup (`das-recovery-state-sync`). Lists, subvolume tables, filesystem blocks and the device inventory marked for `btrdasd docs refresh` are filled from `config.toml` and the running system (read-only `findmnt`, `btrfs filesystem show`/`df`, `lsblk`; the filesystem blocks need root) by every scheduled backup run (a `target=` filesystem block is read only while its target is already mounted, as it is then; the `devices` inventory only while every target is) (Disaster Recovery Guide, "Lists the configuration keeps current" and the two paragraphs after it). An absolute path of letters, digits, `.` `_` `-` `/`, never inside the config's directory (that directory holds no subdirectory, so it can be versioned as flat files). `setup --upgrade` moves an older install's `<config dir>/docs` here once The three recovery guides are installed as templates under `<prefix>/share/das-backup/docs/`; once this directory exists, `btrdasd docs refresh` renders them into it (see Disaster Recovery Guide, "Your own recovery documents"), so create it to opt in |

Every `role = "mirror"` target is taken to carry its own bootable install under `@`. After btrbk, while the targets are mounted, `backup-run.sh` runs `btrdasd recovery-os status`, which reads that install — never writes to it — and adds a `RECOVERY OS` section to the report: OS name, install date (the first line of its pacman log), last full upgrade, its age in days and what that age is counted from — the last applied upgrade, or the install when there never was one, which reads `never upgraded since install on <date> (<N> days)` once it passes the limit — newest kernel against the host's running kernel, btrfs-progs against the host's, btrbk, das-backup-manager and systemd — and what booting it would start: `Enabled timers` (grouped by unit tree), `btrbk config` (btrbk's default config: present, absent or unreadable) and `btrbk at boot`, whether a unit, timer or cron job enabled in that OS would run btrbk when it boots (`will`, `may` or `no`, with its reasons). A timer only an `Alias=` link names is not listed unless the boot asks for it by that name, or not all of the boot could be read; and a `may` with no btrbk config, which has no `WARNING` row, gives the reason in its own row when a reading budget ran out. Each drive's `etc/fstab` is checked against the drive's own partitions: an entry naming a `LABEL=`, `UUID=`, `PARTUUID=` or `PARTLABEL=` the drive does not have is a `BOOT PROBLEM` row, since that OS's boot would stop there (a relabelled ESP its fstab still names by the old label), and marks the drive as needing attention. A drive whose target sets `esp_partuuid` has its own ESP read too: only when the drive itself lists that PARTUUID (a key naming any other partition — the host's `EFI` copied in by mistake — is refused before anything is mounted), only as the partition the drive's own `lsblk` listing pairs with it by device number (`MAJ:MIN`: a `/dev/disk/by-partuuid` link that resolves to another disk's partition carrying the same PARTUUID, or a mount of one, is refused and never touched), and once another program's idle mount of it is taken down (a dry run, `backup-run.sh --dryrun`, takes down no mount at all: it says what it would unmount and the ESP is not read), the partition is mounted read-only (`ro,nodev,nosuid,noexec,noatime`) at `/run/das-backup/esp/<label>`, shown to be that PARTUUID and that device number, and every `linux`, `initrd`, `efi` and `devicetree` file its `loader/entries/*.conf` name is looked for; each one missing is a `BOOT PROBLEM` row (that entry does not boot), as is an ESP with no entry and no `EFI/Linux/*.efi`. It is then unmounted. One that will not come down keeps what was read, and shows an `ESP mounted` row that marks the drive `WARN` (`its ESP is still mounted`); the job's own unmount then releases it before the targets — `backup-run.sh` and `btrdasd backup run`, the GUI and `recovery-os record` alike, each only when `findmnt` shows that PARTUUID at that directory — and one that stays mounted fails the job like a target left mounted, and means the DAS is not called safe to disconnect. A mount an earlier reading left at that directory is taken down first, by the rule for a target an earlier job left. A drive whose ESP was read shows what was read (`ESP  checked: 2 loader entries, every file they name is there`), so a clean reading is never mistaken for one that did not run. A drive without the key, or whose ESP could not be read, shows `ESP  not checked: <why>`, which is not a warning by itself — except for what is wrong on this machine: another program's mount of that ESP that was not taken down (something holds it, or the unmount failed), a device of its partition that cannot be read, another partition answering to its PARTUUID, or something else mounted where it was looked for. Then the ESP is not read and a `WARNING` row says which it was. With `package` set, a drive whose das-backup-manager is older than the version in the package's file name, as pacman's `vercmp` orders them, has a `WARNING` row naming both; so has one that is newer (unattended sessions will stop at its `payload` step until the config names the newer package), and one that cannot be compared (no `vercmp` or none that answers within 10 s, a file name with no version, a version not read), which is never shown as current. An upgrade counts as applied only if pacman logged `[ALPM] transaction completed` after its `starting full system upgrade` line — the attempt is logged before anything is verified, so an upgrade that failed on an expired keyring is reported as an attempt that did not complete, beside the last applied one. A recovery OS is also `STALE`, whatever this setting, when its last attempt did not complete, when its newest kernel's major.minor series is behind the host's, when its btrfs-progs is older than the host's (compared only when both are plain dotted numbers), or when both its upgrade and install dates, or its kernel, are unknown — and the report says whether that item was absent or could not be read. Unknown is never shown as current. The check is bounded at 900 s; a stalled drive is a `FAIL`, and the run still unmounts and reports. (On the `btrdasd` path below the reading past the bound is told to stop and stops before its next drive, and the drives are unmounted only once it has, so nothing holds them busy when the locks are given back.) A backup started with `btrdasd backup run` or from the GUI does the same for the recovery drives it selected, by the same rule (its report carries the same `Recovery OS` row and section), and `sudo btrdasd recovery-os record [<label>…]` does it with no backup at all (the Recovery drives panel's **Record** button runs the same job for one drive): it takes the backup and maintenance locks, mounts the recovery drives, records them and unmounts them — the way to clear a record a VM session made out of date without waiting for a backup (exit 0 recorded, 1 could not start, 3 a drive did not mount or could not be read or recorded, 75 another job holds a lock). A stale one, or a `will` or `may` (a `WARNING` row, since such a boot could delete or rewrite the received backups on the same partition), marks the operation `WARN`: the report status reads `COMPLETED WITH WARNINGS` and the subject `SUCCESS WITH WARNINGS`, while the run itself is still recorded as a success. The reading is kept in `/var/lib/das-backup/recovery-os.json` (mode 644), so `btrdasd health` shows it between runs; each drive's reading names the filesystem it was read from (`mount_uuid`, null when that could not be told), which `recovery-os-vm.sh` holds to the target's `mount_uuid`. Updating a recovery OS: `docs/DISASTER-RECOVERY-GUIDE.md`, "Keeping the recovery OSes current" — on bare metal, or in the VM below without rebooting the workstation.

## Recovery OS VM (optional)

`cmake --install` also installs these two files; the script, like the backup scripts, runs as root only:

| File | Purpose |
| --- | --- |
| `${prefix}/lib/das-backup/recovery-os-vm.sh` | Lends one `role = "mirror"` recovery drive, whole, to its own libvirt domain `recovery-os-updater-<label>`, boots the drive's own OS there to be updated — at its console, or unattended through its guest agent — and gives the disk back when it powers off (`define`, `session` for one drive or two, `session-end`, `status`, `screenshot`, `console-socket`, `history`, `clean-runs`; `--help` for usage) |
| `${prefix}/lib/das-backup/libvirt/recovery-os-updater.xml` | The template of every drive's domain, the one source of them (`define` renders each with its own name, UUID, NVRAM file and MAC address, derived from its label): UEFI without Secure Boot, the host's CPU passed through (a recovery OS on CachyOS's generic repositories runs on any x86-64 CPU; one switched to the `-v3`, `-v4` or `znver4` repositories needs the real instruction set — see the Disaster Recovery Guide, "Kernel, CPU level and hardware"), 4 vCPUs, 8 GiB, no disk of its own, a virtio NIC with a fixed address on the NAT network `default` with boot order 9 (a session attaches the disk with 1, provision its devices with 1 to 3; libvirt refuses two devices with one order), VNC only on a libvirt-private socket (no network address), a serial console and a guest-agent channel. It carries no session guard: each session defines the domain from it plus that session's guard, and from it alone afterwards |

It needs libvirt with the QEMU/KVM driver running, the UEFI firmware — the pair the XML names when it is installed (`/usr/share/edk2/x64/OVMF_CODE.4m.fd` and `OVMF_VARS.4m.fd`, Arch Linux's `edk2-ovmf`), else the first pair QEMU's firmware descriptors offer (`/usr/share/qemu/firmware/*.json`, one in `/etc/qemu/firmware` replacing the packaged one of its name; read with `jq`) for x86_64 without Secure Boot, code and variables in two raw files, as Debian's `ovmf` and Fedora's `edk2-ovmf` do; `define` refuses when there is none; libvirt creates the VM's own variable store from the variables file at its first start — libvirt's network `default` active (on Arch it needs `dnsmasq` and `iptables-nft`, on Fedora `libvirt-daemon-config-network`; `sudo virsh net-start default && sudo virsh net-autostart default`), and systemd's `systemd-run`, from systemd 254 or later (`--expand-environment=`): the disk holder runs in a transient scope of its own, `das-recovery-os-holder-<label>.scope`, and a session refuses without it. Run everything as root:

```bash
sudo /usr/lib/das-backup/recovery-os-vm.sh define            # once; again after the XML changes
sudo /usr/lib/das-backup/recovery-os-vm.sh session A --dry-run
sudo /usr/lib/das-backup/recovery-os-vm.sh session A
sudo /usr/lib/das-backup/recovery-os-vm.sh session A --unattended            # once A's OS runs its guest agent
sudo /usr/lib/das-backup/recovery-os-vm.sh session A B --unattended --mode parallel
sudo /usr/lib/das-backup/recovery-os-vm.sh session A --unattended --package <path> --package-sha256 <hex>   # das-backup-manager too
```

`define` makes one domain per `role = "mirror"` target and, on a host upgraded from a release with one shared domain, retires `recovery-os-updater` (only when it is shut off with no disk, no guard, no managed-save image and no libvirt snapshots; its NVRAM goes with it). Run it again after upgrading.

A session starts only when the nightly backup run's record (`/var/lib/das-backup/recovery-os.json`) names the filesystem config mounts that drive by (`mount_uuid`, never overridable: a label pointed at another drive, or a filesystem made again, does not inherit the old reading), is at most 8 days old, and is newer than the drive's last session; each session's time is kept in `/var/lib/das-backup/recovery-os-vm-sessions` (root's, mode 644). A record that says btrbk `will` run when that OS boots goes on attended, with a banner telling you to disable it in the session, and is refused `--unattended`; `may` and `no` go on. It boots the OS with the session guard: SMBIOS strings that the recovery OS's systemd, 256 or later, turns into masks of btrbk's units, cron and every unit the record names (each an empty unit plus a never-true condition sorting last), and a bind mount of a btrbk that refuses over every btrbk in the usual bin directories. A session refuses while the domain has a managed-save image (the saved memory of a running recovery OS; never discarded by the script) — so never enable `libvirt-guests.service` or virtqemud's `auto_shutdown_try_save` for this domain. The domain is started paused and afresh (`--force-boot`), and resumed only if its live definition carries the guard; otherwise it is destroyed before it ran — only while one read (`virsh domstats --state --vcpu`) says it is paused and its vCPUs have never run — and nothing boots. The guard reports through the virtio port `org.dasbackup.guard` at every boot and every minute, and every line is judged: a recovery OS whose first boot, or whose boot after a reset (libvirt's reboot event), does not confirm within 15 minutes, or that says NOT engaged, is asked to shut down when its record says `will` or `may` (exit status 6) — again every 20 seconds for up to 10 minutes, never forced; still running then, the session is kept (exit status 3) and forcing it off is left to you. Silence after the guard confirmed is a warning (exit status 5), not a stop: the guard does not depend on its reporter; so is time skipped between two looks (a host suspend, or the script stopped). `status` and `session-end` judge the report too, honouring the resets the session saw (`pending`, then `NOT confirmed`), and `status` counts silence. During a session it holds `/run/das-maintenance.lock`, so a backup or scrub due meanwhile waits, and keeps a record of its disk holder, the definition with its guard and the guard's report in `/run/das-recovery-os-vm/` (root's only); when it ends, the last report and when the domain ran are kept in `/var/lib/das-backup/recovery-os-vm-guard/` (root's only). Before the domain starts, a session routes the VM network's subnet direct, above a VPN exit node (`ip rule add from <subnet of libvirt's default> lookup main priority 5100`), and takes the rule out when the disk is given back. `--unattended` runs the update through the recovery OS's guest agent — only when its record says the agent is installed and starts at boot, never on a `will` record — and stops at the first unexpected result, the recovery OS powered off and the disk given back (exit status 7). Each session that took the lock adds a line to `/var/lib/das-backup/recovery-os-vm-history.jsonl` (`history`, `clean-runs`). The console, from your desktop session: `virt-viewer --connect qemu:///system --attach recovery-os-updater-<label>`; for a program, `console-socket <label> <uid>` offers it through a private one-time socket. What a session guarantees and the first update's steps at the console: `docs/DISASTER-RECOVERY-GUIDE.md`, "In the recovery-os-updater VM".

`btrdasd setup --uninstall-all` removes the two files; the domains and their UEFI variable stores belong to libvirt and stay — remove each with `sudo virsh undefine --nvram recovery-os-updater-<label>`.

## Generated Files

The installer creates the following files (tracked in `/etc/das-backup/.manifest`):

| File | Purpose |
| --- | --- |
| `/etc/das-backup/config.toml` | Master configuration |
| `/etc/btrbk/btrbk.conf` | btrbk snapshot configuration |
| `${prefix}/lib/das-backup/backup-run.sh` | Real production backup orchestrator script, installed flat (same layout `cmake --install` uses — no `scripts/` subdirectory, no wrapper) |
| `${prefix}/lib/das-backup/backup-verify.sh` | Real production drive-verification script, installed flat |
| `${prefix}/lib/das-backup/boot-archive-cleanup.sh` | Real production archive-pruner script, installed flat |
| `/etc/das-backup-units/das-backup.service` | Incremental backup service (systemd) |
| `/etc/das-backup-units/das-backup.timer` | Incremental backup timer (systemd) |
| `/etc/das-backup-units/das-backup-full.service` | Full backup service (systemd) |
| `/etc/das-backup-units/das-backup-full.timer` | Full backup timer (systemd) |
| `/etc/das-backup-units/das-scrub.service` | Scheduled BTRFS scrub service (systemd) — runs `btrdasd scrub run` |
| `/etc/das-backup-units/das-scrub.timer` | Scheduled BTRFS scrub timer (systemd) — `OnCalendar` from `[scrub].on_calendar`, enabled only when `[scrub].enabled = true` |
| `/etc/das-backup-units/das-backup-doctor.service` | Subvolume drift detector service (systemd) — runs `btrdasd doctor --check-drift --email` |
| `/etc/das-backup-units/das-backup-doctor.timer` | Subvolume drift detector timer (systemd) — fixed `Sun 02:00`, always enabled |
| `/etc/das-backup-units/das-recovery-os-update-*.{service,timer}` | The pair the helper writes to schedule an unattended recovery-drive session (no manifest entry); `setup --upgrade` moves a pair an older version left as regular files in `/etc/systemd/system`; `setup --uninstall` removes it |
| `/etc/systemd/system/das-*.{service,timer}` | A link to each unit above, setup's and the recovery-drive schedule's — the name systemd reads it under. The units directory is `<config dir>-units`; an upgrade replaces units an older version wrote here as regular files with these links, in place. Never run `systemctl disable --now` on one: it removes the link while the timer is armed and leaves it `failed`; use `btrdasd schedule disable`, or `systemctl stop` then `btrdasd setup --upgrade` |
| `/etc/udev/rules.d/99-das-backup-udisks-ignore.rules` | udev rule hiding every backup target from udisks2, so no desktop session automounts it — one line per `[[target]]` serial, plus one per `mount_uuid`; and one line per `esp_partuuid` that names that recovery ESP `RECOVERY` in udev, so fwupd never mounts it (the on-disk partition table is untouched). Generated on every init system; `btrdasd setup --check` reads back whether each attached target actually carries the flag and each attached recovery ESP the name |
| `/etc/udev/rules.d/99-das-backup-io-scheduler.rules` | udev rule pinning `[das].io_scheduler` on each target drive (whole disk, matched on `ID_SERIAL_SHORT`, `add\|change`); sorts after a host's `61-*` rotational-disk rule so it wins. One line per distinct `[[target]]` serial. Not generated when `io_scheduler` is empty, and the next `setup --upgrade` removes an earlier one. `btrdasd setup --check` reports it current, STALE or MISSING and reads the scheduler each attached drive runs from sysfs |

`${prefix}` is `[general].install_prefix` (default `/usr/local`, `/usr` on the live system
here). There is no generated credential file and no credential of any kind —
mail submission is unauthenticated to a local relay. No ESP hook file is ever generated.

The backup and scrub services are ordered after `time-sync.target` (retirement and expiry dates depend on a correct clock). For sysvinit/OpenRC systems, cron entries replace systemd units.

**Exit codes of `backup-run.sh`** (what `das-backup.service` and `das-backup-full.service` run), because a failure the next start would meet again must not restart a whole backup every ten minutes:

| Code | Meaning | The unit |
| --- | --- | --- |
| `0` | The run executed and nothing failed — warnings allowed (`COMPLETED WITH WARNINGS`). Also: skipped because another backup holds `/run/das-backup.lock`, or because setup or a configuration edit held it for longer than the 15-minute wait (a WARN on stderr says the backup did not run) | success |
| `3` | The run began its work and something **failed**: btrbk failed for some or all targets (it exits 10 when any one target aborts — one absent drive is enough), any operation failed (`FAILURES DETECTED`), or the run aborted on a target's or a source's state (no primary target, a target that will not mount or holds the wrong filesystem, a stale directory where an absent target mounts, a source that is not the expected filesystem) | **success**, via `SuccessExitStatus=3` |
| `1` | Could not start: config unreadable, `btrdasd` missing, a bad argument, not root, `/run/das-backup.lock` or the maintenance lock unusable (a lock another backup holds is a skip, `0`). Nothing was mounted or sent | **failed** |
| `129` `130` `138` `141` `142` `143` | Stopped by a signal — SIGHUP, SIGINT, SIGUSR1, SIGPIPE, SIGALRM, SIGTERM (`systemctl stop` sends TERM). Recorded as failed once the run holds the maintenance lock (not in a dry run); no report | **failed** |

Without `SuccessExitStatus=3` a run that failed this way left the unit `failed`, and a watchdog that restarts failed units, rate-limited to a few restarts per ten minutes, would not brake it — a limit a ~25-minute backup never reaches, so one absent drive would start a new backup about every ten minutes until it came back. A failure travels by the report, the history and the journal (`status=3`) instead, and is not retried before the next timer fire. A run that aborts before its report — no primary target, a target or source that fails verification — sends a short report instead, subject `ABORTED` (what aborted and why, what was backed up, the targets seen, whether the run is in the history, the log path), and is recorded in the history as failed; neither can change the exit code, and a dry run sends and records nothing. `btrdasd backup run` and GUI backups are not run by these units; the CLI exits 1 for any failure. `sudo btrdasd setup --upgrade` writes the units with this line.

## Verifying the Installation

```bash
# Check installation status
sudo btrdasd setup --check

# Verify the binary
btrdasd --version

# Test database access
btrdasd info --db /var/lib/das-backup/backup-index.db

# Test a manual walk (if backup target is mounted)
btrdasd walk /mnt/backup-target

# Check systemd timers
systemctl list-timers das-backup*
```
