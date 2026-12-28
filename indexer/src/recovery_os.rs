//! The independent operating systems on the recovery drives, and how far they
//! have fallen behind the host (bd DAS-Backup-Manager-xd3).
//!
//! Each `role = "mirror"` target carries its own bootable install under `@` on
//! the same filesystem that receives the backups. It is the system to boot
//! when the host cannot, so it must be able to mount and `btrfs receive` what
//! the host's current kernel and btrfs-progs wrote — and it must still be able
//! to update itself (an old keyring cannot). This module reads that install
//! **read-only** and says when it is stale, and when booting it would run
//! btrbk (bd DAS-Backup-Manager-1yg). It never writes under the root it
//! inspects — not even an access time: every open is `O_NOATIME`, and a link
//! is never followed or read on a mount that would record the access, as that
//! updates the link's atime (one read resolves inside the root, never to the
//! HOST's files). Both were seen moving the `@` subvolume's generation on a
//! real filesystem before they were closed.
//!
//! An item that cannot be read is `None` plus a `problems` entry, and an
//! unknown upgrade date or kernel is stale — never a fabricated age.
//!
//! Updating one happens with that OS booted, never from the host: the
//! [`hold_disk`] submodule keeps the host's hands off the drive while the
//! recovery-os-updater VM has it (bd DAS-Backup-Manager-7wb).

pub mod hold_disk;
pub mod lines;
pub mod panel;
mod schedule;
pub mod session;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::caldate::{date_of, day_number};
use crate::config::{Config, TargetRole};
use crate::fsutil::CommandRunner;
use crate::holders::safe;

/// Where `btrdasd recovery-os status --state-file` keeps the last reading of
/// each drive, so `btrdasd health` can show it between runs.
pub const RECOVERY_OS_STATE_PATH: &str = "/var/lib/das-backup/recovery-os.json";

/// The packages whose installed versions are read from the recovery OS.
pub const WATCHED_PACKAGES: [&str; 4] = [
    "btrfs-progs",
    "btrbk",
    "linux-cachyos",
    "das-backup-manager",
];

const UPGRADE_MARKER: &str = "starting full system upgrade";
/// What the unattended session's upgrade step (`scripts/recovery-os-vm.sh`)
/// adds to that OS's pacman log when `pacman -Syu` ended well with nothing to
/// upgrade, which pacman itself logs like an attempt that failed.
const NOTHING_TO_UPGRADE: &str = "[DAS] full system upgrade: nothing to do";
const OS_RELEASE: &str = "etc/os-release";
/// Where `os-release(5)` says to look when `etc/os-release` is absent; on
/// Arch-family systems `etc/os-release` is a symlink to it, which is not
/// followed (see `resolve_in_root`).
const OS_RELEASE_FALLBACK: &str = "usr/lib/os-release";
const MODULES: &str = "usr/lib/modules";
const PACMAN_LOG: &str = "var/log/pacman.log";
const PACMAN_LOCAL: &str = "var/lib/pacman/local";
/// Where btrbk looks for its configuration, in its own order (btrbk 0.32's
/// `@config_src`), relative to the root: `btrbk run` uses the first that
/// exists, and with neither it stops with an error before doing anything.
const BTRBK_CONFIGS: [&str; 2] = ["etc/btrbk.conf", "etc/btrbk/btrbk.conf"];
/// What a reading holds before it is taken: unknown, never "none".
const NOT_READ: &str = "not read";
/// The QEMU guest agent: its package, its unit, and the udev rule through
/// which Arch starts that unit (the unit has an empty `[Install]`, so it is
/// never "enabled" by a link: `systemctl is-enabled` says `static`, and the
/// rule pulls it in when the agent's virtio port appears).
const GUEST_AGENT_PACKAGE: &str = "qemu-guest-agent";
const GUEST_AGENT_UNIT: &str = "qemu-guest-agent.service";
const GUEST_AGENT_RULE: &str = "99-qemu-guest-agent.rules";

/// What was read from one recovery OS root.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecoveryOs {
    /// `PRETTY_NAME`, else `NAME`, from `etc/os-release`.
    pub os_name: Option<String>,
    /// `YYYY-MM-DD` of the last full system upgrade that was APPLIED: a
    /// `starting full system upgrade` line in pacman's log followed by
    /// `[ALPM] transaction completed` before the next invocation starts, or by
    /// the unattended session's own line that there was nothing to upgrade.
    pub last_full_upgrade_applied: Option<String>,
    /// `YYYY-MM-DD` of the last `starting full system upgrade` line, applied
    /// or not. pacman logs it before resolving, downloading or checking
    /// signatures, so an upgrade that failed (an expired keyring) or was
    /// answered "n" still stamps it.
    pub last_full_upgrade_attempted: Option<String>,
    /// Whether that last attempt is the applied one.
    pub last_attempt_completed: bool,
    /// `YYYY-MM-DD` of the first line of pacman's log: when the OS was
    /// installed (pacman's first entry is the `pacman -b /mnt/...` of the
    /// install). `None` when the log was not read or its first line carries
    /// no date. It is a log's age, so a rotated log would make it the date
    /// of the rotation; pacman's log is not rotated on these installs.
    pub installed: Option<String>,
    /// Whether `var/log/pacman.log` was read. When false, `problems` says why
    /// if it was unreadable; with no problem for it, it is absent.
    pub log_read: bool,
    /// Whether `usr/lib/modules` was listed, with the same absent/unreadable
    /// split as `log_read`.
    pub modules_read: bool,
    /// Directory names under `usr/lib/modules`, sorted.
    pub kernels: Vec<String>,
    /// Name → version for the [`WATCHED_PACKAGES`] that are installed.
    pub packages: BTreeMap<String, String>,
    /// Whether pacman's database could be listed. When false, a package
    /// missing from `packages` is unknown, not "not installed".
    pub packages_read: bool,
    /// The version of the `systemd` package, as pacman has it: the boot
    /// reading below follows systemd's rules, which change between versions
    /// (bd DAS-Backup-Manager-mrx5). `None` when it could not be read, and in
    /// a record made before it was kept; a version without the field ignores
    /// it, so the schema version stays.
    #[serde(default)]
    pub systemd_version: Option<String>,
    /// The units enabled in this OS, by name. A record of schema
    /// version 2 has none of the three readings below; it loads with each
    /// one "not read", which is unknown, never "none".
    #[serde(default)]
    pub enabled_units: EnabledUnits,
    /// The configuration btrbk would read by default if it ran in this OS.
    #[serde(default)]
    pub btrbk_config: BtrbkConfig,
    /// Whether booting this OS would run btrbk, as read from it. Stored with
    /// the facts, unlike the staleness verdict: it depends on nothing but
    /// this OS, so it cannot go stale between readings.
    #[serde(default)]
    pub btrbk_at_boot: BtrbkAtBoot,
    /// Whether this OS runs the QEMU guest agent when booted in the update VM
    /// (bd DAS-Backup-Manager-8249): `recovery-os-vm.sh session --unattended`
    /// is allowed only when it is installed and starts at boot. A record of
    /// schema version 3 or older has none; it loads "not read" — unknown,
    /// never "not installed".
    #[serde(default)]
    pub guest_agent: GuestAgent,
    /// Every item that is there but could not be read, as
    /// `<path relative to root>: <why>`. An absent item is not a problem: it
    /// is recorded by the `*_read` flags, the `None`s and the `Absent`s alone.
    pub problems: Vec<String>,
}

/// The units enabled in a recovery OS: every name in the dependency
/// directories (`<unit>.wants/`, `.requires/`, `.upholds/`) of its persistent
/// unit trees ([`boot::UNIT_TREES`]) — `etc/systemd/system`, where `systemctl
/// enable` puts its links, `usr/lib/systemd/system`, where packages enable
/// their own, and the others — and every unit an `Alias=` link directly in
/// `etc/systemd/system` names, as `display-manager.service` names the display
/// manager (bd DAS-Backup-Manager-7a3p), except a timer the boot does not ask
/// for, which that link does not start (bd DAS-Backup-Manager-eg4j.38; kept
/// when not all of the boot was read). A unit reached by an alias has its
/// own name here. Links are read as the boot reading reads them (only where
/// that leaves no access time); an alias whose link is not read keeps its
/// name, and one directly in `etc/systemd/system` is then not listed.
///
/// Stored as `{"state": "listed", "units": [{"name": ..., "dirs": [...]}]}`
/// or `{"state": "unreadable", "reason": "..."}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EnabledUnits {
    /// Every dependency directory of every tree there was listed (a tree that
    /// is not there enables nothing): the units by name, sorted, each once.
    Listed { units: Vec<EnabledUnit> },
    /// A tree or a dependency directory is there and could not be listed
    /// (permissions, I/O, a symlink): which units are enabled is unknown,
    /// never "none".
    Unreadable { reason: String },
}

/// Not read is unknown: the cautious default, never "none".
impl Default for EnabledUnits {
    fn default() -> Self {
        Self::Unreadable {
            reason: NOT_READ.to_string(),
        }
    }
}

/// One enabled unit, and where it is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnabledUnit {
    pub name: String,
    /// The dependency directories that name it, relative to the root
    /// (`etc/systemd/system/timers.target.wants`), highest tree first; the
    /// tree itself, `etc/systemd/system`, for an alias link there, which
    /// enables the unit without starting it.
    pub dirs: Vec<String>,
}

/// Whether booting a recovery OS — on bare metal or in the update VM — would
/// run btrbk, and why.
///
/// Stored as `{"verdict": "will"|"may"|"no", "reasons": [...], "runners":
/// [...]}`. A driver keys on `verdict` alone and prints `reasons`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BtrbkAtBoot {
    pub verdict: BootVerdict,
    /// What the verdict rests on: for `will` each run whose config is
    /// present, for `may` each thing that could not be told, for `no` each
    /// run that would stop for want of a config (none when nothing runs
    /// btrbk).
    pub reasons: Vec<String>,
    /// Every enabled unit or cron file found running btrbk, whatever its
    /// config.
    pub runners: Vec<BtrbkRunner>,
}

/// Not read is "may": a record with no reading must never read as safe to
/// boot. This default is what makes a version-2 record load cautiously.
impl Default for BtrbkAtBoot {
    fn default() -> Self {
        Self {
            verdict: BootVerdict::May,
            reasons: vec![NOT_READ.to_string()],
            runners: Vec::new(),
        }
    }
}

/// `will`: something enabled runs btrbk and its config is there. `may`:
/// something could not be told. `no`: ruled out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BootVerdict {
    Will,
    May,
    No,
}

/// Something enabled whose command runs btrbk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BtrbkRunner {
    /// The unit, or the cron file (`etc/cron.d/backup`), whose command runs
    /// btrbk.
    pub source: String,
    /// What starts it: the unit that pulls it in, or the timer, path or
    /// socket unit that starts it, or the cron daemon's unit; `None` for a
    /// unit enabled itself.
    pub via: Option<String>,
    /// The script, named by an absolute path in its command and read one
    /// level deep, whose line runs btrbk; `None` when the command itself
    /// does. Missing from records written before scripts were read.
    #[serde(default)]
    pub script: Option<String>,
    /// When it runs once that OS is up.
    pub when: String,
    /// The `-c`/`--config` it passes, as written; `None` when it leaves btrbk
    /// to find its default config.
    pub config: Option<String>,
    /// Whether the config it would use exists; `None` when that could not be
    /// told.
    pub config_present: Option<bool>,
}

/// The configuration btrbk would read if it ran in a recovery OS: the first
/// of `/etc/btrbk.conf` and `/etc/btrbk/btrbk.conf` that exists.
///
/// Stored in the state file as
/// `{"state": "present", "path": "/etc/btrbk/btrbk.conf", "size_bytes": N}`,
/// `{"state": "absent"}` or `{"state": "unreadable", "reason": "..."}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BtrbkConfig {
    /// It exists: its path as that OS sees it, and its size in bytes.
    Present { path: String, size_bytes: u64 },
    /// Neither exists, so `btrbk run` would stop before doing anything.
    Absent,
    /// The one btrbk would look at first is there and could not be checked
    /// (a symlink, not a regular file, a permission): unknown.
    Unreadable { reason: String },
}

/// Not read is unknown: the cautious default, never "absent".
impl Default for BtrbkConfig {
    fn default() -> Self {
        Self::Unreadable {
            reason: NOT_READ.to_string(),
        }
    }
}

/// Whether the QEMU guest agent runs in a recovery OS once it boots.
///
/// Stored as `{"state": "read", "installed": bool, "enabled": bool, "why":
/// "..."}` or `{"state": "unreadable", "reason": "..."}`. `enabled` is true
/// only when `installed` is: the package's unit file is there, nothing in
/// `etc` overrides it or its udev rule, and either the unit is enabled by a
/// link or the package's udev rule starts it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum GuestAgent {
    /// Read: `why` says what decided `enabled`.
    Read {
        installed: bool,
        enabled: bool,
        why: String,
    },
    /// Something that decides it could not be read: unknown, never "no".
    Unreadable { reason: String },
}

/// Not read is unknown: the cautious default, never "not installed".
impl Default for GuestAgent {
    fn default() -> Self {
        Self::Unreadable {
            reason: NOT_READ.to_string(),
        }
    }
}

impl GuestAgent {
    /// Installed and started at boot: what an unattended session needs.
    pub fn runs_at_boot(&self) -> bool {
        matches!(
            self,
            Self::Read {
                installed: true,
                enabled: true,
                ..
            }
        )
    }
}

/// Why an item could not be read: it is not there, or it is there and
/// could not be read (permissions, I/O, a symlink, a FIFO).
#[derive(Debug, Clone, PartialEq)]
enum ReadErr {
    Absent,
    Unreadable(String),
}

/// `rel` under `root`, refusing every symlink on the way. Following a link
/// updates the link's own access time — a write no open flag prevents — and
/// refusing links also means no path can lead out of the root. Each component
/// is checked with `lstat`, which writes nothing; a `..` or absolute component
/// is refused. A component that does not exist makes the item absent.
fn resolve_in_root(root: &Path, rel: &str) -> Result<PathBuf, ReadErr> {
    let mut path = root.to_path_buf();
    for component in Path::new(rel).components() {
        let Component::Normal(name) = component else {
            return Err(ReadErr::Unreadable(format!(
                "{rel}: not a plain relative path"
            )));
        };
        path.push(name);
        let meta = fs::symlink_metadata(&path).map_err(|e| io_error(rel, &e))?;
        if meta.file_type().is_symlink() {
            return Err(ReadErr::Unreadable(format!(
                "{rel}: {} is a symlink, not followed",
                path.display()
            )));
        }
    }
    Ok(path)
}

/// `NotFound` is absent; anything else is unreadable, said by [`open_error`].
fn io_error(rel: &str, e: &std::io::Error) -> ReadErr {
    if e.kind() == std::io::ErrorKind::NotFound {
        ReadErr::Absent
    } else {
        ReadErr::Unreadable(open_error(rel, e))
    }
}

/// Why an open failed, said the way a reader can act on. `EPERM` from
/// `O_NOATIME` means "not the owner and not root": the read would have had to
/// update access times — a write to the recovery OS — so it is refused.
fn open_error(rel: &str, e: &std::io::Error) -> String {
    if e.raw_os_error() == Some(libc::EPERM) {
        format!("{rel}: cannot be read without updating its access time (run as root)")
    } else {
        format!("{rel}: {e}")
    }
}

/// Open flags for a file: no access-time update, never through a symlink
/// (defence in depth behind `resolve_in_root`, against a link swapped in
/// after its check), and never blocking — a FIFO swapped in after the `lstat`
/// that would have refused it opens at once instead of waiting for a writer,
/// and its `fstat` then refuses it ([`open_regular`]).
///
/// The flags are single, distinct bits, so `+` is `|` here (asserted below).
/// It is written `+` because a mutation test cannot tell `|` from `^` on
/// disjoint bits — the same number — while every mutation of `+` changes it.
const FILE_FLAGS: i32 = libc::O_NOATIME + libc::O_NOFOLLOW + libc::O_NONBLOCK;
/// The same for a directory, which must be one: `O_DIRECTORY` refuses
/// anything else before it is opened, so it cannot block either.
const DIR_FLAGS: i32 = libc::O_NOATIME + libc::O_NOFOLLOW + libc::O_DIRECTORY;
const _: () = assert!(
    libc::O_NOATIME & libc::O_NOFOLLOW == 0
        && libc::O_NOATIME & libc::O_DIRECTORY == 0
        && libc::O_NOFOLLOW & libc::O_DIRECTORY == 0
        && libc::O_NONBLOCK & (libc::O_NOATIME | libc::O_NOFOLLOW) == 0
);

/// Open read-only with `flags` ([`FILE_FLAGS`] or [`DIR_FLAGS`]). Every read
/// here goes through this: an atime update is a metadata write that moves
/// the recovery OS subvolume's generation.
fn open_noatime(path: &Path, flags: i32) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
}

fn not_a_file(rel: &str) -> ReadErr {
    ReadErr::Unreadable(format!("{rel}: not a regular file"))
}

/// Open a regular file under `root` for reading. A FIFO or a device in its
/// place is refused twice: by its `lstat` before the open, so it is never
/// opened, and by [`open_regular`] after it, for one swapped in between.
fn open_in_root(root: &Path, rel: &str) -> Result<fs::File, ReadErr> {
    let path = resolve_in_root(root, rel)?;
    if !fs::symlink_metadata(&path)
        .map_err(|e| io_error(rel, &e))?
        .is_file()
    {
        return Err(not_a_file(rel));
    }
    open_regular(&path, rel)
}

/// Open `path` with [`FILE_FLAGS`], which cannot block, and keep it only if
/// the descriptor's own `fstat` says it is a regular file.
fn open_regular(path: &Path, rel: &str) -> Result<fs::File, ReadErr> {
    let file = open_noatime(path, FILE_FLAGS).map_err(|e| io_error(rel, &e))?;
    if file.metadata().map_err(|e| io_error(rel, &e))?.is_file() {
        Ok(file)
    } else {
        Err(not_a_file(rel))
    }
}

/// The flags (`statvfs.f_flag`) of the mount that holds an open directory,
/// `None` when they cannot be had: what [`records_access`] decides by. A
/// seam, so tests choose the mount.
type MountFlags = fn(&fs::File) -> Option<libc::c_ulong>;

/// The real [`MountFlags`]: `fstatvfs`.
fn mount_flags(dir: &fs::File) -> Option<libc::c_ulong> {
    use std::os::fd::AsRawFd;
    // SAFETY: an all-zero statvfs is a valid value; fstatvfs only writes it.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` is open for the call, and `st` is a valid statvfs.
    if unsafe { libc::fstatvfs(dir.as_raw_fd(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_flag)
}

/// Whether a read on a mount with these flags would record an access time,
/// so that reading a link there — which `readlinkat` does, and no flag
/// prevents — is a write. False only on a mount that is `noatime` or
/// read-only: there the kernel's atime path returns before it writes
/// anything (fs/inode.c: `atime_needs_update` on `MNT_NOATIME` and
/// `IS_NOATIME`, `touch_atime` on a read-only mount). `nodiratime` spares
/// directories only, not a link. Unknown flags count as recording.
/// Production qualifies: every DAS target is mounted with
/// `[das].mount_opts`, which carries `noatime`.
fn records_access(flags: Option<libc::c_ulong>) -> bool {
    flags.is_none_or(|f| (f & libc::ST_NOATIME) == 0 && (f & libc::ST_RDONLY) == 0)
}

/// The target of the symlink `name` in the open directory `dir`. The caller
/// asks [`records_access`] first: `readlinkat` updates the link's access
/// time on any mount that records one.
fn read_link_at(dir: &fs::File, name: &str) -> std::io::Result<String> {
    use std::os::fd::AsRawFd;
    let name = std::ffi::CString::new(name)?;
    let mut buf = vec![0u8; 4097];
    // SAFETY: `dir` is open, `name` is NUL-terminated, and `buf` has room
    // for `buf.len()` bytes, which is all readlinkat writes.
    let n = unsafe {
        libc::readlinkat(
            dir.as_raw_fd(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    let n = usize::try_from(n).map_err(|_| std::io::Error::last_os_error())?;
    if n == buf.len() {
        return Err(std::io::Error::other("a target longer than 4096 bytes"));
    }
    buf.truncate(n);
    String::from_utf8(buf).map_err(|_| std::io::Error::other("a target that is not UTF-8"))
}

/// Read a regular file under `root` ([`open_in_root`]).
fn read_in_root(root: &Path, rel: &str) -> Result<String, ReadErr> {
    let mut bytes = Vec::new();
    open_in_root(root, rel)?
        .read_to_end(&mut bytes)
        .map_err(|e| ReadErr::Unreadable(format!("{rel}: {e}")))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The entry names of a directory, read through a descriptor opened with
/// `O_NOATIME` (`std::fs::read_dir` takes no open flags, and `readdir`
/// updates a directory's atime like `read` does a file's).
fn dir_names_noatime(path: &Path) -> std::io::Result<Vec<String>> {
    dir_entries_noatime(path).map(|v| v.into_iter().map(|(name, _)| name).collect())
}

/// [`dir_names_noatime`] with each entry's `d_type` as `readdir` gave it.
fn dir_entries_noatime(path: &Path) -> std::io::Result<Vec<(String, u8)>> {
    use std::os::fd::IntoRawFd;
    let fd = open_noatime(path, DIR_FLAGS)?.into_raw_fd();
    // SAFETY: `fd` is an open directory descriptor this function owns; on
    // success `fdopendir` takes ownership of it and `closedir` releases both.
    let dirp = unsafe { libc::fdopendir(fd) };
    if dirp.is_null() {
        let e = std::io::Error::last_os_error();
        // SAFETY: fdopendir failed, so `fd` is still ours to close.
        unsafe { libc::close(fd) };
        return Err(e);
    }
    let mut names = Vec::new();
    let result = loop {
        // SAFETY: errno is thread-local; clearing it is the only way to tell
        // the end of the directory from an error when readdir returns NULL.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: `dirp` is a valid, open DIR stream until closedir below.
        let ent = unsafe { libc::readdir(dirp) };
        if ent.is_null() {
            let e = std::io::Error::last_os_error();
            break if e.raw_os_error() == Some(0) {
                Ok(())
            } else {
                Err(e)
            };
        }
        // SAFETY: `ent` is non-null and points at a dirent whose d_name is
        // NUL-terminated, valid until the next readdir on this stream.
        let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        let name = name.to_string_lossy();
        if name != "." && name != ".." {
            // SAFETY: as for d_name above.
            names.push((name.into_owned(), unsafe { (*ent).d_type }));
        }
    };
    // SAFETY: `dirp` came from fdopendir and is closed exactly once.
    unsafe { libc::closedir(dirp) };
    result.map(|()| names)
}

/// Whether a listed entry is a directory: by its `d_type`, which costs no
/// read of the entry's inode, and by `lstat` only where the filesystem left
/// it `DT_UNKNOWN`. A symlink is never one (bd kbzr: one `lstat` per entry
/// was thousands of cold seeks on a recovery drive's pacman database).
fn listed_dir(d_type: u8, lstat_is_dir: impl FnOnce() -> bool) -> bool {
    match d_type {
        libc::DT_DIR => true,
        libc::DT_UNKNOWN => lstat_is_dir(),
        _ => false,
    }
}

/// The names of the subdirectories of a directory under `root`, sorted.
fn list_in_root(root: &Path, rel: &str) -> Result<Vec<String>, ReadErr> {
    let path = resolve_in_root(root, rel)?;
    let mut names: Vec<String> = dir_entries_noatime(&path)
        .map_err(|e| io_error(rel, &e))?
        .into_iter()
        // lstat: a stat would follow a symlinked entry and touch its atime.
        .filter(|(n, t)| {
            listed_dir(*t, || {
                fs::symlink_metadata(path.join(n)).is_ok_and(|m| m.is_dir())
            })
        })
        .map(|(n, _)| n)
        .collect();
    names.sort();
    Ok(names)
}

mod boot;
pub mod esp;

/// The `WARNING` line for an OS whose boot would, or may, run btrbk —
/// [`RecoveryOs::btrbk_at_boot`], read by [`inspect`] — or `None` when that
/// is ruled out. A warning is not a staleness reason; see
/// [`Assessment::warnings`].
///
/// Its first words tell it from the other warnings ([`warning_kinds`]).
///
/// A "may" beside no btrbk config at all ([`BtrbkConfig::Absent`]) is no
/// warning: `btrbk run` stops before doing anything without one, the same
/// rule `recovery-os-install.sh verify` accepts a rebuild by (bd
/// DAS-Backup-Manager-eg4j.8). Every mkinitcpio OS reads "may" from
/// `mkinitcpio-generate-shutdown-ramfs.service`, so without this the nightly
/// warned about every recovery drive, every night (bd
/// DAS-Backup-Manager-eg4j.17). A config present or unknown, and any "will",
/// still warn; the RECOVERY OS section still shows the verdict and the config.
pub fn boot_warning(os: &RecoveryOs) -> Option<String> {
    let at_boot = &os.btrbk_at_boot;
    let (verb, check) = match at_boot.verdict {
        BootVerdict::No => return None,
        BootVerdict::May if os.btrbk_config == BtrbkConfig::Absent => return None,
        BootVerdict::Will => ("will", "its config"),
        BootVerdict::May => ("may", "what it starts at boot and its btrbk config"),
    };
    Some(format!(
        "btrbk {verb} run when this OS boots — {}: check {check} before booting it, on bare \
         metal or in the update VM",
        at_boot.reasons.join("; ")
    ))
}

/// The warning that a drive's ESP was not read, another program's mount of it
/// not having been taken down. `check_recovery_os` in `scripts/backup-run.sh` knows it by its
/// first words, and `tests/test_recovery_os.sh` reads this line for it.
const ESP_NOT_READ_WARNING: &str =
    "the ESP was not read: another program's mount of it was not taken down (see the ESP row)";

/// The warning for a "not read" ESP's text, when what stopped the reading is a
/// finding about this machine; `None` for a missing setting and the like,
/// which the `ESP` row alone says (bd DAS-Backup-Manager-eg4j.22).
fn esp_warning(why: &str) -> Option<&'static str> {
    use crate::mount::{
        ESP_CLONED, ESP_DEVICE_UNKNOWN, ESP_DEVICE_UNREAD, ESP_NOT_TAKEN_DOWN, ESP_OTHER_MOUNT,
    };
    [
        (ESP_NOT_TAKEN_DOWN, ESP_NOT_READ_WARNING),
        (
            ESP_DEVICE_UNKNOWN,
            "the ESP was not read: another program has it mounted and its device could not be \
             read (see the ESP row)",
        ),
        (
            ESP_DEVICE_UNREAD,
            "the ESP was not read: its device could not be read (see the ESP row)",
        ),
        (
            ESP_CLONED,
            "the ESP was not read: another partition carries its PARTUUID (see the ESP row)",
        ),
        (
            ESP_OTHER_MOUNT,
            "the ESP was not read: something else is mounted where it was looked for (see the \
             ESP row)",
        ),
    ]
    .into_iter()
    .find_map(|(marker, warning)| why.contains(marker).then_some(warning))
}

/// One reason per kind of warning among `warnings`, for the one-line detail
/// of a run: a boot warning's names btrbk, the ESP's names the ESP, and one of
/// neither kind points at its row (bd DAS-Backup-Manager-eg4j.22).
fn warning_kinds<'a>(warnings: impl Iterator<Item = &'a String>) -> Vec<&'static str> {
    let (mut boot, mut esp, mut other) = (false, false, false);
    for w in warnings {
        if ["btrbk will run ", "btrbk may run "]
            .iter()
            .any(|p| w.starts_with(p))
        {
            boot = true;
        } else if w.starts_with("the ESP was not read") {
            esp = true;
        } else {
            other = true;
        }
    }
    [
        (boot, "btrbk may run at boot"),
        (esp, "its ESP was not read: see the ESP row"),
        (other, "it has a warning: see WARNING"),
    ]
    .into_iter()
    .filter_map(|(found, why)| found.then_some(why))
    .collect()
}

fn unquote(v: &str) -> &str {
    let v = v.trim();
    for q in ['"', '\''] {
        if let Some(inner) = v.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            return inner;
        }
    }
    v
}

fn parse_os_release(text: &str) -> Option<String> {
    let field = |key: &str| {
        text.lines()
            .filter_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(unquote)
            .find(|v| !v.is_empty())
            .map(String::from)
    };
    field("PRETTY_NAME").or_else(|| field("NAME"))
}

/// What pacman's log says about full system upgrades.
#[derive(Debug, Default, PartialEq)]
struct Upgrades {
    installed: Option<String>,
    applied: Option<String>,
    attempted: Option<String>,
    last_completed: bool,
}

/// The `YYYY-MM-DD` a pacman log line is stamped with: `[YYYY-MM-DDTHH:…]`
/// (older logs `[YYYY-MM-DD HH:MM]`), or `None`.
fn line_date(line: &str) -> Option<String> {
    let date = line.strip_prefix('[')?.get(..10)?;
    day_number(date).map(|_| date.to_string())
}

/// The install date is the first line's: pacman's first entry on an install
/// is its `pacman -b /mnt/...` from the live ISO. A first line without a date
/// gives none; a later line's date is never taken for it.
///
/// An attempt is a `starting full system upgrade` line; it was applied if
/// `[ALPM] transaction completed` follows before the next invocation starts
/// (pacman logs `Running '…'` at the start of every invocation) or the next
/// `starting` line, or the session's own [`NOTHING_TO_UPGRADE`]. A marker whose date does not parse is never taken, and
/// closes the window so a later completion is not credited to an earlier one.
fn parse_upgrades(log: &str) -> Upgrades {
    let mut u = Upgrades {
        installed: log.lines().next().and_then(line_date),
        ..Upgrades::default()
    };
    let mut open: Option<String> = None;
    for line in log.lines() {
        if line.contains(UPGRADE_MARKER) {
            open = line_date(line);
            if let Some(date) = &open {
                u.attempted = Some(date.clone());
                u.last_completed = false;
            }
        } else if line.contains("[PACMAN] Running ") || line.contains("[PACMAN] starting ") {
            open = None;
        } else if (line.contains("[ALPM] transaction completed")
            || line.contains(NOTHING_TO_UPGRADE))
            && let Some(date) = open.take()
        {
            u.applied = Some(date);
            u.last_completed = true;
        }
    }
    u
}

/// `(%NAME%, %VERSION%)` from a pacman `desc` file.
fn parse_desc(text: &str) -> Option<(String, String)> {
    let field = |key: &str| {
        let mut lines = text.lines();
        lines.find(|l| *l == key)?;
        lines.next().filter(|v| !v.is_empty()).map(String::from)
    };
    Some((field("%NAME%")?, field("%VERSION%")?))
}

/// The package a pacman local database entry is, by its directory name, as
/// libalpm reads it (`_alpm_splitname`): `name-pkgver-pkgrel`, split at the
/// last two hyphens, none of the three empty. `None` is an entry libalpm
/// would skip as invalid.
fn pacman_entry_name(entry: &str) -> Option<&str> {
    let (rest, rel) = entry.rsplit_once('-')?;
    let (name, ver) = rest.rsplit_once('-')?;
    (!name.is_empty() && !ver.is_empty() && !rel.is_empty()).then_some(name)
}

/// Read a recovery OS root (`<mount>/@`). Pure reads; see the module doc.
/// An absent item is left `None`/unread; an unreadable one is also listed in
/// `problems`.
pub fn inspect(root: &Path) -> RecoveryOs {
    inspect_with(root, mount_flags)
}

/// [`inspect`], reading a link only where `probe` says that records nothing.
fn inspect_with(root: &Path, probe: MountFlags) -> RecoveryOs {
    inspect_with_fs(root, probe, None)
}

/// [`inspect_with`] of a root that is a subvolume of the filesystem `fs_uuid`
/// mounted at the root's parent: what the OS's fstab mounts from that same
/// filesystem is read from its sibling subvolumes
/// ([`boot::read_with_fs`], bd DAS-Backup-Manager-3nb).
fn inspect_with_fs(root: &Path, probe: MountFlags, fs_uuid: Option<&str>) -> RecoveryOs {
    let mut os = RecoveryOs::default();
    let unreadable = |e: ReadErr, problems: &mut Vec<String>| {
        if let ReadErr::Unreadable(why) = e {
            problems.push(why);
        }
    };
    match read_in_root(root, OS_RELEASE)
        .or_else(|first| read_in_root(root, OS_RELEASE_FALLBACK).map_err(|second| [first, second]))
    {
        Ok(text) => os.os_name = parse_os_release(&text),
        Err(both) => both
            .into_iter()
            .for_each(|e| unreadable(e, &mut os.problems)),
    }
    match list_in_root(root, MODULES) {
        Ok(names) => {
            os.modules_read = true;
            os.kernels = names;
        }
        Err(e) => unreadable(e, &mut os.problems),
    }
    match read_in_root(root, PACMAN_LOG) {
        Ok(text) => {
            let u = parse_upgrades(&text);
            os.log_read = true;
            os.installed = u.installed;
            os.last_full_upgrade_applied = u.applied;
            os.last_full_upgrade_attempted = u.attempted;
            os.last_attempt_completed = u.last_completed;
        }
        Err(e) => unreadable(e, &mut os.problems),
    }
    // Whether the guest agent's package is in the database: None when that
    // cannot be told (the database not listed, the agent's own entry
    // unreadable, or an entry pacman cannot name, which might be the agent's).
    // Entries are named by their directory, as pacman names them
    // ([`pacman_entry_name`]); only a watched package's desc is opened, so a
    // database of thousands of packages costs a handful of reads (bd kbzr).
    let mut agent_installed: Option<bool> = None;
    match list_in_root(root, PACMAN_LOCAL) {
        Ok(entries) => {
            os.packages_read = true;
            let mut seen = Some(false);
            for entry in entries {
                let Some(dir_name) = pacman_entry_name(&entry) else {
                    seen = None;
                    os.problems.push(format!(
                        "{PACMAN_LOCAL}/{entry}: not a name-version-release entry"
                    ));
                    continue;
                };
                let agent = dir_name == GUEST_AGENT_PACKAGE;
                let systemd = dir_name == "systemd";
                if !agent && !systemd && !WATCHED_PACKAGES.contains(&dir_name) {
                    continue;
                }
                let rel = format!("{PACMAN_LOCAL}/{entry}/desc");
                let problem = match read_in_root(root, &rel) {
                    Ok(text) => match parse_desc(&text) {
                        Some((name, version)) if name == dir_name => {
                            if agent {
                                seen = seen.map(|_| true);
                            } else if systemd {
                                os.systemd_version = Some(version);
                            } else {
                                os.packages.insert(name, version);
                            }
                            continue;
                        }
                        Some((name, _)) => format!(
                            "{rel}: names {name}, not {dir_name} (pacman's database is inconsistent)"
                        ),
                        None => format!("{rel}: no %NAME% and %VERSION%"),
                    },
                    // An entry without its desc is a damaged database, not
                    // an absent package.
                    Err(ReadErr::Absent) => format!("{rel}: absent"),
                    Err(ReadErr::Unreadable(why)) => why,
                };
                if agent {
                    seen = None;
                }
                os.problems.push(problem);
            }
            agent_installed = seen;
        }
        Err(e) => unreadable(e, &mut os.problems),
    }
    let boot = boot::read_with_fs(root, probe, fs_uuid);
    os.guest_agent = guest_agent_in(root, agent_installed, &boot.units);
    os.enabled_units = boot.units;
    os.btrbk_config = boot.config;
    os.btrbk_at_boot = boot.at_boot;
    os.problems.extend(boot.problems);
    os
}

/// What is at `rel` under `root`, without following a link at its end:
/// `None` when nothing is there. A link on the way to it, or an `lstat` that
/// fails for any reason but "not there", is unreadable.
fn lstat_in_root(root: &Path, rel: &str) -> Result<Option<fs::FileType>, ReadErr> {
    let path = Path::new(rel);
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(ReadErr::Unreadable(format!(
            "{rel}: not a plain relative path"
        )));
    };
    let dir = match resolve_in_root(root, &parent.to_string_lossy()) {
        Ok(dir) => dir,
        Err(ReadErr::Absent) => return Ok(None),
        Err(e) => return Err(e),
    };
    match fs::symlink_metadata(dir.join(name)) {
        Ok(meta) => Ok(Some(meta.file_type())),
        Err(e) => match io_error(rel, &e) {
            ReadErr::Absent => Ok(None),
            other => Err(other),
        },
    }
}

/// Whether the guest agent runs when this OS boots ([`GuestAgent`]):
/// `installed` from pacman's database (`None`: not known), `units` the
/// enabled units read from the same root. Anything in `etc` in the place of
/// its unit or its rule -- a mask (a link to /dev/null) or a replacement --
/// counts as "not enabled": the cautious answer, since a replacement is not
/// the unit this was written for.
fn guest_agent_in(root: &Path, installed: Option<bool>, units: &EnabledUnits) -> GuestAgent {
    let unreadable = |e: ReadErr| GuestAgent::Unreadable {
        reason: match e {
            ReadErr::Absent => "absent".to_string(),
            ReadErr::Unreadable(why) => why,
        },
    };
    let read = |enabled: bool, why: String| GuestAgent::Read {
        installed: true,
        enabled,
        why,
    };
    match installed {
        None => {
            return GuestAgent::Unreadable {
                reason: "pacman's database could not be read in full".to_string(),
            };
        }
        Some(false) => {
            return GuestAgent::Read {
                installed: false,
                enabled: false,
                why: format!("{GUEST_AGENT_PACKAGE} is not installed"),
            };
        }
        Some(true) => {}
    }
    let etc_unit = format!("etc/systemd/system/{GUEST_AGENT_UNIT}");
    match lstat_in_root(root, &etc_unit) {
        Ok(Some(_)) => {
            return read(
                false,
                format!("{etc_unit} masks or replaces the package's unit"),
            );
        }
        Ok(None) => {}
        Err(e) => return unreadable(e),
    }
    let lib_unit = format!("usr/lib/systemd/system/{GUEST_AGENT_UNIT}");
    match lstat_in_root(root, &lib_unit) {
        Ok(Some(t)) if t.is_file() => {}
        Ok(_) => return read(false, format!("{lib_unit} is not there as a file")),
        Err(e) => return unreadable(e),
    }
    if let EnabledUnits::Listed { units } = units
        && let Some(u) = units.iter().find(|u| u.name == GUEST_AGENT_UNIT)
    {
        // An alias link names it and starts nothing: only a dependency
        // directory does.
        let starts: Vec<&str> = u
            .dirs
            .iter()
            .map(String::as_str)
            .filter(|dir| boot::is_dependency_dir(dir))
            .collect();
        if !starts.is_empty() {
            return read(true, format!("enabled in {}", starts.join(", ")));
        }
    }
    let etc_rule = format!("etc/udev/rules.d/{GUEST_AGENT_RULE}");
    match lstat_in_root(root, &etc_rule) {
        Ok(Some(_)) => {
            return read(
                false,
                format!("{etc_rule} masks or replaces the rule that starts it"),
            );
        }
        Ok(None) => {}
        Err(e) => return unreadable(e),
    }
    let lib_rule = format!("usr/lib/udev/rules.d/{GUEST_AGENT_RULE}");
    match lstat_in_root(root, &lib_rule) {
        Ok(Some(t)) if t.is_file() => read(
            true,
            format!("started by {lib_rule} when the agent's virtio port appears"),
        ),
        Ok(_) => read(
            false,
            format!("not enabled, and {lib_rule}, which would start it, is not there as a file"),
        ),
        Err(e) => unreadable(e),
    }
}

/// The leading numeric `major.minor[.patch]` of a kernel release, or `None`.
fn kernel_numbers(version: &str) -> Option<(u64, u64, u64)> {
    let head: String = version
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let mut parts = head.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

/// `(major, minor)` of a kernel release such as `6.12.1-1-cachyos`.
pub fn kernel_series(version: &str) -> Option<(u64, u64)> {
    kernel_numbers(version).map(|(major, minor, _)| (major, minor))
}

/// The highest-numbered kernel; names that are not a version are ignored.
pub fn newest_kernel(kernels: &[String]) -> Option<&String> {
    kernels
        .iter()
        .filter_map(|k| kernel_numbers(k).map(|n| (n, k)))
        .max_by_key(|(n, _)| *n)
        .map(|(_, k)| k)
}

/// The host's running kernel and installed btrfs-progs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostVersions {
    pub kernel: Option<String>,
    pub btrfs_progs: Option<String>,
}

fn stdout_of(runner: &dyn CommandRunner, cmd: &mut Command) -> Option<String> {
    let out = runner.output(cmd).ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `uname -r` and `pacman -Q btrfs-progs`, through `runner`.
pub fn host_versions_with(runner: &dyn CommandRunner) -> HostVersions {
    let kernel = stdout_of(runner, Command::new("uname").arg("-r")).filter(|k| !k.is_empty());
    let btrfs_progs = stdout_of(runner, Command::new("pacman").args(["-Q", "btrfs-progs"]))
        .and_then(|line| {
            let mut fields = line.split_whitespace();
            (fields.next() == Some("btrfs-progs"))
                .then(|| fields.next().map(String::from))
                .flatten()
        });
    HostVersions {
        kernel,
        btrfs_progs,
    }
}

/// [`host_versions_with`] on this host.
pub fn host_versions() -> HostVersions {
    host_versions_with(&crate::fsutil::SystemRunner)
}

/// The upstream part of a pacman version (`6.10` of `6.10-1`) as numbers,
/// or `None` when it is not purely dotted numerics (an epoch, `rc`, a git
/// suffix). pacman's own `vercmp` handles those; this does not try to.
fn dotted_numbers(version: &str) -> Option<Vec<u64>> {
    let upstream = version.split_once('-').map_or(version, |(u, _)| u);
    upstream.split('.').map(|p| p.parse().ok()).collect()
}

/// Whether the recovery OS's btrfs-progs is older than the host's: `None`
/// (no verdict) unless both are known and both are dotted numerics. The
/// pkgrel is not compared. Missing components count as 0 (`6.10` = `6.10.0`).
fn btrfs_progs_older(recovery: Option<&str>, host: Option<&str>) -> Option<bool> {
    let (mut r, mut h) = (dotted_numbers(recovery?)?, dotted_numbers(host?)?);
    let len = r.len().max(h.len());
    r.resize(len, 0);
    h.resize(len, 0);
    Some(r < h)
}

/// This project's own package: in no repository, so no upgrade of a drive's OS
/// reaches the drive's copy of it (bd DAS-Backup-Manager-eg4j.31).
const OWN_PACKAGE: &str = "das-backup-manager";

/// Whether `version` is a full pacman version, `[epoch:]pkgver-pkgrel`: one
/// hyphen, both parts there, and starting as none of `vercmp`'s options does.
fn is_full_version(version: &str) -> bool {
    version.starts_with(|c: char| c.is_ascii_alphanumeric())
        && version
            .split_once('-')
            .is_some_and(|(ver, rel)| !ver.is_empty() && !rel.is_empty() && !rel.contains('-'))
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | ':' | '~' | '-'))
}

/// The version in the file name of a das-backup-manager package,
/// `das-backup-manager-<pkgver>-<pkgrel>-<arch>.pkg.tar.<suffix>`; `None` for
/// any other name (another package, a split package, a signature).
fn package_file_version(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next()?;
    let (stem, suffix) = name.split_once(".pkg.tar.")?;
    let (version, arch) = stem
        .strip_prefix(OWN_PACKAGE)?
        .strip_prefix('-')?
        .rsplit_once('-')?;
    let word = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (word(suffix) && word(arch) && is_full_version(version)).then_some(version)
}

/// How long `vercmp` is given to answer, and how long after that it is killed.
const VERCMP_TIMEOUT_SECS: &str = "10";
const VERCMP_KILL_AFTER_SECS: &str = "5";

/// How version `a` stands to `b` by pacman's own rule, the `vercmp` program
/// through `runner`, bounded by `timeout`; an error says why there is no
/// answer.
fn order_by_vercmp(runner: &dyn CommandRunner, a: &str, b: &str) -> Result<Ordering, String> {
    let out = runner
        .output(Command::new("timeout").args([
            "-k",
            VERCMP_KILL_AFTER_SECS,
            VERCMP_TIMEOUT_SECS,
            "vercmp",
            a,
            b,
        ]))
        .map_err(|e| format!("vercmp: {e}"))?;
    // 124: ended by timeout; 137: it had to be killed.
    if matches!(out.status.code(), Some(124 | 137)) {
        return Err(format!(
            "vercmp did not answer within {VERCMP_TIMEOUT_SECS} s"
        ));
    }
    if !out.status.success() {
        return Err(format!("vercmp failed ({})", out.status));
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<i64>()
        .map(|order| order.cmp(&0))
        .map_err(|_| "vercmp gave no answer".to_string())
}

/// The warning that a drive's das-backup-manager is older than `package`
/// (`[recovery_os].package`), newer than it (an unattended session then stops
/// at its `payload` step, bd DAS-Backup-Manager-eg4j.43), or cannot be
/// compared with it — said, never taken for current. `None` when the drive's
/// is that version (bd DAS-Backup-Manager-eg4j.32).
fn package_warning(runner: &dyn CommandRunner, os: &RecoveryOs, package: &str) -> Option<String> {
    let have = package_text(os, OWN_PACKAGE);
    let want = package_file_version(package);
    let compared = match want {
        None => Err(format!(
            "its file name is not {OWN_PACKAGE}-<version>-<arch>.pkg.tar.*"
        )),
        Some(_) if !is_full_version(&have) => {
            Err("the drive's is not a version pacman gives".to_string())
        }
        Some(want) => order_by_vercmp(runner, &have, want),
    };
    let configured = want.unwrap_or(package);
    match compared {
        Ok(Ordering::Equal) => None,
        Ok(Ordering::Greater) => Some(format!(
            "{OWN_PACKAGE} {have} on this drive is newer than the configured package's {configured}: \
             unattended update sessions will stop at the payload step until [recovery_os].package \
             names {have} or newer"
        )),
        Ok(Ordering::Less) => Some(format!(
            "{OWN_PACKAGE} {have} on this drive is older than the configured package's {configured}: \
             an unattended update session installs it"
        )),
        Err(why) => Some(format!(
            "{OWN_PACKAGE} {have} on this drive cannot be compared with the configured package's \
             {configured}: {why}"
        )),
    }
}

/// Add [`package_warning`] to a drive's reading when `cfg` names a package.
/// Part of a reading, not of [`assess`]: it runs a program, and `assess` is
/// run again on stored facts by `health`, the doctor and the GUI's panel.
pub fn warn_of_older_package(cfg: &Config, entry: &mut DriveEntry) {
    if let Some(package) = &cfg.recovery_os.package
        && let DriveReport::Inspected { os, assessment } = &mut entry.report
    {
        assessment
            .warnings
            .extend(package_warning(&crate::fsutil::SystemRunner, os, package));
    }
}

/// What an age is counted from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgeBasis {
    /// The last applied full upgrade.
    LastAppliedUpgrade,
    /// The install, when no full upgrade was ever applied.
    Install,
}

/// The verdict on one recovery OS.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Assessment {
    /// Whole days since the last applied full upgrade, else since the
    /// install; `None` when neither is known.
    pub age_days: Option<i64>,
    /// What `age_days` counts from; `None` exactly when it is `None`.
    pub age_basis: Option<AgeBasis>,
    pub stale: bool,
    /// Why it is stale; empty exactly when it is current.
    pub reasons: Vec<String>,
    /// What to look at whatever its age: a [`boot_warning`]; that its ESP was
    /// not read because another program holds it; and, from a reading with a
    /// package configured, that its das-backup-manager is older or newer than that, or
    /// cannot be compared ([`warn_of_older_package`]). A warning does not make
    /// it stale.
    pub warnings: Vec<String>,
    /// What would stop that OS's boot: an `etc/fstab` entry naming a
    /// partition this drive does not have ([`fstab_problems`]; bd
    /// DAS-Backup-Manager-ac82 — drive B's fstab named the ESP by its old
    /// label after a relabel, and its boot stopped in emergency mode).
    #[serde(default)]
    pub boot_problems: Vec<String>,
    /// Why its fstab could not be checked against the drive, when it could
    /// not; shown, never a problem by itself.
    #[serde(default)]
    pub fstab_unchecked: Option<String>,
    /// The `ESP` row: what reading the drive's own ESP for the files its
    /// loader entries name found ([`esp::Findings::summary`]; what is missing
    /// is in `boot_problems`), or `not checked: <why>` — no `esp_partuuid`,
    /// a PARTUUID the drive does not list, a mount that failed (bd
    /// DAS-Backup-Manager-sp78.20). Never a problem by itself; `None` when the
    /// reading had no way to look.
    #[serde(default)]
    pub esp: Option<String>,
    /// Why the drive's ESP is still mounted after it was read, when it could
    /// not be taken down (bd DAS-Backup-Manager-s5jv.2): a WARN — it holds
    /// the drive — never a boot problem.
    #[serde(default)]
    pub esp_left_mounted: Option<String>,
}

impl Assessment {
    /// Stale, or carrying a warning: what `recovery-os` exits 1 for, and
    /// what the backup run marks WARN.
    pub fn needs_attention(&self) -> bool {
        self.stale
            || !self.warnings.is_empty()
            || !self.boot_problems.is_empty()
            || self.esp_left_mounted.is_some()
    }
}

/// The problem recorded for `rel`, if it was unreadable.
fn problem_for<'a>(os: &'a RecoveryOs, rel: &str) -> Option<&'a str> {
    os.problems
        .iter()
        .map(String::as_str)
        .find(|p| p.strip_prefix(rel).is_some_and(|r| r.starts_with(": ")))
}

/// Why an item was not read: it could not be (`<unreadable>: could not read
/// <path>: <why>`), or it is not there (`<absent>: <path> is absent`).
fn unread(os: &RecoveryOs, rel: &str, unreadable: &str, absent: &str) -> String {
    match problem_for(os, rel) {
        Some(why) => format!("{unreadable}: could not read {why}"),
        None => format!("{absent}: {rel} is absent"),
    }
}

/// Whole days from `date` (what it is the date `of`) to `today`, or why
/// there is no age: the date is after today, or today does not parse. One day
/// after is age 0, not a wrong clock: the drive's OS wrote it in its own time
/// zone, which may be ahead of this host's (bd DAS-Backup-Manager-eg4j.44).
fn age_since(of: &str, date: &str, today: &str) -> Result<i64, String> {
    match (day_number(today), day_number(date)) {
        (Some(t), Some(d)) if d == t + 1 => Ok(0),
        (Some(t), Some(d)) if t < d => Err(format!(
            "{of} {date} is after today ({today}) — check the clock"
        )),
        (Some(t), Some(d)) => Ok(t - d),
        _ => Err("age unknown: today's date is unreadable".to_string()),
    }
}

/// Stale when the last APPLIED full upgrade — or, when none ever was, the
/// install — is older than `max_age_days`, unknown, or dated after tomorrow;
/// when a later attempt did not complete; when the newest kernel's series is
/// behind the host's, or either kernel is unknown; or when btrfs-progs is
/// older than the host's (when both versions can be compared). Unknown is
/// never current: the point is to nag.
pub fn assess(os: &RecoveryOs, host: &HostVersions, today: &str, max_age_days: u32) -> Assessment {
    let mut reasons = Vec::new();
    let mut age = None;
    let applied = os.last_full_upgrade_applied.as_deref();
    let attempted = os.last_full_upgrade_attempted.as_deref();
    let installed = os.installed.as_deref();
    let limit = i64::from(max_age_days);
    match applied {
        _ if !os.log_read => reasons.push(unread(
            os,
            PACMAN_LOG,
            "last upgrade unknown",
            "last upgrade unknown",
        )),
        Some(date) => match age_since("last full upgrade", date, today) {
            Ok(n) => {
                age = Some((n, AgeBasis::LastAppliedUpgrade));
                if n > limit {
                    reasons.push(format!(
                        "last full upgrade {n} days ago (limit {max_age_days})"
                    ));
                }
            }
            Err(why) => reasons.push(why),
        },
        None => {
            if let Some(date) = installed {
                match age_since("install", date, today) {
                    Ok(n) => {
                        age = Some((n, AgeBasis::Install));
                        if attempted.is_none() && n > limit {
                            reasons.push(format!(
                                "never upgraded since install on {date} ({})",
                                days(n)
                            ));
                        }
                    }
                    Err(why) => reasons.push(why),
                }
            }
            match (installed, attempted) {
                (Some(i), Some(a)) => reasons.push(format!(
                    "install {i}, never completed an upgrade; last attempt {a} did not complete"
                )),
                (None, Some(a)) => reasons.push(format!(
                    "no full system upgrade ever completed (last attempt {a})"
                )),
                (None, None) => {
                    reasons.push(format!("no full system upgrade recorded in {PACMAN_LOG}"))
                }
                (Some(_), None) => {}
            }
        }
    }
    if let (Some(done), Some(tried), false) = (applied, attempted, os.last_attempt_completed) {
        reasons.push(format!(
            "last upgrade attempt {tried} did not complete; last applied {done}"
        ));
    }
    let host_series = host.kernel.as_deref().and_then(kernel_series);
    match (newest_kernel(&os.kernels), host_series) {
        (None, _) if !os.modules_read => {
            reasons.push(unread(os, MODULES, "kernels unknown", "no kernel found"))
        }
        (None, _) if os.kernels.is_empty() => reasons.push("no kernel found".to_string()),
        (None, _) => reasons.push(format!(
            "kernel version unknown ({})",
            os.kernels.join(", ")
        )),
        (Some(_), None) => reasons.push("host kernel unknown, kernels not compared".to_string()),
        (Some(k), Some((hmaj, hmin))) => {
            if let Some((maj, min)) = kernel_series(k)
                && (maj, min) < (hmaj, hmin)
            {
                reasons.push(format!(
                    "kernel series {maj}.{min} ({k}) is behind the host's {hmaj}.{hmin}"
                ));
            }
        }
    }
    let progs = os.packages.get("btrfs-progs").map(String::as_str);
    if btrfs_progs_older(progs, host.btrfs_progs.as_deref()) == Some(true) {
        reasons.push(format!(
            "btrfs-progs {} is older than the host's {}",
            or_unknown(progs),
            or_unknown(host.btrfs_progs.as_deref())
        ));
    }
    Assessment {
        age_days: age.map(|(n, _)| n),
        age_basis: age.map(|(_, basis)| basis),
        stale: !reasons.is_empty(),
        reasons,
        warnings: boot_warning(os).into_iter().collect(),
        // Filled in by the reading, which knows the drive ([`fstab_problems`]).
        boot_problems: Vec::new(),
        fstab_unchecked: None,
        esp: None,
        esp_left_mounted: None,
    }
}

/// What became of one recovery drive.
#[derive(Debug, Clone, PartialEq)]
pub enum DriveReport {
    /// The target is not mounted, so its OS was not looked at.
    NotMounted,
    /// The target is mounted but its OS root could not be read at all.
    Unreadable(String),
    /// What was read, boxed so the other variants stay small.
    Inspected {
        os: Box<RecoveryOs>,
        assessment: Assessment,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct DriveEntry {
    pub label: String,
    /// The OS root that was (or would have been) read.
    pub root: PathBuf,
    /// The UUID of the filesystem the reading was made of: what `findmnt`
    /// said was mounted at the target's mount point, asked before the reading
    /// and again after it, and kept only when both answers name the same
    /// filesystem. `None` when that cannot be told, for a drive that was not
    /// read, and for `inspect`, whose root is no target's.
    pub mount_uuid: Option<String>,
    pub report: DriveReport,
}

/// Inspect and assess the OS at `root`, or say why it cannot be read at all.
/// A root that is itself a symlink is refused: everything under its target
/// would pass the containment check, so a link to `/` would make the host
/// look like the recovery OS.
fn read_drive(
    root: &Path,
    fs_uuid: Option<&str>,
    host: &HostVersions,
    today: &str,
    max_age_days: u32,
) -> Result<(RecoveryOs, Assessment), String> {
    if root.is_symlink() {
        return Err(format!("{} is a symlink, not the OS root", root.display()));
    }
    if !root.is_dir() {
        return Err(format!("{} is not a directory", root.display()));
    }
    let os = inspect_with_fs(root, mount_flags, fs_uuid);
    let assessment = assess(&os, host, today, max_age_days);
    Ok((os, assessment))
}

/// `read_drive` as a report entry; an unreadable root is
/// [`DriveReport::Unreadable`].
pub fn inspect_drive(
    label: &str,
    root: &Path,
    host: &HostVersions,
    today: &str,
    max_age_days: u32,
) -> DriveEntry {
    inspect_drive_on(label, root, None, host, today, max_age_days)
}

/// [`inspect_drive`] of a root that is the `@` subvolume of the filesystem
/// `fs_uuid`, as `findmnt` named it for the mount point the root is under:
/// what that OS's fstab mounts from the same filesystem is read, not
/// unknown (bd DAS-Backup-Manager-3nb). `None` reads the root alone.
pub fn inspect_drive_on(
    label: &str,
    root: &Path,
    fs_uuid: Option<&str>,
    host: &HostVersions,
    today: &str,
    max_age_days: u32,
) -> DriveEntry {
    let report = match read_drive(root, fs_uuid, host, today, max_age_days) {
        Ok((os, assessment)) => DriveReport::Inspected {
            os: Box::new(os),
            assessment,
        },
        Err(why) => DriveReport::Unreadable(why),
    };
    DriveEntry {
        label: label.to_string(),
        root: root.to_path_buf(),
        mount_uuid: None,
        report,
    }
}

/// The partitions of a recovery drive by every name an fstab can give them
/// (`LABEL=`, `UUID=`, `PARTUUID=`, `PARTLABEL=`), or why they could not be
/// listed; `None` when the caller has no way to look (a test's fixture).
pub type DriveIds = dyn Fn(&Path) -> Option<Result<BTreeSet<String>, String>>;

/// What a recovery drive's own ESP says about its boot: the files its
/// loader entries name that it lacks, or why it could not be read. Handed
/// the target and the drive's partitions ([`DriveIds`]), or why they could
/// not be listed; `None` when the caller has no way to look (a test's
/// fixture). [`check_esp`] on this machine (bd DAS-Backup-Manager-sp78.20).
pub type EspCheck = dyn Fn(
    &crate::config::Target,
    Result<&BTreeSet<String>, &str>,
) -> Option<Result<esp::Findings, String>>;

/// [`EspCheck`] on this machine: the target's ESP mounted read-only by
/// [`crate::mount::read_recovery_esp`] and read by [`esp::read_loader`].
pub fn check_esp(
    target: &crate::config::Target,
    ids: Result<&BTreeSet<String>, &str>,
) -> Option<Result<esp::Findings, String>> {
    check_esp_with(target, ids, false)
}

/// [`check_esp`] for a dry run when `report_only` (`recovery-os status
/// --report-only`, review N2): another program's mount of the ESP is said,
/// never taken down, and the ESP then not read.
pub fn check_esp_with(
    target: &crate::config::Target,
    ids: Result<&BTreeSet<String>, &str>,
    report_only: bool,
) -> Option<Result<esp::Findings, String>> {
    Some(match ids {
        // Unlisted partitions cannot show the key names this drive's ESP.
        Err(why) if target.esp_partuuid.is_some() => {
            Err(format!("the drive's partitions could not be listed: {why}"))
        }
        Err(_) => Err("no `esp_partuuid` is configured for this target".into()),
        Ok(ids) => esp_findings(crate::mount::read_recovery_esp(
            target,
            ids,
            report_only,
            &esp::read_loader,
        )),
    })
}

/// A reading of the ESP as the `ESP` row reads it: what was found, with why
/// the ESP is still mounted when it could not be taken down after (bd
/// DAS-Backup-Manager-s5jv.2).
fn esp_findings(reading: crate::mount::EspReading<esp::Findings>) -> Result<esp::Findings, String> {
    match (reading.read, reading.left_mounted) {
        (Ok(found), left_mounted) => Ok(esp::Findings {
            left_mounted,
            ..found
        }),
        // Not read and not taken down: said in one line, and the job's own
        // unmount releases it.
        (Err(why), Some(left)) => Err(format!("{why}; {left}")),
        (Err(why), None) => Err(why),
    }
}

/// That OS's `etc/fstab`, read as the boot record reads its inputs.
fn read_fstab(root: &Path) -> Result<Option<String>, String> {
    boot::read_fstab(root, mount_flags)
}

/// The `etc/fstab` entries naming a partition by `LABEL=`, `UUID=`,
/// `PARTUUID=` or `PARTLABEL=` that `ids` (this drive's partitions) does not
/// have: such a boot stops in emergency mode, or with a dead loader, as
/// drive B's did after its ESP was relabelled (bd DAS-Backup-Manager-ac82).
/// A device path, a memory filesystem and a `nofail` entry (the boot goes on
/// without it) are not judged. Values are compared as libmount reads them:
/// quotes dropped, `\040` a space, UUIDs in any case.
pub fn fstab_problems(fstab: &str, ids: &BTreeSet<String>) -> Vec<String> {
    let mut problems = Vec::new();
    for line in fstab.lines() {
        let mut fields = line.split_whitespace();
        let Some(spec) = fields.next() else { continue };
        if spec.starts_with('#') {
            continue;
        }
        let point = fields.next().unwrap_or("?");
        let options = fields.nth(1).unwrap_or("");
        let Some((key, value)) = spec.split_once('=') else {
            continue;
        };
        if !["LABEL", "UUID", "PARTUUID", "PARTLABEL"].contains(&key)
            || options.split(',').any(|o| o == "nofail")
        {
            continue;
        }
        let value = value.trim_matches('"').replace("\\040", " ");
        let found = ids.iter().any(|id| {
            id.split_once('=').is_some_and(|(k, v)| {
                k == key
                    && if key.ends_with("UUID") {
                        v.eq_ignore_ascii_case(&value)
                    } else {
                        v == value
                    }
            })
        });
        if !found {
            problems.push(format!(
                "etc/fstab mounts {point} from {spec}, which no partition of this drive has: \
                 its boot stops in emergency mode"
            ));
        }
    }
    problems
}

/// [`DriveIds`] on this machine: the disk under the filesystem mounted at
/// `mount` (`findmnt`, then `lsblk`'s parent), and every name `lsblk` gives
/// its partitions. Read only.
pub fn drive_partition_ids(mount: &Path) -> Option<Result<BTreeSet<String>, String>> {
    let run = |args: &[&str]| -> Result<String, String> {
        let out = std::process::Command::new(args[0])
            .args(&args[1..])
            .output()
            .map_err(|e| format!("{}: {e}", args[0]))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(format!("{} exited with {}", args.join(" "), out.status))
        }
    };
    Some(drive_partition_ids_with(mount, &run))
}

/// [`drive_partition_ids`]'s reading, with `run` answering each command (its
/// stdout, or why it failed): `findmnt` names the device mounted at `mount`,
/// `lsblk` its parent disk, and `lsblk` again every name that disk's
/// partitions carry. These names are what the ESP check's PARTUUID must be
/// among before anything is mounted (bd DAS-Backup-Manager-sp78.20), so each
/// step that cannot answer is an error, never an empty set.
fn drive_partition_ids_with(
    mount: &Path,
    run: &dyn Fn(&[&str]) -> Result<String, String>,
) -> Result<BTreeSet<String>, String> {
    let mount = mount.to_str().ok_or("the mount path is not UTF-8")?;
    let source = run(&["findmnt", "-n", "-o", "SOURCE", "--target", mount])?;
    // A btrfs subvolume mount reads `/dev/sdX2[/@]`.
    let dev = source.trim().split('[').next().unwrap_or("").to_string();
    if dev.is_empty() {
        return Err(format!("no device is mounted at {mount}"));
    }
    let disk = run(&["lsblk", "-n", "-d", "-o", "PKNAME", &dev])?;
    let disk = disk.trim();
    if disk.is_empty() {
        return Err(format!("{dev} has no parent disk"));
    }
    let listed = run(&[
        "lsblk",
        "-n",
        "-P",
        "-o",
        "LABEL,UUID,PARTUUID,PARTLABEL,MAJ:MIN",
        &format!("/dev/{disk}"),
    ])?;
    let ids = partition_ids(&listed);
    if ids.is_empty() {
        return Err(format!("lsblk named no partition of /dev/{disk}"));
    }
    Ok(ids)
}

/// The key of the id pairing a partition's PARTUUID with its block device
/// number: `PARTUUID-DEV=<partuuid>@<major>:<minor>` (review B1, bd
/// DAS-Backup-Manager-eg4j.19). [`fstab_problems`] never matches it (it
/// knows only `LABEL`, `UUID`, `PARTUUID` and `PARTLABEL`).
pub const PARTUUID_DEV: &str = "PARTUUID-DEV";

/// The names in `lsblk -P -o LABEL,UUID,PARTUUID,PARTLABEL,MAJ:MIN` output,
/// each as an fstab would write it (`LABEL=x`); an empty value is no name.
/// The device number is no name of its own: it is only paired with the
/// line's PARTUUID ([`PARTUUID_DEV`]), so the ESP reading can tell the
/// drive's partition from another disk's that carries the same PARTUUID.
fn partition_ids(listed: &str) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for line in listed.lines() {
        let (mut partuuid, mut dev) = (None, None);
        for pair in line.split("\" ") {
            let pair = pair.trim().trim_end_matches('"');
            if let Some((key, value)) = pair.split_once("=\"")
                && !value.is_empty()
            {
                match key {
                    // Some util-linux releases spell it MAJ_MIN under -P.
                    "MAJ:MIN" | "MAJ_MIN" => dev = Some(value),
                    _ => {
                        if key == "PARTUUID" {
                            partuuid = Some(value);
                        }
                        ids.insert(format!("{key}={value}"));
                    }
                }
            }
        }
        if let (Some(pu), Some(dev)) = (partuuid, dev) {
            ids.insert(format!("{PARTUUID_DEV}={pu}@{dev}"));
        }
    }
    ids
}

/// The UUID of the filesystem mounted at `mount`, read as the write guard
/// reads it ([`crate::mount::filesystem_uuid_at`]); `None` when it cannot be
/// told.
pub fn mounted_uuid(mount: &Path) -> Option<String> {
    crate::mount::filesystem_uuid_at(mount.to_str()?)
}

/// The OS root of a recovery drive mounted at `mount`.
pub fn os_root(mount: &str) -> PathBuf {
    Path::new(mount).join("@")
}

/// Every `role = "mirror"` target, in config order: inspected when it is a
/// mountpoint, [`DriveReport::NotMounted`] otherwise. `fs_uuid` names the
/// filesystem mounted at a mount point ([`mounted_uuid`]); it is asked before
/// and after each reading ([`DriveEntry::mount_uuid`]).
pub fn status_with(
    cfg: &Config,
    host: &HostVersions,
    today: &str,
    is_mounted: &dyn Fn(&Path) -> bool,
    fs_uuid: &dyn Fn(&Path) -> Option<String>,
) -> Vec<DriveEntry> {
    status_noting(
        cfg,
        host,
        today,
        is_mounted,
        fs_uuid,
        &|_| None,
        &mut |_| {},
    )
}

/// [`status_with`], handing `note` a line before each mounted drive is read
/// (`reading <label> at <root>`) and one after (`read <label> in <N.N> s`):
/// a bound that stops the read still leaves the drive it was on (bd kbzr).
pub fn status_noting(
    cfg: &Config,
    host: &HostVersions,
    today: &str,
    is_mounted: &dyn Fn(&Path) -> bool,
    fs_uuid: &dyn Fn(&Path) -> Option<String>,
    drive_ids: &DriveIds,
    note: &mut dyn FnMut(String),
) -> Vec<DriveEntry> {
    status_noting_until(
        cfg,
        host,
        today,
        is_mounted,
        fs_uuid,
        drive_ids,
        &|_, _| None,
        note,
        &|| false,
    )
}

/// [`status_noting`], asking `stop` before each drive: once it answers true
/// no further drive is read, and the drives read so far are returned
/// ([`record_within`] discards them; bd DAS-Backup-Manager-ay0n). Each drive
/// whose partitions were listed also has its ESP read by `esp`, inside its
/// reading, so a stop never leaves it mounted.
#[allow(clippy::too_many_arguments)]
pub fn status_noting_until(
    cfg: &Config,
    host: &HostVersions,
    today: &str,
    is_mounted: &dyn Fn(&Path) -> bool,
    fs_uuid: &dyn Fn(&Path) -> Option<String>,
    drive_ids: &DriveIds,
    esp: &EspCheck,
    note: &mut dyn FnMut(String),
    stop: &dyn Fn() -> bool,
) -> Vec<DriveEntry> {
    let max = cfg.recovery_os.max_age_days;
    cfg.targets
        .iter()
        .filter(|t| t.role == TargetRole::Mirror)
        .take_while(|_| !stop())
        .map(|t| {
            let root = os_root(&t.mount);
            let mount = Path::new(&t.mount);
            if is_mounted(mount) {
                note(format!("reading {} at {}", t.label, root.display()));
                let started = std::time::Instant::now();
                let before = fs_uuid(mount);
                let mut entry =
                    inspect_drive_on(&t.label, &root, before.as_deref(), host, today, max);
                warn_of_older_package(cfg, &mut entry);
                if let DriveReport::Inspected { assessment, .. } = &mut entry.report
                    && let Some(ids) = drive_ids(mount)
                {
                    match &ids {
                        Ok(ids) => match read_fstab(&root) {
                            Ok(Some(text)) => assessment.boot_problems = fstab_problems(&text, ids),
                            Ok(None) => {}
                            Err(why) => assessment.fstab_unchecked = Some(why),
                        },
                        Err(why) => assessment.fstab_unchecked = Some(why.clone()),
                    }
                    // The partitions are the disk under whatever is mounted
                    // there: a target named by its filesystem has its ESP read
                    // only once that filesystem is shown to be it (bd
                    // DAS-Backup-Manager-sp78.21).
                    let not_it = t
                        .mount_uuid
                        .as_deref()
                        .and_then(|want| match before.as_deref() {
                            Some(got) if got.eq_ignore_ascii_case(want) => None,
                            Some(got) => Some(format!(
                                "{} holds filesystem {got}, not this target's {want}",
                                mount.display()
                            )),
                            None => Some(format!(
                                "the filesystem at {} could not be told to be this target's {want}",
                                mount.display()
                            )),
                        });
                    let asked = match not_it {
                        Some(why) => Some(Err(why)),
                        None => esp(t, ids.as_ref().map_err(String::as_str)),
                    };
                    match asked {
                        Some(Ok(found)) => {
                            assessment.esp = Some(found.summary());
                            assessment.boot_problems.extend(found.problems);
                            assessment.esp_left_mounted = found.left_mounted;
                        }
                        Some(Err(why)) => {
                            // What stopped the reading may be a finding, a
                            // WARNING (bd DAS-Backup-Manager-eg4j.19); a key
                            // not configured stays a said row.
                            assessment
                                .warnings
                                .extend(esp_warning(&why).map(String::from));
                            assessment.esp = Some(format!("not checked: {why}"));
                        }
                        None => {}
                    }
                }
                let after = fs_uuid(mount);
                note(format!(
                    "read {} in {:.1} s",
                    t.label,
                    started.elapsed().as_secs_f64()
                ));
                entry.mount_uuid = before.filter(|b| after.as_ref() == Some(b));
                entry
            } else {
                DriveEntry {
                    label: t.label.clone(),
                    root,
                    mount_uuid: None,
                    report: DriveReport::NotMounted,
                }
            }
        })
        .collect()
}

/// 2 if any mounted drive's root was unreadable, else 1 if any needs
/// attention — stale, or carrying a warning — else 0.
pub fn exit_code(entries: &[DriveEntry]) -> i32 {
    entries
        .iter()
        .map(|e| match &e.report {
            DriveReport::Unreadable(_) => 2,
            DriveReport::Inspected { assessment, .. } if assessment.needs_attention() => 1,
            _ => 0,
        })
        .max()
        .unwrap_or(0)
}

fn or_unknown(v: Option<&str>) -> &str {
    v.unwrap_or("unknown")
}

fn days(n: i64) -> String {
    if n == 1 {
        "1 day".to_string()
    } else {
        format!("{n} days")
    }
}

/// The enabled timers' names, each once.
fn timer_names(units: &[EnabledUnit]) -> impl Iterator<Item = &EnabledUnit> {
    units.iter().filter(|u| u.name.ends_with(".timer"))
}

/// The `Enabled timers` row: the timers grouped by the tree that enables
/// them, highest first — `btrbk.timer (etc); shadow.timer (usr/lib)` —
/// `none`, or `unknown: <why>`, never `none` for what could not be read.
fn timers_text(units: &EnabledUnits) -> String {
    let units = match units {
        EnabledUnits::Listed { units } => units,
        EnabledUnits::Unreadable { reason } => return format!("unknown: {reason}"),
    };
    let groups: Vec<String> = boot::UNIT_TREES
        .iter()
        .filter_map(|tree| {
            let names: Vec<&str> = timer_names(units)
                .filter(|u| {
                    u.dirs.first().is_some_and(|d| {
                        d.strip_prefix(tree)
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                    })
                })
                .map(|u| u.name.as_str())
                .collect();
            (!names.is_empty()).then(|| {
                let short = tree.strip_suffix("/systemd/system").unwrap_or(tree);
                format!("{} ({short})", names.join(", "))
            })
        })
        .collect();
    if groups.is_empty() {
        "none".to_string()
    } else {
        groups.join("; ")
    }
}

/// The timers in a `health` line: names only; the reason, when unknown, is
/// counted with the unreadable paths instead.
fn timers_short(units: &EnabledUnits) -> String {
    match units {
        EnabledUnits::Unreadable { .. } => "unknown".to_string(),
        EnabledUnits::Listed { units } => {
            let names: Vec<&str> = timer_names(units).map(|u| u.name.as_str()).collect();
            if names.is_empty() {
                "none".to_string()
            } else {
                names.join(", ")
            }
        }
    }
}

/// The `btrbk at boot` row of `os`: [`at_boot_text`], and for a `may` with no
/// btrbk config — which has no `WARNING` row — a spent step budget's reason
/// (bd DAS-Backup-Manager-eg4j.38).
fn at_boot_row(os: &RecoveryOs) -> String {
    let at_boot = &os.btrbk_at_boot;
    let text = at_boot_text(at_boot);
    if at_boot.verdict != BootVerdict::May || os.btrbk_config != BtrbkConfig::Absent {
        return text;
    }
    let spent: Vec<&str> = at_boot
        .reasons
        .iter()
        .map(String::as_str)
        .filter(|why| why.contains(boot::STEPS_SPENT))
        .collect();
    if spent.is_empty() {
        text
    } else {
        format!("{text} — {}", spent.join("; "))
    }
}

/// The `btrbk at boot` row: the verdict word, and for `no` what was ruled
/// out (a `will` or `may` has its reasons in the `WARNING` row below it).
fn at_boot_text(at_boot: &BtrbkAtBoot) -> String {
    let word = verdict_word(at_boot.verdict);
    if at_boot.verdict == BootVerdict::No && !at_boot.reasons.is_empty() {
        format!("{word} — {}", at_boot.reasons.join("; "))
    } else {
        word.to_string()
    }
}

/// The verdict word: `will`, `may` or `no`.
fn verdict_word(verdict: BootVerdict) -> &'static str {
    match verdict {
        BootVerdict::Will => "will",
        BootVerdict::May => "may",
        BootVerdict::No => "no",
    }
}

/// The `btrbk config` row: the path btrbk would read and its size, `none`
/// with both paths it looks at, or `unknown: <why>`.
fn btrbk_config_text(config: &BtrbkConfig) -> String {
    match config {
        BtrbkConfig::Present { path, size_bytes } => {
            let unit = if *size_bytes == 1 { "byte" } else { "bytes" };
            format!("{path} ({size_bytes} {unit})")
        }
        BtrbkConfig::Absent => format!(
            "none: /{} and /{} are absent",
            BTRBK_CONFIGS[0], BTRBK_CONFIGS[1]
        ),
        BtrbkConfig::Unreadable { reason } => format!("unknown: {reason}"),
    }
}

fn package_text(os: &RecoveryOs, name: &str) -> String {
    match os.packages.get(name) {
        Some(v) => v.clone(),
        None if os.packages_read => "not installed".to_string(),
        None => "unknown".to_string(),
    }
}

/// `202 days since last applied upgrade`, `174 days since install`, or
/// `unknown`.
fn age_text(a: &Assessment) -> String {
    match (a.age_days, a.age_basis) {
        (Some(n), Some(AgeBasis::LastAppliedUpgrade)) => {
            format!("{} since last applied upgrade", days(n))
        }
        (Some(n), Some(AgeBasis::Install)) => format!("{} since install", days(n)),
        _ => "unknown".to_string(),
    }
}

/// The applied upgrade's date; with none, `none recorded` / `none completed`
/// when the log was read, else `unknown`.
fn upgrade_text(os: &RecoveryOs) -> String {
    match os.last_full_upgrade_applied.as_deref() {
        Some(d) => d.to_string(),
        None if !os.log_read => "unknown".to_string(),
        None if os.last_full_upgrade_attempted.is_some() => "none completed".to_string(),
        None => "none recorded".to_string(),
    }
}

/// The last attempt, when it is not the applied upgrade.
fn failed_attempt(os: &RecoveryOs) -> Option<&str> {
    (!os.last_attempt_completed)
        .then_some(os.last_full_upgrade_attempted.as_deref())
        .flatten()
}

/// `6.10-1 (host 7.1-1)`, with `; not compared` when both are known but are
/// not dotted numerics.
fn progs_text(os: &RecoveryOs, host: &HostVersions) -> String {
    let progs = os.packages.get("btrfs-progs").map(String::as_str);
    let host_progs = host.btrfs_progs.as_deref();
    let not_compared =
        progs.is_some() && host_progs.is_some() && btrfs_progs_older(progs, host_progs).is_none();
    format!(
        "{} (host {}{})",
        package_text(os, "btrfs-progs"),
        or_unknown(host_progs),
        if not_compared { "; not compared" } else { "" }
    )
}

fn verdict(a: &Assessment) -> String {
    if a.stale {
        format!("STALE — {}", a.reasons.join("; "))
    } else {
        "current".to_string()
    }
}

/// The `RECOVERY OS` block of the backup report. Every value goes through
/// [`safe`]: a name on the drive is whatever that OS holds, and one with a
/// newline must not make a row of its own (bd DAS-Backup-Manager-7jk).
pub fn format_section(entries: &[DriveEntry], host: &HostVersions) -> String {
    let mut out = String::from("RECOVERY OS\n");
    if entries.is_empty() {
        out.push_str("  no role = \"mirror\" targets configured\n");
    }
    let host_kernel = or_unknown(host.kernel.as_deref());
    for e in entries {
        let root = e.root.display();
        match &e.report {
            DriveReport::NotMounted => out.push_str(&format!("  {}  not mounted\n", e.label)),
            DriveReport::Unreadable(why) => {
                out.push_str(&format!(
                    "  {}  ({root})  UNREADABLE: {}\n",
                    e.label,
                    safe(why)
                ));
            }
            DriveReport::Inspected { os, assessment } => {
                let upgrade = upgrade_text(os);
                let kernel = or_unknown(newest_kernel(&os.kernels).map(String::as_str));
                let row = |k: &str, v: &str| format!("    {k:<20}{}\n", safe(v));
                out.push_str(&format!("  {}  ({root})\n", e.label));
                out.push_str(&row("OS", or_unknown(os.os_name.as_deref())));
                out.push_str(&row("Installed", or_unknown(os.installed.as_deref())));
                out.push_str(&row("Last full upgrade", &upgrade));
                if let Some(tried) = failed_attempt(os) {
                    out.push_str(&row("Last attempt", &format!("{tried} (did not complete)")));
                }
                out.push_str(&row("Age", &age_text(assessment)));
                out.push_str(&row("Kernel", &format!("{kernel} (host {host_kernel})")));
                out.push_str(&row("btrfs-progs", &progs_text(os, host)));
                out.push_str(&row("btrbk", &package_text(os, "btrbk")));
                out.push_str(&row(
                    "das-backup-manager",
                    &package_text(os, "das-backup-manager"),
                ));
                out.push_str(&row("systemd", or_unknown(os.systemd_version.as_deref())));
                out.push_str(&row("Enabled timers", &timers_text(&os.enabled_units)));
                out.push_str(&row("btrbk config", &btrbk_config_text(&os.btrbk_config)));
                out.push_str(&row("btrbk at boot", &at_boot_row(os)));
                for p in &os.problems {
                    out.push_str(&row("Could not read", p));
                }
                for w in &assessment.warnings {
                    out.push_str(&row("WARNING", w));
                }
                for b in &assessment.boot_problems {
                    out.push_str(&row("BOOT PROBLEM", b));
                }
                if let Some(why) = &assessment.fstab_unchecked {
                    out.push_str(&row("Fstab", &format!("not checked: {why}")));
                }
                if let Some(esp) = &assessment.esp {
                    out.push_str(&row("ESP", esp));
                }
                if let Some(left) = &assessment.esp_left_mounted {
                    out.push_str(&row("ESP mounted", left));
                }
                out.push_str(&row("Result", &verdict(assessment)));
            }
        }
    }
    out
}

/// The record `--state-file` keeps, one entry per drive label.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredState {
    pub schema_version: u32,
    pub drives: BTreeMap<String, StoredDrive>,
}

/// The last reading of one drive: the facts, not the verdict, so `health`
/// can re-assess them against today and the host as it is now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredDrive {
    pub checked_epoch: i64,
    /// The filesystem the reading was made of ([`DriveEntry::mount_uuid`]),
    /// null when it could not be told. A record written before it was kept
    /// loads with none. `scripts/recovery-os-vm.sh` lends a drive only when
    /// its record names the filesystem config mounts that drive by, so a
    /// label pointed at another drive, or a filesystem made again, never
    /// inherits the old reading (bd DAS-Backup-Manager-df0).
    #[serde(default)]
    pub mount_uuid: Option<String>,
    pub os: Option<RecoveryOs>,
    pub error: Option<String>,
}

/// The version written: 4 since `guest_agent` was added (3 added
/// `enabled_units`, `btrbk_config` and `btrbk_at_boot`; 2 added `installed`).
const STATE_SCHEMA_VERSION: u32 = 4;
/// The versions read. An older record lacks the readings a later one added;
/// they load as "not read" — unknown, so a version-2 record's boot verdict is
/// "may", and an older record's guest agent unknown — and the next write
/// records it as version 4. Anything else is refused.
const STATE_SCHEMA_READ: [u64; 3] = [2, 3, 4];

/// The state file, overridable for tests and the VM rig via
/// `DAS_RECOVERY_OS_STATE`.
pub fn state_path() -> PathBuf {
    PathBuf::from(
        std::env::var("DAS_RECOVERY_OS_STATE")
            .unwrap_or_else(|_| RECOVERY_OS_STATE_PATH.to_string()),
    )
}

/// `Ok(None)` when there is no file yet. A version-2 record loads with its
/// missing readings "not read" (`STATE_SCHEMA_READ`). An unreadable or
/// corrupt file, or a record of any other version (older, newer, none), is an
/// error — never an empty record — that names the file and the command that
/// clears it.
pub fn load_state(path: &Path) -> Result<Option<StoredState>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let fail = |why: String| {
        let p = path.display();
        format!("{p}: {why} — left as it is; remove it to start over: rm -- '{p}'")
    };
    let text = fs::read_to_string(path).map_err(|e| fail(e.to_string()))?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| fail(e.to_string()))?;
    let version = value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64);
    if !version.is_some_and(|v| STATE_SCHEMA_READ.contains(&v)) {
        return Err(fail(format!(
            "record schema version {}, this btrdasd reads 2, 3 and 4",
            version.map_or_else(|| "none".to_string(), |v| v.to_string())
        )));
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|e| fail(e.to_string()))
}

/// Record this run's readings. A drive that was not mounted keeps its earlier
/// record. An existing file that cannot be read is an error and is left as it
/// is — overwriting it would lose the other drive's last reading. Written
/// atomically, mode 0644 (`health` runs unprivileged).
pub fn write_state(path: &Path, entries: &[DriveEntry], now_epoch: i64) -> Result<(), String> {
    let mut state = load_state(path)?.unwrap_or_default();
    state.schema_version = STATE_SCHEMA_VERSION;
    for e in entries {
        let record = match &e.report {
            DriveReport::NotMounted => continue,
            DriveReport::Unreadable(why) => StoredDrive {
                checked_epoch: now_epoch,
                mount_uuid: e.mount_uuid.clone(),
                os: None,
                error: Some(why.clone()),
            },
            DriveReport::Inspected { os, .. } => StoredDrive {
                checked_epoch: now_epoch,
                mount_uuid: e.mount_uuid.clone(),
                os: Some(RecoveryOs::clone(os)),
                error: None,
            },
        };
        state.drives.insert(e.label.clone(), record);
    }
    let text = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())?;
    // 0644 whatever the file had (`health` runs unprivileged), set before the
    // new file is renamed into place. The error names the file.
    crate::fsutil::write_atomic_mode(path, format!("{text}\n").as_bytes(), Some(0o644))
        .map_err(|e| e.to_string())
}

/// `YYYY-MM-DD HH:MM UTC`.
pub fn format_epoch_utc(epoch: i64) -> String {
    let secs = epoch.rem_euclid(86_400);
    format!(
        "{} {:02}:{:02} UTC",
        date_of(epoch.div_euclid(86_400)),
        secs / 3600,
        secs % 3600 / 60
    )
}

/// What `btrdasd health` shows about the recovery OSes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecoveryHealth {
    /// One summary line per mirror target.
    pub lines: Vec<String>,
    /// Stale, unreadable or never-checked drives, and every warning of a
    /// reading; these make health WARNING.
    pub warnings: Vec<String>,
}

/// One line per stale reason and warning of `label`'s reading, made [`safe`]
/// to print.
fn assessment_warnings(label: &str, a: &Assessment) -> Vec<String> {
    let stale = a.stale.then(|| {
        format!(
            "Recovery OS on '{label}' is STALE: {}",
            a.reasons.join("; ")
        )
    });
    stale
        .into_iter()
        .chain(
            a.warnings
                .iter()
                .map(|w| format!("Recovery OS on '{label}': {w}")),
        )
        .map(|line| safe(&line))
        .collect()
}

/// `<label> (<when>): installed …, last full upgrade …, age …, kernel …,
/// enabled timers …, btrbk at boot will|may|no — current|STALE: …`, made
/// [`safe`] to print.
fn summary(label: &str, when: &str, os: &RecoveryOs, a: &Assessment) -> String {
    let upgrade = upgrade_text(os);
    let kernel = or_unknown(newest_kernel(&os.kernels).map(String::as_str));
    let state = if a.stale {
        format!("STALE: {}", a.reasons.join("; "))
    } else {
        "current".to_string()
    };
    let unreadable = match os.problems.len() {
        0 => String::new(),
        1 => "; 1 path unreadable".to_string(),
        n => format!("; {n} paths unreadable"),
    };
    safe(&format!(
        "{label} ({when}): installed {}, last full upgrade {upgrade}, age {}, kernel {kernel}, \
         enabled timers {}, btrbk at boot {} — {state}{unreadable}",
        or_unknown(os.installed.as_deref()),
        age_text(a),
        timers_short(&os.enabled_units),
        verdict_word(os.btrbk_at_boot.verdict)
    ))
}

/// Live readings for mounted mirror targets, the stored record for the rest.
/// The stored facts are re-assessed against `today` and the host now, so an
/// age keeps growing between runs. `probe_host` runs at most once, and only
/// when there is a reading to compare (it spawns `uname` and `pacman`).
pub fn health_with(
    cfg: &Config,
    state: &Result<Option<StoredState>, String>,
    probe_host: &dyn Fn() -> HostVersions,
    today: &str,
    is_mounted: &dyn Fn(&Path) -> bool,
) -> RecoveryHealth {
    health_reading(cfg, state, probe_host, today, is_mounted, false)
}

/// [`health_with`], told whether a running job holds the targets. While one
/// does, no drive is read, mounted or not: every mirror target is answered
/// from the stored record, and a line that has none says the drive is held
/// rather than "not mounted".
pub fn health_reading(
    cfg: &Config,
    state: &Result<Option<StoredState>, String>,
    probe_host: &dyn Fn() -> HostVersions,
    today: &str,
    is_mounted: &dyn Fn(&Path) -> bool,
    held: bool,
) -> RecoveryHealth {
    let mut h = RecoveryHealth::default();
    let absent = if held {
        "held by a running job"
    } else {
        "not mounted"
    };
    let max = cfg.recovery_os.max_age_days;
    let mut state_reported = false;
    let host_cell = std::cell::OnceCell::new();
    let host = || host_cell.get_or_init(probe_host);
    for t in cfg.targets.iter().filter(|t| t.role == TargetRole::Mirror) {
        let label = &t.label;
        if !held && is_mounted(Path::new(&t.mount)) {
            // The filesystem is named before and after, as `status` does: a
            // reading made across a change of it reads the root alone.
            let root = os_root(&t.mount);
            let before = mounted_uuid(Path::new(&t.mount));
            let mut read = read_drive(&root, before.as_deref(), host(), today, max);
            if before.is_some() && mounted_uuid(Path::new(&t.mount)) != before {
                read = read_drive(&root, None, host(), today, max);
            }
            match read {
                Ok((os, assessment)) => {
                    h.lines.push(summary(label, "live", &os, &assessment));
                    h.warnings.extend(assessment_warnings(label, &assessment));
                }
                Err(why) => {
                    let why = safe(&why);
                    h.lines
                        .push(format!("{label} (live): OS root unreadable: {why}"));
                    h.warnings
                        .push(format!("Recovery OS on '{label}' could not be read: {why}"));
                }
            }
            continue;
        }
        let stored = match state {
            Err(err) => {
                let err = safe(err);
                h.lines.push(format!(
                    "{label}: {absent}; stored record unreadable: {err}"
                ));
                if !state_reported {
                    h.warnings
                        .push(format!("Recovery OS state unreadable: {err}"));
                    state_reported = true;
                }
                continue;
            }
            Ok(s) => s.as_ref().and_then(|s| s.drives.get(label)),
        };
        match stored {
            None => {
                h.lines.push(format!("{label}: {absent} and never checked"));
                h.warnings
                    .push(format!("Recovery OS on '{label}' has never been checked"));
            }
            Some(StoredDrive {
                checked_epoch,
                os: Some(os),
                ..
            }) => {
                let a = assess(os, host(), today, max);
                let when = format_epoch_utc(*checked_epoch);
                h.lines
                    .push(summary(label, &format!("as of {when}"), os, &a));
                h.warnings.extend(assessment_warnings(label, &a));
            }
            Some(StoredDrive {
                checked_epoch,
                error,
                ..
            }) => {
                let why = safe(or_unknown(error.as_deref()));
                let when = format_epoch_utc(*checked_epoch);
                h.lines
                    .push(format!("{label} (as of {when}): OS root unreadable: {why}"));
                h.warnings
                    .push(format!("Recovery OS on '{label}' could not be read: {why}"));
            }
        }
    }
    h
}

/// How old a stored reading may be and still be judged by `btrdasd doctor`.
/// The backup run records every night, so a reading older than two weeks
/// means no run has had the drive mounted since: what the OS was upgraded to
/// in the meantime is unknown, and the doctor does not vouch for it.
pub const DOCTOR_RECORD_MAX_AGE_DAYS: i64 = 14;

/// What `btrdasd doctor` makes of one drive's stored reading.
#[derive(Debug, Clone, PartialEq)]
pub enum RecordOutcome {
    /// Judged by [`assess`], the one rule the nightly report and `health`
    /// use; `stale` says whether it is current.
    Judged {
        /// When the reading was taken, `YYYY-MM-DD HH:MM UTC`.
        checked: String,
        assessment: Assessment,
    },
    /// No judgement: the reading is absent, unreadable, failed, of another
    /// filesystem or too old. Never counted as current.
    NotChecked { why: String },
}

/// One mirror target's [`RecordOutcome`].
#[derive(Debug, Clone, PartialEq)]
pub struct RecordFinding {
    pub label: String,
    pub outcome: RecordOutcome,
}

/// The stored reading of every `role = "mirror"` target, judged for
/// `btrdasd doctor`: it mounts and reads nothing, and takes the record as the
/// nightly run left it. A drive's facts are re-assessed by [`assess`] against
/// `today` and the host as it is now (`probe_host`, run at most once, and
/// only when there is a reading to judge). `now_epoch` dates the age of the
/// record itself. No mirror target: no finding at all.
pub fn judge_records(
    cfg: &Config,
    state: &Result<Option<StoredState>, String>,
    probe_host: &dyn Fn() -> HostVersions,
    today: &str,
    now_epoch: i64,
) -> Vec<RecordFinding> {
    let host_cell = std::cell::OnceCell::new();
    let max = cfg.recovery_os.max_age_days;
    cfg.targets
        .iter()
        .filter(|t| t.role == TargetRole::Mirror)
        .map(|t| {
            let not_checked = |why: &str| RecordOutcome::NotChecked { why: why.to_string() };
            let outcome = match state {
                Err(err) => RecordOutcome::NotChecked {
                    why: format!("the recorded reading is unreadable: {err}"),
                },
                Ok(None) => not_checked(
                    "no reading has been recorded yet (the backup run records one when it mounts the drive)",
                ),
                Ok(Some(s)) => match s.drives.get(&t.label) {
                    None => not_checked(
                        "no reading has been recorded for this drive (the backup run records one when it mounts it)",
                    ),
                    Some(d) => judge_stored_drive(t, d, &host_cell, probe_host, today, max, now_epoch),
                },
            };
            RecordFinding {
                label: t.label.clone(),
                outcome,
            }
        })
        .collect()
}

/// One drive's stored reading: refused for what the doctor cannot vouch for,
/// else judged by [`assess`].
fn judge_stored_drive(
    target: &crate::config::Target,
    d: &StoredDrive,
    host: &std::cell::OnceCell<HostVersions>,
    probe_host: &dyn Fn() -> HostVersions,
    today: &str,
    max_age_days: u32,
    now_epoch: i64,
) -> RecordOutcome {
    let when = format_epoch_utc(d.checked_epoch);
    let not_checked = |why: String| RecordOutcome::NotChecked { why };
    if let (Some(want), Some(got)) = (&target.mount_uuid, &d.mount_uuid)
        && want != got
    {
        return not_checked(format!(
            "the reading of {when} is of another filesystem than the one this target is configured with"
        ));
    }
    let behind = now_epoch - d.checked_epoch;
    if behind < 0 {
        return not_checked(format!(
            "the reading is dated {when}, after now — check the clock"
        ));
    }
    let age = behind / 86_400;
    if age > DOCTOR_RECORD_MAX_AGE_DAYS {
        return not_checked(format!(
            "the last reading, {when}, is {} old (the doctor judges one at most {DOCTOR_RECORD_MAX_AGE_DAYS} days old): no backup run has had the drive mounted since",
            days(age)
        ));
    }
    match &d.os {
        None => not_checked(format!(
            "the last reading, {when}, failed: {}",
            or_unknown(d.error.as_deref())
        )),
        Some(os) => RecordOutcome::Judged {
            checked: when,
            assessment: assess(os, host.get_or_init(probe_host), today, max_age_days),
        },
    }
}

/// The outcome of `btrdasd recovery-os status`.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusRun {
    pub entries: Vec<DriveEntry>,
    /// Why the state file could not be written, when it could not.
    pub state_error: Option<String>,
    /// 0 nothing needs attention, 1 a drive is stale or carries a warning,
    /// 2 a root or the state file could not be handled.
    pub code: i32,
}

/// [`status_with`], then the state file when one is named.
pub fn status_run_with(
    cfg: &Config,
    state_file: Option<&Path>,
    host: &HostVersions,
    today: &str,
    now_epoch: i64,
    is_mounted: &dyn Fn(&Path) -> bool,
    fs_uuid: &dyn Fn(&Path) -> Option<String>,
) -> StatusRun {
    status_run_noting(
        cfg,
        state_file,
        host,
        today,
        now_epoch,
        is_mounted,
        fs_uuid,
        &|_| None,
        &|_, _| None,
        &mut |_| {},
    )
}

/// [`status_run_with`], with [`status_noting`]'s per-drive notes and each
/// drive's ESP read by `esp`.
#[allow(clippy::too_many_arguments)]
pub fn status_run_noting(
    cfg: &Config,
    state_file: Option<&Path>,
    host: &HostVersions,
    today: &str,
    now_epoch: i64,
    is_mounted: &dyn Fn(&Path) -> bool,
    fs_uuid: &dyn Fn(&Path) -> Option<String>,
    drive_ids: &DriveIds,
    esp: &EspCheck,
    note: &mut dyn FnMut(String),
) -> StatusRun {
    let entries = status_noting_until(
        cfg,
        host,
        today,
        is_mounted,
        fs_uuid,
        drive_ids,
        esp,
        note,
        &|| false,
    );
    let state_error = state_file.and_then(|p| write_state(p, &entries, now_epoch).err());
    let code = if state_error.is_some() {
        2
    } else {
        exit_code(&entries)
    };
    StatusRun {
        entries,
        state_error,
        code,
    }
}

/// How long recording the recovery OSes may take before the step gives up:
/// `RECOVERY_OS_TIMEOUT_SECS` in `scripts/backup-run.sh`, the same 900 s, so
/// one bound covers the nightly run and the manual ones (bd
/// DAS-Backup-Manager-58c8).
pub const RECORD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(900);

/// What recording the recovery OSes came to, in `backup-run.sh`'s words:
/// `OK` nothing needs attention, `WARN` a drive is stale or carries a
/// warning (the run still succeeded), `FAIL` the check could not be done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordStatus {
    Ok,
    Warn,
    Fail,
}

impl RecordStatus {
    /// The word the report's `Recovery OS` row starts with.
    pub fn word(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

/// One recording of the recovery OSes: what the Rust backup run's
/// recovery-OS step and `btrdasd recovery-os record` report, by the rule
/// `check_recovery_os` in `backup-run.sh` applies to `recovery-os status`.
#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    pub status: RecordStatus,
    /// The report row's detail, worded as `check_recovery_os` words it.
    pub detail: String,
    /// The `RECOVERY OS` section, or a `CHECK FAILED` line when the reading
    /// never finished.
    pub section: String,
    /// What was read; empty when the reading never finished.
    pub entries: Vec<DriveEntry>,
}

/// `; not mounted: A, B` for the drives that were not mounted, or nothing.
fn not_mounted_suffix(entries: &[DriveEntry]) -> String {
    let off: Vec<&str> = entries
        .iter()
        .filter(|e| e.report == DriveReport::NotMounted)
        .map(|e| e.label.as_str())
        .collect();
    if off.is_empty() {
        String::new()
    } else {
        format!("; not mounted: {}", off.join(", "))
    }
}

/// The verdict on a finished reading, by `check_recovery_os`'s rule: a root
/// that could not be read, or a record that could not be written, is `FAIL`
/// (`recovery-os status` exits 2 for both); a stale drive or a `WARNING` row
/// is `WARN` (exit 1), naming which; otherwise `OK`. The drives not mounted
/// follow an `OK` or a `WARN` detail.
pub fn classify(entries: &[DriveEntry], state_error: Option<&str>) -> (RecordStatus, String) {
    let mut failures: Vec<String> = entries
        .iter()
        .filter_map(|e| match &e.report {
            DriveReport::Unreadable(why) => {
                Some(format!("{} could not be read: {}", e.label, safe(why)))
            }
            _ => None,
        })
        .collect();
    if let Some(e) = state_error {
        failures.push(format!("could not record the result: {}", safe(e)));
    }
    if !failures.is_empty() {
        return (RecordStatus::Fail, failures.join("; "));
    }
    let assessments = || {
        entries.iter().filter_map(|e| match &e.report {
            DriveReport::Inspected { assessment, .. } => Some(assessment),
            _ => None,
        })
    };
    let suffix = not_mounted_suffix(entries);
    if assessments().any(Assessment::needs_attention) {
        let mut why = Vec::new();
        if assessments().any(|a| a.stale) {
            why.push("stale");
        }
        why.extend(warning_kinds(assessments().flat_map(|a| &a.warnings)));
        if assessments().any(|a| !a.boot_problems.is_empty()) {
            why.push("its boot may stop: see BOOT PROBLEM");
        }
        if assessments().any(|a| a.esp_left_mounted.is_some()) {
            why.push("its ESP is still mounted: see ESP mounted");
        }
        return (
            RecordStatus::Warn,
            format!("{} — see RECOVERY OS in the report{suffix}", why.join("; ")),
        );
    }
    let what = if assessments().next().is_none() {
        "nothing inspected"
    } else {
        "nothing needs attention"
    };
    (RecordStatus::Ok, format!("{what}{suffix}"))
}

/// Reads the mirror targets of a config, handing each per-drive note
/// ([`status_noting`]) to its second argument: [`record_within`]'s reader.
/// The third answers true once the reading is to stop; it is asked before
/// each drive ([`status_noting_until`]).
pub type ReadDrives =
    dyn Fn(&Config, &mut dyn FnMut(String), &dyn Fn() -> bool) -> Vec<DriveEntry> + Send + Sync;

/// What the reading thread sends back.
enum Heard {
    Note(String),
    Done(Vec<DriveEntry>),
}

/// Read every `role = "mirror"` target of `cfg` with `read`, on a thread of
/// its own, for at most `timeout`; then, when it finished in time, write the
/// readings to `state_file` (a drive not mounted keeps its earlier record,
/// [`write_state`]) and classify them ([`classify`]). `note` gets each
/// per-drive note as it comes.
///
/// A reading that does not finish in time is a `FAIL` that says where it
/// was — `while reading <drive> at <root>`, `after reading every mounted
/// drive` or `before reading any drive` — as `backup-run.sh`'s bound says,
/// and nothing is written. The reading is told to stop and this returns only
/// once it has: it stops before its next drive, so a drive it is reading is
/// read to its end, and the step can take `timeout` plus that drive's
/// reading. Its files are then closed when the caller unmounts the drive
/// and gives back the locks; a reading left running kept the drive busy, and
/// the helper released its locks with the drive still mounted (bd
/// DAS-Backup-Manager-ay0n). What it answers is discarded.
pub fn record_within(
    cfg: &Config,
    state_file: Option<&Path>,
    now_epoch: i64,
    host: &HostVersions,
    timeout: std::time::Duration,
    read: std::sync::Arc<ReadDrives>,
    note: &mut dyn FnMut(String),
) -> Recording {
    let (tx, rx) = std::sync::mpsc::channel();
    let owned = cfg.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopping = stop.clone();
    let reading_thread = std::thread::spawn(move || {
        let notes = tx.clone();
        // A send fails only once the step has stopped listening (it timed
        // out): the reading is then discarded, which is the point.
        let entries = read(
            &owned,
            &mut |n| {
                let _ = notes.send(Heard::Note(n));
            },
            &|| stopping.load(std::sync::atomic::Ordering::SeqCst),
        );
        let _ = tx.send(Heard::Done(entries));
    });
    let deadline = std::time::Instant::now() + timeout;
    let mut reading: Option<String> = None;
    let mut noted = false;
    let failed = |detail: String| Recording {
        status: RecordStatus::Fail,
        section: format!("RECOVERY OS\n  CHECK FAILED: {detail}\n"),
        detail,
        entries: Vec::new(),
    };
    let entries = loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(Heard::Note(n)) => {
                noted = true;
                reading = n.starts_with("reading ").then(|| n.clone());
                note(n);
            }
            Ok(Heard::Done(entries)) => break entries,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let place = match (&reading, noted) {
                    (Some(r), _) => format!("while {r}"),
                    (None, true) => "after reading every mounted drive".to_string(),
                    (None, false) => "before reading any drive".to_string(),
                };
                // The reading holds files open under the drive: the caller
                // unmounts it and gives back the locks next, so the reading
                // stops first (bd DAS-Backup-Manager-ay0n). It is told to stop
                // and stops before its next drive; a drive it is in the
                // middle of is read to its end. What it answers is never
                // received, so nothing is written.
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
                note(
                    "timed out: waiting for the reading to stop before the drive is unmounted"
                        .into(),
                );
                let _ = reading_thread.join();
                return failed(format!(
                    "reading the recovery OSes timed out after {} s {place}",
                    timeout.as_secs()
                ));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return failed("reading the recovery OSes stopped without an answer".into());
            }
        }
    };
    let state_error = state_file.and_then(|p| write_state(p, &entries, now_epoch).err());
    let (status, detail) = classify(&entries, state_error.as_deref());
    Recording {
        status,
        detail,
        section: format_section(&entries, host),
        entries,
    }
}

/// [`record_within`] on this machine: the host's versions, today, the real
/// mount checks, [`RECORD_TIMEOUT`].
pub fn record(cfg: &Config, state_file: &Path, note: &mut dyn FnMut(String)) -> Recording {
    let host = host_versions();
    let today = crate::caldate::local_today();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let reader_host = host.clone();
    let read: std::sync::Arc<ReadDrives> = std::sync::Arc::new(move |cfg, note, stop| {
        status_noting_until(
            cfg,
            &reader_host,
            &today,
            &crate::health::is_mountpoint,
            &mounted_uuid,
            &drive_partition_ids,
            &check_esp,
            note,
            stop,
        )
    });
    record_within(
        cfg,
        Some(state_file),
        now,
        &host,
        RECORD_TIMEOUT,
        read,
        note,
    )
}

/// One drive as JSON: `status` is `current`, `stale`, `unreadable` or
/// `not_mounted`; `mount_uuid` is [`DriveEntry::mount_uuid`]; `os` and
/// `assessment` are null unless it was inspected. A
/// warning (a [`boot_warning`], that the ESP was not read, or an older
/// das-backup-manager than the configured package's) is in
/// `assessment.warnings` and leaves `status` as it is.
pub fn entry_json(entry: &DriveEntry) -> serde_json::Value {
    let (status, os, assessment, error) = match &entry.report {
        DriveReport::NotMounted => ("not_mounted", None, None, None),
        DriveReport::Unreadable(why) => ("unreadable", None, None, Some(why.as_str())),
        DriveReport::Inspected { os, assessment } => (
            if assessment.stale { "stale" } else { "current" },
            Some(os),
            Some(assessment),
            None,
        ),
    };
    serde_json::json!({
        "label": entry.label,
        "root": entry.root.display().to_string(),
        "mount_uuid": entry.mount_uuid,
        "status": status,
        "error": error,
        "os": os,
        "assessment": assessment,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caldate::{date_of, day_number};
    use crate::fsutil::testing::Scripted;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const TODAY: &str = "2026-10-02";

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn desc(name: &str, version: &str) -> String {
        format!("%NAME%\n{name}\n\n%VERSION%\n{version}\n\n%BASE%\n{name}\n\n%DESC%\nx\n")
    }

    fn add_pkg(root: &Path, dir: &str, name: &str, version: &str) {
        write(
            root,
            &format!("var/lib/pacman/local/{dir}/desc"),
            &desc(name, version),
        );
    }

    /// A recovery OS root as a CachyOS install lays it out.
    fn full_root(root: &Path) {
        write(
            root,
            "usr/lib/os-release",
            "NAME=\"CachyOS Linux\"\nPRETTY_NAME=\"CachyOS\"\nID=cachyos\n",
        );
        fs::create_dir_all(root.join("etc")).unwrap();
        std::os::unix::fs::symlink("../usr/lib/os-release", root.join("etc/os-release")).unwrap();
        fs::create_dir_all(root.join("usr/lib/modules/6.12.1-1-cachyos")).unwrap();
        fs::create_dir_all(root.join("usr/lib/modules/6.6.5-2-cachyos-lts")).unwrap();
        write(
            root,
            "var/log/pacman.log",
            "[2026-01-02T10:00:00+0100] [PACMAN] Running 'pacman -Syu'\n\
             [2026-01-02T10:00:01+0100] [PACMAN] starting full system upgrade\n\
             [2026-01-02T10:01:00+0100] [ALPM] transaction started\n\
             [2026-01-02T10:01:00+0100] [ALPM] upgraded foo (1-1 -> 2-1)\n\
             [2026-01-02T10:01:30+0100] [ALPM] transaction completed\n\
             [2026-03-14T09:30:12+0100] [PACMAN] Running 'pacman -Syu'\n\
             [2026-03-14T09:30:15+0100] [PACMAN] starting full system upgrade\n\
             [2026-03-14T09:31:00+0100] [ALPM] transaction started\n\
             [2026-03-14T09:32:00+0100] [ALPM] transaction completed\n\
             [2026-03-20T11:00:00+0100] [PACMAN] Running 'pacman -S vim'\n\
             [2026-03-20T11:00:05+0100] [ALPM] transaction completed\n",
        );
        add_pkg(root, "btrfs-progs-6.10-1", "btrfs-progs", "6.10-1");
        add_pkg(root, "btrbk-0.32.6-1", "btrbk", "0.32.6-1");
        add_pkg(root, "linux-cachyos-6.12.1-1", "linux-cachyos", "6.12.1-1");
        // A prefix of a watched name must not be taken for it.
        add_pkg(
            root,
            "linux-cachyos-lts-6.6.5-2",
            "linux-cachyos-lts",
            "6.6.5-2",
        );
        add_pkg(root, "vim-9.1-1", "vim", "9.1-1");
        // The ALPM_DB_VERSION file pacman keeps next to the entries.
        write(root, "var/lib/pacman/local/ALPM_DB_VERSION", "9\n");
        // What a CachyOS install enables, the way `systemctl enable` and its
        // packages leave it: fstrim.timer and sshd.service under /etc, the
        // vendor-enabled shadow.timer, an alias that is not a dependency
        // directory, and a package's alias (dbus.service → dbus-broker). None
        // runs btrbk, and there is no btrbk config.
        enable(root, ETC, "timers.target.wants", "fstrim.timer");
        enable(root, ETC, "multi-user.target.wants", "sshd.service");
        enable(root, VENDOR, "timers.target.wants", "shadow.timer");
        enable(root, VENDOR, "multi-user.target.wants", "dbus.service");
        for (name, text) in [
            (
                "fstrim.timer",
                "[Timer]\nOnCalendar=weekly\nPersistent=true\n",
            ),
            (
                "fstrim.service",
                "[Service]\nType=oneshot\nExecStart=/usr/bin/fstrim --listed-in \
                 /etc/fstab:/proc/self/mountinfo --verbose --quiet-unsupported\n",
            ),
            ("sshd.service", "[Service]\nExecStart=/usr/bin/sshd -D\n"),
            (
                "shadow.timer",
                "[Timer]\nOnCalendar=daily\nPersistent=true\n",
            ),
            (
                "shadow.service",
                "[Service]\nType=oneshot\nExecStart=/usr/bin/pwck -r\nExecStart=/usr/bin/grpck -r\n",
            ),
            (
                "dbus-broker.service",
                "[Service]\nExecStart=/usr/bin/dbus-broker-launch --scope system --audit\n",
            ),
        ] {
            write(root, &format!("{VENDOR}/{name}"), text);
        }
        std::os::unix::fs::symlink(
            "dbus-broker.service",
            root.join(VENDOR).join("dbus.service"),
        )
        .unwrap();
    }

    const ETC: &str = "etc/systemd/system";
    const VENDOR: &str = "usr/lib/systemd/system";

    /// Enable `unit` the way `systemctl enable` does: a symlink named after
    /// it in the dependency directory `dir` of the unit tree `tree` — here to
    /// a path that exists nowhere, so anything that follows it fails.
    fn enable(root: &Path, tree: &str, dir: &str, unit: &str) {
        let deps = root.join(tree).join(dir);
        fs::create_dir_all(&deps).unwrap();
        std::os::unix::fs::symlink(
            format!("/nonexistent/das-test/usr/lib/systemd/system/{unit}"),
            deps.join(unit),
        )
        .unwrap();
    }

    const BTRBK_CONF_TEXT: &str =
        "volume /mnt/btr_pool\n  target /mnt/backup-system-recovery-A\n  subvolume @\n";

    /// btrbk's package units, its timer enabled, and /etc/btrbk/btrbk.conf:
    /// btrbk will run when this OS boots.
    fn arm_btrbk(root: &Path) {
        write(
            root,
            &format!("{VENDOR}/btrbk.service"),
            "[Service]\nType=oneshot\nExecStart=/usr/bin/btrbk run\n",
        );
        write(
            root,
            &format!("{VENDOR}/btrbk.timer"),
            "[Timer]\nOnCalendar=daily\nAccuracySec=10min\nPersistent=true\n",
        );
        enable(root, ETC, "timers.target.wants", "btrbk.timer");
        write(root, "etc/btrbk/btrbk.conf", BTRBK_CONF_TEXT);
    }

    /// [`full_root`], upgraded yesterday: current against [`current_host`].
    fn current_root(root: &Path) {
        full_root(root);
        write(
            root,
            "var/log/pacman.log",
            &format!(
                "[{d}T01:00:00+0000] [PACMAN] starting full system upgrade\n\
                 [{d}T01:05:00+0000] [ALPM] transaction completed\n",
                d = days_before(TODAY, 1)
            ),
        );
        add_pkg(root, "btrfs-progs-6.10-1", "btrfs-progs", "6.17-1");
    }

    /// The host [`current_root`] is current against.
    fn current_host() -> HostVersions {
        host("6.12.3-1-cachyos")
    }

    const WILL_RUN: &str = "btrbk will run when this OS boots — btrbk.timer starts \
         btrbk.service, which runs btrbk at its next scheduled time after boot, with \
         /etc/btrbk/btrbk.conf present: check its config before booting it, on bare metal or \
         in the update VM";

    /// The enabled timers' names.
    fn timers(os: &RecoveryOs) -> Vec<&str> {
        match &os.enabled_units {
            EnabledUnits::Listed { units } => timer_names(units).map(|u| u.name.as_str()).collect(),
            EnabledUnits::Unreadable { reason } => panic!("units unreadable: {reason}"),
        }
    }

    /// Nothing runs btrbk.
    fn quiet() -> BtrbkAtBoot {
        BtrbkAtBoot {
            verdict: BootVerdict::No,
            reasons: Vec::new(),
            runners: Vec::new(),
        }
    }

    fn host(kernel: &str) -> HostVersions {
        HostVersions {
            kernel: Some(kernel.into()),
            btrfs_progs: Some("6.17-1".into()),
        }
    }

    fn os_with(upgrade: Option<&str>, kernels: &[&str]) -> RecoveryOs {
        RecoveryOs {
            os_name: Some("CachyOS".into()),
            last_full_upgrade_applied: upgrade.map(String::from),
            last_full_upgrade_attempted: upgrade.map(String::from),
            last_attempt_completed: upgrade.is_some(),
            log_read: true,
            kernels: kernels.iter().map(|k| k.to_string()).collect(),
            modules_read: true,
            packages_read: true,
            enabled_units: EnabledUnits::Listed { units: Vec::new() },
            btrbk_config: BtrbkConfig::Absent,
            btrbk_at_boot: quiet(),
            ..Default::default()
        }
    }

    fn days_before(today: &str, n: i64) -> String {
        date_of(day_number(today).unwrap() - n)
    }

    // ---- inspect --------------------------------------------------------

    #[test]
    fn inspect_reads_every_item_of_a_complete_root() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        let os = inspect(dir.path());
        assert_eq!(os.os_name.as_deref(), Some("CachyOS"));
        assert_eq!(os.last_full_upgrade_applied.as_deref(), Some("2026-03-14"));
        assert_eq!(
            os.last_full_upgrade_attempted.as_deref(),
            Some("2026-03-14")
        );
        assert!(os.last_attempt_completed);
        assert_eq!(
            os.installed.as_deref(),
            Some("2026-01-02"),
            "the first line"
        );
        assert!(os.log_read && os.modules_read);
        assert_eq!(os.kernels, ["6.12.1-1-cachyos", "6.6.5-2-cachyos-lts"]);
        assert!(os.packages_read);
        let want: BTreeMap<String, String> = [
            ("btrbk", "0.32.6-1"),
            ("btrfs-progs", "6.10-1"),
            ("linux-cachyos", "6.12.1-1"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        assert_eq!(os.packages, want, "only watched names, matched exactly");
        assert_eq!(timers(&os), ["fstrim.timer", "shadow.timer"], "all trees");
        assert_eq!(os.btrbk_config, BtrbkConfig::Absent);
        assert_eq!(os.btrbk_at_boot, quiet());
        assert!(os.problems.is_empty(), "{:?}", os.problems);
    }

    /// A directory on a filesystem where a plain read DOES move the atime —
    /// only there can a test show that a read did not. /tmp is often noatime;
    /// /dev/shm usually is not. `None` when there is none.
    fn atime_dir(old: std::time::SystemTime) -> Option<tempfile::TempDir> {
        ["/dev/shm", &std::env::temp_dir().to_string_lossy()]
            .iter()
            .filter_map(|base| tempfile::tempdir_in(base).ok())
            .find(|d| {
                let probe = d.path().join("probe");
                fs::write(&probe, "x").unwrap();
                fs::set_times(&probe, fs::FileTimes::new().set_accessed(old)).unwrap();
                fs::read(&probe).unwrap();
                fs::metadata(&probe).unwrap().accessed().unwrap() != old
            })
    }

    #[test]
    fn a_mount_records_access_unless_it_is_noatime_or_read_only() {
        use libc::{ST_NOATIME, ST_NODEV, ST_NODIRATIME, ST_NOSUID, ST_RDONLY, ST_RELATIME};
        for (flags, records) in [
            (None, true),
            (Some(0), true),
            (Some(ST_RELATIME), true),
            (Some(ST_NOSUID | ST_NODEV | ST_RELATIME), true),
            // nodiratime spares directories, and a link is not one.
            (Some(ST_NODIRATIME), true),
            (Some(ST_NOATIME), false),
            (Some(ST_NOATIME | ST_NOSUID), false),
            (Some(ST_RDONLY), false),
            (Some(ST_RDONLY | ST_RELATIME), false),
            (Some(ST_RDONLY | ST_NOATIME), false),
        ] {
            assert_eq!(records_access(flags), records, "{flags:?}");
        }
    }

    #[test]
    fn mount_flags_are_the_kernel_s_for_that_directory() {
        // Read through the path instead, the other way the kernel answers.
        let by_path = |dir: &Path| {
            let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: an all-zero statvfs is valid; statvfs only writes it.
            let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
            // SAFETY: `path` is NUL-terminated and `st` a valid statvfs.
            assert_eq!(unsafe { libc::statvfs(path.as_ptr(), &mut st) }, 0);
            st.f_flag
        };
        let tmp = tempfile::tempdir().unwrap();
        // /proc is nosuid, nodev and noexec wherever it is mounted.
        for dir in [Path::new("/proc"), tmp.path()] {
            let flags = mount_flags(&fs::File::open(dir).unwrap());
            assert_eq!(flags, Some(by_path(dir)), "{}", dir.display());
        }
        assert_ne!(by_path(Path::new("/proc")) & libc::ST_NOSUID, 0);
    }

    #[test]
    fn inspect_never_updates_an_access_time() {
        // A read that bumps atime is a write to the recovery OS (it moved the
        // subvolume's generation on a real drive). Old atimes below mtime make
        // relatime update on the first read, so this fails without O_NOATIME.
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let Some(dir) = atime_dir(old) else {
            testutil::skip("no writable filesystem here updates atime on read");
            return;
        };
        let root = dir.path().join("os");
        full_root(&root);
        arm_btrbk(&root);
        // A drop-in, a timer's stamp, and cron with a table that runs btrbk.
        write(
            &root,
            "etc/systemd/system/sshd.service.d/override.conf",
            "[Service]\nExecStartPre=/usr/bin/sshd -t\n",
        );
        write(&root, "var/lib/systemd/timers/stamp-btrbk.timer", "");
        enable(&root, ETC, "multi-user.target.wants", "cronie.service");
        write(
            &root,
            &format!("{VENDOR}/cronie.service"),
            "[Service]\nExecStart=/usr/bin/crond -n\n",
        );
        write(
            &root,
            "etc/cron.d/backup",
            "0 3 * * * root /usr/bin/btrbk run\n",
        );
        write(&root, "etc/crontab", "SHELL=/bin/sh\n");
        // What the walk reads past the enabled names: a target's pull, a
        // socket's service, a script a command names (read whole), a binary
        // it names (its first two bytes), a program link (never followed),
        // and a path through Arch's /bin link (taken by name, never read).
        enable(&root, ETC, "multi-user.target.wants", "backup.target");
        write(
            &root,
            &format!("{ETC}/backup.target"),
            "[Unit]\nWants=backup.service\n",
        );
        write(
            &root,
            &format!("{ETC}/backup.service"),
            "[Service]\nExecStart=/usr/local/bin/backup.sh /usr/local/bin/tool \
             /usr/local/bin/tool.sh /bin/wrap.sh\n",
        );
        write(
            &root,
            "usr/local/bin/backup.sh",
            "#!/bin/sh\nexec btrbk -q run\n",
        );
        write(&root, "usr/local/bin/tool", "\x7fELF\x02\x01\x01\0");
        std::os::unix::fs::symlink("backup.sh", root.join("usr/local/bin/tool.sh")).unwrap();
        write(&root, "usr/bin/wrap.sh", "#!/bin/sh\ntrue\n");
        // The shell the scripts' `#!` lines name: its first bytes are read
        // (bd DAS-Backup-Manager-eg4j.24).
        write(&root, "usr/bin/sh", "\x7fELF\x02\x01\x01\0");
        std::os::unix::fs::symlink("usr/bin", root.join("bin")).unwrap();
        enable(&root, VENDOR, "sockets.target.wants", "snap.socket");
        write(
            &root,
            &format!("{VENDOR}/snap.socket"),
            "[Socket]\nListenStream=/run/snap.sock\n",
        );
        write(
            &root,
            &format!("{VENDOR}/snap.service"),
            "[Service]\nExecStart=/usr/bin/true\n",
        );
        // What the boot starts, `systemctl set-default`'s link: on this
        // mount, which records access times, it is not read.
        std::os::unix::fs::symlink(
            "/usr/lib/systemd/system/graphical.target",
            root.join(ETC).join("default.target"),
        )
        .unwrap();
        // An enabled name whose link leads to a real file outside the root:
        // a follower would read it (and believe its btrbk line) or stat it.
        let outside = dir.path().join("elsewhere.service");
        fs::write(&outside, "[Service]\nExecStart=/usr/bin/btrbk run\n").unwrap();
        let outside_link =
            root.join("etc/systemd/system/multi-user.target.wants/elsewhere.service");
        std::os::unix::fs::symlink(&outside, &outside_link).unwrap();
        let mut paths: Vec<PathBuf> = [
            "usr/lib/os-release",
            "var/log/pacman.log",
            "usr/lib/modules",
            "var/lib/pacman/local",
            "var/lib/pacman/local/btrbk-0.32.6-1/desc",
            "etc/systemd/system",
            "etc/systemd/system/timers.target.wants",
            "etc/systemd/system/multi-user.target.wants",
            "etc/systemd/system/sshd.service.d",
            "etc/systemd/system/sshd.service.d/override.conf",
            "usr/lib/systemd/system",
            "usr/lib/systemd/system/timers.target.wants",
            "usr/lib/systemd/system/btrbk.service",
            "usr/lib/systemd/system/btrbk.timer",
            "usr/lib/systemd/system/fstrim.timer",
            "usr/lib/systemd/system/cronie.service",
            "var/lib/systemd/timers/stamp-btrbk.timer",
            "etc/cron.d",
            "etc/cron.d/backup",
            "etc/crontab",
            "etc/btrbk",
            "etc/btrbk/btrbk.conf",
            "etc/systemd/system/backup.target",
            "etc/systemd/system/backup.service",
            "usr/local/bin/backup.sh",
            "usr/local/bin/tool",
            "usr/bin/sh",
            "usr/bin/wrap.sh",
            "usr/lib/systemd/system/sockets.target.wants",
            "usr/lib/systemd/system/snap.socket",
            "usr/lib/systemd/system/snap.service",
        ]
        .iter()
        .map(|r| root.join(r))
        .collect();
        paths.push(outside.clone());
        for p in &paths {
            fs::set_times(p, fs::FileTimes::new().set_accessed(old)).unwrap();
        }
        // Following a symlink updates the link's own atime; no open flag stops
        // that, so no link may be followed at all: not etc/os-release, not an
        // enabled unit, not an alias, not a package's alias.
        let mut links: Vec<PathBuf> = [
            "etc/os-release",
            "etc/systemd/system/timers.target.wants/btrbk.timer",
            "etc/systemd/system/timers.target.wants/fstrim.timer",
            "etc/systemd/system/multi-user.target.wants/sshd.service",
            "etc/systemd/system/default.target",
            "usr/lib/systemd/system/timers.target.wants/shadow.timer",
            "usr/lib/systemd/system/dbus.service",
            "etc/systemd/system/multi-user.target.wants/backup.target",
            "usr/lib/systemd/system/sockets.target.wants/snap.socket",
            "usr/local/bin/tool.sh",
            "bin",
        ]
        .iter()
        .map(|r| root.join(r))
        .collect();
        links.push(outside_link);
        for link in &links {
            fs::set_times_nofollow(
                link,
                fs::FileTimes::new().set_accessed(old).set_modified(old),
            )
            .unwrap();
        }
        let os = inspect(&root);
        // The real probe, on a mount that records access times: no link is
        // read, and what the boot starts, or a program link leads to, is
        // then unknown.
        assert_eq!(
            os.problems,
            ["etc/systemd/system/default.target", "usr/local/bin/tool.sh"].map(|l| format!(
                "{l}: a link, not read: this mount records access times (mount it noatime)"
            ))
        );
        assert_eq!(os.btrbk_at_boot.verdict, BootVerdict::Will);
        assert_eq!(
            os.last_full_upgrade_applied.as_deref(),
            Some("2026-03-14"),
            "it did read"
        );
        assert_eq!(
            os.os_name.as_deref(),
            Some("CachyOS"),
            "via usr/lib/os-release"
        );
        assert_eq!(
            timers(&os),
            ["btrbk.timer", "fstrim.timer", "shadow.timer"],
            "it did list"
        );
        let EnabledUnits::Listed { units } = &os.enabled_units else {
            panic!("{:?}", os.enabled_units)
        };
        assert!(
            units.iter().any(|u| u.name == "elsewhere.service"),
            "recorded by name: {units:?}"
        );
        let runners = &os.btrbk_at_boot.runners;
        let sources: Vec<(&str, Option<&str>)> = runners
            .iter()
            .map(|r| (r.source.as_str(), r.script.as_deref()))
            .collect();
        assert_eq!(
            sources,
            [
                ("backup.service", Some("/usr/local/bin/backup.sh")),
                ("btrbk.service", None),
                ("etc/cron.d/backup", None)
            ],
            "it did read the units, the script and cron, and not the file outside: {runners:?}"
        );
        assert_eq!(
            runners[1].when, "straight after boot (Persistent catch-up)",
            "it did see the stamp: {runners:?}"
        );
        // Every change at once, with what a reader needs to tell a read by
        // inspect from one by anything else on that filesystem (bd 1yg: one
        // unexplained failure in 22 runs; 600 runs since did not reproduce it).
        let now = std::time::SystemTime::now();
        let atime = |m: fs::Metadata| m.accessed().unwrap();
        let mut changed: Vec<String> = Vec::new();
        for p in &paths {
            let after = atime(fs::metadata(p).unwrap());
            if after != old {
                changed.push(format!("{}: {old:?} -> {after:?}", p.display()));
            }
        }
        for link in &links {
            let after = atime(fs::symlink_metadata(link).unwrap());
            if after != old {
                changed.push(format!("the link {}: {old:?} -> {after:?}", link.display()));
            }
        }
        assert!(
            changed.is_empty(),
            "{} access time(s) changed; now {now:?}; filesystem: {}\n{}",
            changed.len(),
            mount_of(dir.path()),
            changed.join("\n")
        );
    }

    /// The `/proc/self/mountinfo` line of the filesystem `path` is on — its
    /// options decide when an access time moves — for a failure message.
    fn mount_of(path: &Path) -> String {
        fs::read_to_string("/proc/self/mountinfo")
            .unwrap_or_default()
            .lines()
            .filter_map(|line| Some((line.split(' ').nth(4)?, line)))
            .filter(|(point, _)| path.starts_with(point))
            .max_by_key(|(point, _)| point.len())
            .map_or_else(
                || "not in /proc/self/mountinfo".into(),
                |(_, line)| line.into(),
            )
    }

    #[test]
    fn a_file_that_needs_an_atime_update_to_read_is_refused() {
        // A file someone else owns cannot be opened O_NOATIME: the open would
        // have to update its access time. /usr/lib/os-release is a regular,
        // root-owned file on every distribution this runs on (/etc/os-release
        // is usually a link to it). Run by root — CI's container — the read
        // runs with this thread's filesystem uid made nobody's.
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = fs::symlink_metadata("/usr/lib/os-release") else {
            testutil::skip("no /usr/lib/os-release on this system");
            return;
        };
        // SAFETY: geteuid() is always safe.
        let euid = unsafe { libc::geteuid() };
        if !meta.is_file() || (euid != 0 && meta.uid() == euid) {
            testutil::skip("/usr/lib/os-release is not a regular file, or is this user's own");
            return;
        }
        let read =
            testutil::as_unprivileged(None, || read_in_root(Path::new("/"), "usr/lib/os-release"));
        assert_eq!(
            read,
            Err(ReadErr::Unreadable(
                "usr/lib/os-release: cannot be read without updating its access time (run as root)"
                    .into()
            ))
        );
        assert_eq!(
            open_error("x", &std::io::Error::from_raw_os_error(libc::ENOENT)),
            format!("x: {}", std::io::Error::from_raw_os_error(libc::ENOENT))
        );
    }

    #[test]
    fn inspect_of_an_empty_root_is_absent_everywhere_and_unreadable_nowhere() {
        let dir = tempfile::tempdir().unwrap();
        let os = inspect(dir.path());
        assert_eq!(os.os_name, None);
        assert_eq!(os.last_full_upgrade_applied, None);
        assert_eq!(os.last_full_upgrade_attempted, None);
        assert_eq!(os.installed, None);
        assert!(os.kernels.is_empty());
        assert!(os.packages.is_empty());
        assert!(!os.log_read && !os.modules_read);
        assert!(
            !os.packages_read,
            "an unread database is not 'nothing installed'"
        );
        assert_eq!(os.enabled_units, EnabledUnits::Listed { units: Vec::new() });
        assert_eq!(os.btrbk_config, BtrbkConfig::Absent);
        assert_eq!(os.btrbk_at_boot, quiet());
        assert!(
            os.problems.is_empty(),
            "absent is not unreadable: {:?}",
            os.problems
        );
        let a = assess(&os, &host("7.2.8"), TODAY, 60);
        assert_eq!(
            a.reasons,
            [
                "last upgrade unknown: var/log/pacman.log is absent",
                "no kernel found: usr/lib/modules is absent"
            ]
        );
        assert!(a.warnings.is_empty(), "{:?}", a.warnings);
    }

    // ---- would booting it run btrbk (bd 1yg) ------------------------------

    #[test]
    fn inspect_reads_whether_booting_it_would_run_btrbk() {
        let dir = tempfile::tempdir().unwrap();
        current_root(dir.path());
        let h = current_host();
        let clean = assess(&inspect(dir.path()), &h, TODAY, 60);
        assert!(
            !clean.stale && clean.warnings.is_empty(),
            "the fixture is current and quiet: {clean:?}"
        );
        assert!(!clean.needs_attention());

        arm_btrbk(dir.path());
        let os = inspect(dir.path());
        assert_eq!(os.btrbk_at_boot.verdict, BootVerdict::Will);
        assert_eq!(
            os.btrbk_at_boot.runners,
            [BtrbkRunner {
                source: "btrbk.service".into(),
                via: Some("btrbk.timer".into()),
                script: None,
                when: "at its next scheduled time after boot".into(),
                config: None,
                config_present: Some(true),
            }]
        );
        let a = assess(&os, &h, TODAY, 60);
        assert_eq!(a.warnings, [WILL_RUN]);
        assert!(!a.stale, "a warning is not staleness: {:?}", a.reasons);
        assert!(a.needs_attention());
        // A stale OS keeps both: its reasons and the warning.
        let a = assess(&os, &host("7.2.8"), TODAY, 60);
        assert!(a.stale);
        assert_eq!(a.warnings, [WILL_RUN]);

        // No config: btrbk would stop at once. Said, but nothing to attend to.
        fs::remove_file(dir.path().join("etc/btrbk/btrbk.conf")).unwrap();
        let os = inspect(dir.path());
        assert_eq!(os.btrbk_at_boot.verdict, BootVerdict::No);
        assert_eq!(
            os.btrbk_at_boot.reasons,
            [
                "btrbk.timer starts btrbk.service, which runs btrbk at its next scheduled time \
                 after boot, but /etc/btrbk.conf and /etc/btrbk/btrbk.conf are absent, so it \
                 stops at once"
            ]
        );
        let a = assess(&os, &h, TODAY, 60);
        assert!(a.warnings.is_empty() && !a.needs_attention(), "{a:?}");
    }

    #[test]
    fn a_may_beside_no_btrbk_config_is_not_a_warning() {
        // bd DAS-Backup-Manager-eg4j.17: every mkinitcpio OS reads "may" from
        // mkinitcpio-generate-shutdown-ramfs.service; with no btrbk config
        // anywhere, `btrbk run` stops before doing anything (eg4j.8's rule).
        let os = |verdict, config| RecoveryOs {
            btrbk_at_boot: BtrbkAtBoot {
                verdict,
                reasons: vec!["r".to_string()],
                runners: Vec::new(),
            },
            btrbk_config: config,
            ..Default::default()
        };
        assert_eq!(
            boot_warning(&os(BootVerdict::May, BtrbkConfig::Absent)),
            None
        );
        // A config present or unknown keeps the warning, and so does "will".
        let present = BtrbkConfig::Present {
            path: "/etc/btrbk.conf".into(),
            size_bytes: 1,
        };
        assert!(boot_warning(&os(BootVerdict::May, present)).is_some());
        let unknown = BtrbkConfig::Unreadable { reason: "x".into() };
        assert!(boot_warning(&os(BootVerdict::May, unknown)).is_some());
        assert!(boot_warning(&os(BootVerdict::Will, BtrbkConfig::Absent)).is_some());
        let a = assess(
            &os(BootVerdict::May, BtrbkConfig::Absent),
            &HostVersions::default(),
            TODAY,
            60,
        );
        assert!(a.warnings.is_empty(), "{a:?}");
    }

    #[test]
    fn boot_warning_says_will_or_may_and_nothing_for_no() {
        let os = |verdict, reasons: &[&str]| RecoveryOs {
            btrbk_at_boot: BtrbkAtBoot {
                verdict,
                reasons: reasons.iter().map(|r| r.to_string()).collect(),
                runners: Vec::new(),
            },
            ..Default::default()
        };
        assert_eq!(
            boot_warning(&os(BootVerdict::Will, &["a", "b"])).as_deref(),
            Some(
                "btrbk will run when this OS boots — a; b: check its config before booting it, \
                 on bare metal or in the update VM"
            )
        );
        assert_eq!(
            boot_warning(&os(BootVerdict::May, &["c"])).as_deref(),
            Some(
                "btrbk may run when this OS boots — c: check what it starts at boot and its btrbk \
                 config before booting it, on bare metal or in the update VM"
            )
        );
        assert_eq!(boot_warning(&os(BootVerdict::No, &["d"])), None);
        // Not read is "may", never safe: what a version-2 record loads as.
        let unread = RecoveryOs::default();
        assert_eq!(
            unread.enabled_units,
            EnabledUnits::Unreadable {
                reason: "not read".into()
            }
        );
        assert_eq!(
            unread.btrbk_config,
            BtrbkConfig::Unreadable {
                reason: "not read".into()
            }
        );
        assert_eq!(
            boot_warning(&unread).as_deref(),
            Some(
                "btrbk may run when this OS boots — not read: check what it starts at boot and \
                 its btrbk config before booting it, on bare metal or in the update VM"
            )
        );
    }

    #[test]
    fn a_unit_listing_that_cannot_be_read_is_unknown_in_the_section_and_may_run() {
        let dir = tempfile::tempdir().unwrap();
        current_root(dir.path());
        arm_btrbk(dir.path());
        let wants = dir.path().join("etc/systemd/system/timers.target.wants");
        fs::set_permissions(&wants, fs::Permissions::from_mode(0o000)).unwrap();
        let h = current_host();
        let e = testutil::as_unprivileged(Some(dir.path()), || {
            inspect_drive("A", dir.path(), &h, TODAY, 60)
        });
        fs::set_permissions(&wants, fs::Permissions::from_mode(0o755)).unwrap();
        let reason = "etc/systemd/system/timers.target.wants: Permission denied (os error 13)";
        let DriveReport::Inspected { os, assessment } = &e.report else {
            panic!("{e:?}")
        };
        assert_eq!(
            os.enabled_units,
            EnabledUnits::Unreadable {
                reason: reason.into()
            }
        );
        assert_eq!(os.problems, [reason]);
        assert_eq!(
            assessment.warnings,
            [format!(
                "btrbk may run when this OS boots — enabled units unknown: {reason}: check what \
                 it starts at boot and its btrbk config before booting it, on bare metal or in \
                 the update VM"
            )]
        );
        let text = format_section(std::slice::from_ref(&e), &h);
        for line in [
            format!("    Enabled timers      unknown: {reason}\n"),
            "    btrbk at boot       may\n".to_string(),
            format!("    Could not read      {reason}\n"),
        ] {
            assert!(text.contains(&line), "missing {line:?} in\n{text}");
        }
        assert!(!text.contains("Enabled timers      none"), "{text}");
        assert_eq!(exit_code(std::slice::from_ref(&e)), 1);
    }

    #[test]
    fn the_stored_shapes_of_the_new_readings_are_the_documented_ones() {
        // recovery-os-vm.sh reads these from the state file (bd 1yg).
        use serde_json::{json, to_value};
        assert_eq!(
            to_value(EnabledUnits::Listed {
                units: vec![EnabledUnit {
                    name: "btrbk.timer".into(),
                    dirs: vec!["etc/systemd/system/timers.target.wants".into()],
                }]
            })
            .unwrap(),
            json!({"state": "listed", "units": [
                {"name": "btrbk.timer", "dirs": ["etc/systemd/system/timers.target.wants"]}
            ]})
        );
        assert_eq!(
            to_value(EnabledUnits::Unreadable { reason: "r".into() }).unwrap(),
            json!({"state": "unreadable", "reason": "r"})
        );
        assert_eq!(
            to_value(BtrbkConfig::Present {
                path: "/etc/btrbk/btrbk.conf".into(),
                size_bytes: 412,
            })
            .unwrap(),
            json!({"state": "present", "path": "/etc/btrbk/btrbk.conf", "size_bytes": 412})
        );
        assert_eq!(
            to_value(BtrbkConfig::Absent).unwrap(),
            json!({"state": "absent"})
        );
        assert_eq!(
            to_value(BtrbkConfig::Unreadable { reason: "r".into() }).unwrap(),
            json!({"state": "unreadable", "reason": "r"})
        );
        assert_eq!(
            to_value(BtrbkAtBoot {
                verdict: BootVerdict::Will,
                reasons: vec!["why".into()],
                runners: vec![BtrbkRunner {
                    source: "btrbk.service".into(),
                    via: Some("btrbk.timer".into()),
                    script: Some("/usr/local/bin/backup.sh".into()),
                    when: "at every boot".into(),
                    config: Some("/opt/x.conf".into()),
                    config_present: Some(true),
                }],
            })
            .unwrap(),
            json!({"verdict": "will", "reasons": ["why"], "runners": [{
                "source": "btrbk.service", "via": "btrbk.timer",
                "script": "/usr/local/bin/backup.sh", "when": "at every boot",
                "config": "/opt/x.conf", "config_present": true
            }]})
        );
        // A runner recorded before scripts were read has no `script`: none.
        let old: BtrbkRunner = serde_json::from_value(json!({
            "source": "btrbk.service", "via": null, "when": "at every boot",
            "config": null, "config_present": true
        }))
        .unwrap();
        assert_eq!(old.script, None);
        for (verdict, word) in [
            (BootVerdict::Will, "will"),
            (BootVerdict::May, "may"),
            (BootVerdict::No, "no"),
        ] {
            assert_eq!(to_value(verdict).unwrap(), json!(word));
            assert_eq!(verdict_word(verdict), word);
        }
        assert_eq!(
            serde_json::from_value::<BtrbkAtBoot>(
                json!({"verdict": "may", "reasons": ["x"], "runners": []})
            )
            .unwrap(),
            BtrbkAtBoot {
                verdict: BootVerdict::May,
                reasons: vec!["x".into()],
                runners: Vec::new(),
            }
        );
        assert!(serde_json::from_value::<BtrbkConfig>(json!({"state": "maybe"})).is_err());
        assert!(
            serde_json::from_value::<BtrbkAtBoot>(
                json!({"verdict": "perhaps", "reasons": [], "runners": []})
            )
            .is_err()
        );
    }

    #[test]
    fn an_unreadable_item_is_reported_as_unreadable_not_absent() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        // A directory where the log should be, a file where the modules are.
        fs::remove_file(dir.path().join("var/log/pacman.log")).unwrap();
        fs::create_dir(dir.path().join("var/log/pacman.log")).unwrap();
        fs::remove_dir_all(dir.path().join("usr/lib/modules")).unwrap();
        write(dir.path(), "usr/lib/modules", "not a directory");
        let os = inspect(dir.path());
        assert!(!os.log_read && !os.modules_read);
        assert!(
            os.problems
                .contains(&"var/log/pacman.log: not a regular file".to_string()),
            "{:?}",
            os.problems
        );
        let modules_problem = os
            .problems
            .iter()
            .find(|p| p.starts_with("usr/lib/modules: "))
            .expect("modules problem")
            .clone();
        let a = assess(&os, &host("7.2.8"), TODAY, 60);
        assert_eq!(
            a.reasons[..2],
            [
                "last upgrade unknown: could not read var/log/pacman.log: not a regular file"
                    .to_string(),
                format!("kernels unknown: could not read {modules_problem}"),
            ]
        );
    }

    #[test]
    fn a_log_without_an_upgrade_line_is_no_date_and_not_a_read_problem() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        write(
            dir.path(),
            "var/log/pacman.log",
            "[2026-03-14T09:30:12+0100] [PACMAN] Running 'pacman -S vim'\n",
        );
        let os = inspect(dir.path());
        assert_eq!(os.last_full_upgrade_applied, None);
        assert_eq!(os.last_full_upgrade_attempted, None);
        assert!(os.log_read);
        assert!(os.problems.is_empty(), "{:?}", os.problems);
        assert_eq!(os.installed.as_deref(), Some("2026-03-14"));
        let a = assess(&os, &host("7.2.8"), TODAY, 60);
        assert_eq!(
            a.reasons[0],
            "never upgraded since install on 2026-03-14 (202 days)"
        );
    }

    fn upgrades(log: &str) -> RecoveryOs {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        write(dir.path(), "var/log/pacman.log", log);
        inspect(dir.path())
    }

    #[test]
    fn only_an_upgrade_whose_transaction_completed_counts_as_applied() {
        // Applied, then a later attempt that never completed (a keyring
        // failure, or answered "n").
        let os = upgrades(
            "[2026-03-14T09:30:12+0100] [PACMAN] Running 'pacman -Syu'\n\
             [2026-03-14T09:30:15+0100] [PACMAN] starting full system upgrade\n\
             [2026-03-14T09:31:00+0100] [ALPM] transaction started\n\
             [2026-03-14T09:32:00+0100] [ALPM] transaction completed\n\
             [2026-10-01T08:00:00+0200] [PACMAN] Running 'pacman -Syu'\n\
             [2026-10-01T08:00:02+0200] [PACMAN] starting full system upgrade\n\
             [2026-10-01T08:00:09+0200] [PACMAN] error: archlinux-keyring: signature is unknown trust\n",
        );
        assert_eq!(os.last_full_upgrade_applied.as_deref(), Some("2026-03-14"));
        assert_eq!(
            os.last_full_upgrade_attempted.as_deref(),
            Some("2026-10-01")
        );
        assert!(!os.last_attempt_completed);

        // Started but never completed: not applied.
        let os = upgrades(
            "[2026-03-14T09:30:15+0100] [PACMAN] starting full system upgrade\n\
             [2026-03-14T09:31:00+0100] [ALPM] transaction started\n\
             [2026-03-14T09:31:05+0100] [ALPM] upgraded foo (1-1 -> 2-1)\n",
        );
        assert_eq!(os.last_full_upgrade_applied, None);
        assert_eq!(
            os.last_full_upgrade_attempted.as_deref(),
            Some("2026-03-14")
        );

        // A completion that belongs to a later invocation is not this one's.
        let os = upgrades(
            "[2026-03-14T09:30:15+0100] [PACMAN] starting full system upgrade\n\
             [2026-03-14T09:40:00+0100] [PACMAN] Running 'pacman -S vim'\n\
             [2026-03-14T09:40:05+0100] [ALPM] transaction completed\n",
        );
        assert_eq!(os.last_full_upgrade_applied, None);

        // An undatable marker closes the window: a completion after it is not
        // credited to the earlier marker.
        let os = upgrades(
            "[2026-03-14T09:30:15+0100] [PACMAN] starting full system upgrade\n\
             [not-a-date] [PACMAN] starting full system upgrade\n\
             [2026-03-14T09:40:05+0100] [ALPM] transaction completed\n",
        );
        assert_eq!(os.last_full_upgrade_applied, None);
        assert_eq!(
            os.last_full_upgrade_attempted.as_deref(),
            Some("2026-03-14")
        );
    }

    #[test]
    fn an_upgrade_the_session_found_nothing_to_do_in_counts_as_applied() {
        let start = "[2026-03-14T09:30:15+0100] [PACMAN] starting full system upgrade\n\
                     [2026-03-14T09:31:00+0100] [ALPM] transaction completed\n\
                     [2026-10-01T08:00:02+0200] [PACMAN] starting full system upgrade\n";
        let nothing = "[2026-10-01T08:00:09+0200] [DAS] full system upgrade: nothing to do\n";
        let os = upgrades(&format!("{start}{nothing}"));
        assert_eq!(os.last_full_upgrade_applied.as_deref(), Some("2026-10-01"));
        assert!(os.last_attempt_completed);

        // Not for an attempt another invocation closed.
        let os = upgrades(&format!(
            "{start}[2026-10-01T08:00:05+0200] [PACMAN] Running 'pacman -S vim'\n{nothing}"
        ));
        assert_eq!(os.last_full_upgrade_applied.as_deref(), Some("2026-03-14"));
        assert!(!os.last_attempt_completed);
    }

    #[test]
    fn a_failed_last_attempt_is_stale_and_says_both_dates() {
        let mut os = os_with(Some(&days_before(TODAY, 3)), &["7.2.1"]);
        os.last_full_upgrade_attempted = Some(TODAY.to_string());
        os.last_attempt_completed = false;
        let a = assess(&os, &host("7.2.8"), TODAY, 60);
        assert!(a.stale);
        assert_eq!(a.age_days, Some(3), "the age is the applied upgrade's");
        assert_eq!(
            a.reasons,
            ["last upgrade attempt 2026-10-02 did not complete; last applied 2026-09-29"]
        );
        let mut never = os_with(None, &["7.2.1"]);
        never.last_full_upgrade_attempted = Some("2026-10-01".into());
        let a = assess(&never, &host("7.2.8"), TODAY, 60);
        assert_eq!(a.age_days, None);
        assert_eq!(
            a.reasons,
            ["no full system upgrade ever completed (last attempt 2026-10-01)"]
        );
    }

    /// The production recovery OSes' log: installed from the live ISO with
    /// `pacman -b`, then never a full upgrade.
    const NEVER_UPGRADED_LOG: &str = "\
[2026-04-12T23:23:05-0500] [PACMAN] Running 'pacman -b /mnt/var/lib/pacman -r /mnt -S base'
[2026-04-12T23:23:06-0500] [ALPM] transaction started
[2026-04-12T23:30:00-0500] [ALPM] installed base (3-2)
[2026-04-12T23:31:00-0500] [ALPM] transaction completed
[2026-05-01T10:00:00-0500] [PACMAN] Running 'pacman -S vim'
[2026-05-01T10:00:05-0500] [ALPM] transaction completed
";

    /// A host the full_root fixture is otherwise current against.
    fn same_host() -> HostVersions {
        HostVersions {
            kernel: Some("6.12.9-1-cachyos".into()),
            btrfs_progs: Some("6.10-1".into()),
        }
    }

    fn install_plus(n: i64) -> String {
        date_of(day_number("2026-04-12").unwrap() + n)
    }

    #[test]
    fn a_never_upgraded_install_is_aged_from_its_install_date() {
        let os = upgrades(NEVER_UPGRADED_LOG);
        assert_eq!(os.installed.as_deref(), Some("2026-04-12"));
        assert_eq!(os.last_full_upgrade_applied, None);
        assert_eq!(os.last_full_upgrade_attempted, None);
        let a = assess(&os, &same_host(), "2026-10-03", 60);
        assert!(a.stale);
        assert_eq!(a.age_days, Some(174));
        assert_eq!(a.age_basis, Some(AgeBasis::Install));
        assert_eq!(
            a.reasons,
            ["never upgraded since install on 2026-04-12 (174 days)"]
        );
        // Ten days after the install it is current: the same threshold.
        let a = assess(&os, &same_host(), &install_plus(10), 60);
        assert_eq!((a.age_days, a.stale), (Some(10), false), "{:?}", a.reasons);
        assert_eq!(a.age_basis, Some(AgeBasis::Install));
        assert!(!assess(&os, &same_host(), &install_plus(60), 60).stale);
        assert_eq!(
            assess(&os, &same_host(), &install_plus(61), 60).reasons,
            ["never upgraded since install on 2026-04-12 (61 days)"]
        );
        // A kernel series behind the host's is stale whatever the age.
        let a = assess(&os, &host("7.2.8"), &install_plus(10), 60);
        assert!(a.stale);
        assert_eq!(
            a.reasons,
            [
                "kernel series 6.12 (6.12.1-1-cachyos) is behind the host's 7.2",
                "btrfs-progs 6.10-1 is older than the host's 6.17-1",
            ]
        );
    }

    #[test]
    fn a_log_whose_first_line_has_no_date_has_no_install_date() {
        let os = upgrades(&format!(
            "garbage before the first entry\n{NEVER_UPGRADED_LOG}"
        ));
        assert_eq!(os.installed, None, "never a later line's date");
        assert!(os.log_read);
        let a = assess(&os, &same_host(), "2026-10-03", 60);
        assert!(a.stale);
        assert_eq!((a.age_days, a.age_basis), (None, None), "no fabricated age");
        assert_eq!(
            a.reasons,
            ["no full system upgrade recorded in var/log/pacman.log"]
        );
        assert_eq!(upgrades("").installed, None, "an empty log");
    }

    #[test]
    fn a_never_upgraded_install_with_a_failed_attempt_says_both() {
        let os = upgrades(&format!(
            "{NEVER_UPGRADED_LOG}\
             [2026-09-30T08:00:00-0500] [PACMAN] Running 'pacman -Syu'\n\
             [2026-09-30T08:00:02-0500] [PACMAN] starting full system upgrade\n\
             [2026-09-30T08:00:09-0500] [PACMAN] error: archlinux-keyring: signature is unknown trust\n"
        ));
        assert_eq!(os.installed.as_deref(), Some("2026-04-12"));
        let a = assess(&os, &same_host(), "2026-10-03", 60);
        assert!(a.stale);
        assert_eq!(
            (a.age_days, a.age_basis),
            (Some(174), Some(AgeBasis::Install))
        );
        assert_eq!(
            a.reasons,
            [
                "install 2026-04-12, never completed an upgrade; last attempt 2026-09-30 did not complete"
            ]
        );
        // Stale even when the install is recent: the attempt failed.
        let a = assess(&os, &same_host(), &install_plus(10), 60);
        assert!(a.stale);
        assert_eq!(a.reasons.len(), 1, "{:?}", a.reasons);
    }

    /// The drive's OS may keep a time zone ahead of the host's (bd
    /// DAS-Backup-Manager-eg4j.44); two days ahead is a wrong clock.
    #[test]
    fn an_upgrade_dated_tomorrow_is_age_0_and_one_dated_later_is_not() {
        let a = assess(
            &os_with(Some("2026-10-03"), &["7.2.1"]),
            &host("7.2.8"),
            TODAY,
            60,
        );
        assert_eq!((a.age_days, a.stale), (Some(0), false), "{:?}", a.reasons);
        let a = assess(
            &os_with(Some("2026-10-04"), &["7.2.1"]),
            &host("7.2.8"),
            TODAY,
            60,
        );
        assert_eq!((a.age_days, a.stale), (None, true));
    }

    #[test]
    fn an_install_date_after_today_or_an_unreadable_today_has_no_age() {
        let mut os = os_with(None, &["7.2.1"]);
        os.installed = Some("2026-10-05".into());
        let a = assess(&os, &host("7.2.8"), TODAY, 60);
        assert!(a.stale);
        assert_eq!((a.age_days, a.age_basis), (None, None));
        assert_eq!(
            a.reasons,
            ["install 2026-10-05 is after today (2026-10-02) — check the clock"]
        );
        os.installed = Some("2026-10-01".into());
        let a = assess(&os, &host("7.2.8"), "garbage", 60);
        assert!(a.stale);
        assert_eq!((a.age_days, a.age_basis), (None, None));
        assert_eq!(a.reasons, ["age unknown: today's date is unreadable"]);
        // An applied upgrade is the basis, however old the install.
        let mut os = os_with(Some(&days_before(TODAY, 5)), &["7.2.1"]);
        os.installed = Some("2020-01-01".into());
        let a = assess(&os, &host("7.2.8"), TODAY, 60);
        assert_eq!(
            (a.age_days, a.age_basis, a.stale),
            (Some(5), Some(AgeBasis::LastAppliedUpgrade), false)
        );
    }

    #[test]
    fn btrfs_progs_older_than_the_host_is_stale_when_both_versions_are_numeric() {
        let up = days_before(TODAY, 1);
        let with = |v: &str, h: &str| {
            let mut os = os_with(Some(&up), &["7.2.1"]);
            os.packages.insert("btrfs-progs".into(), v.into());
            let host = HostVersions {
                kernel: Some("7.2.8".into()),
                btrfs_progs: Some(h.into()),
            };
            assess(&os, &host, TODAY, 60)
        };
        assert_eq!(
            with("6.10-1", "7.1-1").reasons,
            ["btrfs-progs 6.10-1 is older than the host's 7.1-1"]
        );
        assert_eq!(with("6.10-1", "6.10.1-1").reasons.len(), 1, "6.10 < 6.10.1");
        assert!(
            with("7.1-1", "7.1-2").reasons.is_empty(),
            "pkgrel is not compared"
        );
        assert!(with("7.2-1", "7.1-1").reasons.is_empty(), "newer is fine");
        assert!(with("6.10.1-1", "6.10-1").reasons.is_empty());
        assert!(
            with("6.10.r3.gabc-1", "7.1-1").reasons.is_empty(),
            "no verdict"
        );
        assert!(
            with("1:6.0-1", "7.1-1").reasons.is_empty(),
            "an epoch: no verdict"
        );
        assert!(with("6.10-1", "garbage").reasons.is_empty());
        // Not installed or unknown: no verdict from this check.
        let os = os_with(Some(&up), &["7.2.1"]);
        assert!(assess(&os, &host("7.2.8"), TODAY, 60).reasons.is_empty());
        assert_eq!(btrfs_progs_older(Some("6.10-1"), Some("7.1-1")), Some(true));
        assert_eq!(btrfs_progs_older(Some("7.1-1"), Some("7.1-1")), Some(false));
        assert_eq!(btrfs_progs_older(Some("x-1"), Some("7.1-1")), None);
        assert_eq!(btrfs_progs_older(None, Some("7.1-1")), None);
        assert_eq!(btrfs_progs_older(Some("7.1-1"), None), None);
    }

    #[test]
    fn the_old_log_date_format_and_stray_bytes_are_read() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        let mut bytes = b"[2019-05-01 10:22] [PACMAN] starting full system upgrade\n\
                              [2019-05-01 10:25] [ALPM] transaction completed\n"
            .to_vec();
        bytes.extend_from_slice(
            b"\xff\xfe garbage\n[not-a-date] [PACMAN] starting full system upgrade\n",
        );
        fs::write(dir.path().join("var/log/pacman.log"), bytes).unwrap();
        let os = inspect(dir.path());
        assert_eq!(
            os.last_full_upgrade_applied.as_deref(),
            Some("2019-05-01"),
            "an unparsable date is skipped, not taken"
        );
        assert_eq!(
            os.last_full_upgrade_attempted.as_deref(),
            Some("2019-05-01")
        );
    }

    #[test]
    fn os_release_falls_back_to_name_and_strips_quotes() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "etc/os-release", "ID=arch\nNAME='Arch Linux'\n");
        assert_eq!(inspect(dir.path()).os_name.as_deref(), Some("Arch Linux"));
        write(dir.path(), "etc/os-release", "ID=arch\nPRETTY_NAME=\"\"\n");
        let os = inspect(dir.path());
        assert_eq!(os.os_name, None, "an empty name is no name");
    }

    #[test]
    fn a_symlink_that_leaves_the_os_root_is_never_followed() {
        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "os-release", "PRETTY_NAME=\"The Host\"\n");
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("etc")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("os-release"),
            dir.path().join("etc/os-release"),
        )
        .unwrap();
        let os = inspect(dir.path());
        assert_eq!(os.os_name, None, "the host's name must never be reported");
        assert!(
            os.problems
                .iter()
                .any(|p| p.starts_with("etc/os-release: ")
                    && p.ends_with("is a symlink, not followed")),
            "{:?}",
            os.problems
        );
    }

    #[test]
    fn no_symlink_inside_the_root_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        // var/log as a link to a real directory with a log in it.
        let elsewhere = dir.path().join("elsewhere");
        fs::rename(dir.path().join("var/log"), &elsewhere).unwrap();
        std::os::unix::fs::symlink("../elsewhere", dir.path().join("var/log")).unwrap();
        // A kernel entry that is a link is not a kernel.
        std::os::unix::fs::symlink(
            "6.12.1-1-cachyos",
            dir.path().join("usr/lib/modules/9.9.9-linked"),
        )
        .unwrap();
        let os = inspect(dir.path());
        assert_eq!(os.last_full_upgrade_applied, None);
        let var_log = dir.path().join("var/log");
        assert!(
            os.problems.contains(&format!(
                "var/log/pacman.log: {} is a symlink, not followed",
                var_log.display()
            )),
            "{:?}",
            os.problems
        );
        assert_eq!(os.kernels, ["6.12.1-1-cachyos", "6.6.5-2-cachyos-lts"]);
        assert_eq!(
            resolve_in_root(dir.path(), "../etc/passwd"),
            Err(ReadErr::Unreadable(
                "../etc/passwd: not a plain relative path".into()
            ))
        );
        assert_eq!(
            resolve_in_root(dir.path(), "/etc/passwd"),
            Err(ReadErr::Unreadable(
                "/etc/passwd: not a plain relative path".into()
            ))
        );
        assert_eq!(
            resolve_in_root(dir.path(), "usr/lib"),
            Ok(dir.path().join("usr/lib"))
        );
    }

    #[test]
    fn the_open_flags_refuse_a_symlink_and_a_file_posing_as_a_directory() {
        // Defence in depth behind resolve_in_root's lstat walk: a link swapped
        // in afterwards is still not followed, and a directory read never
        // opens a file.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "f", "x");
        std::os::unix::fs::symlink("f", dir.path().join("link")).unwrap();
        fs::create_dir(dir.path().join("d")).unwrap();
        std::os::unix::fs::symlink("d", dir.path().join("dlink")).unwrap();
        let errno = |r: std::io::Result<fs::File>| r.err().and_then(|e| e.raw_os_error());
        assert!(open_noatime(&dir.path().join("f"), FILE_FLAGS).is_ok());
        assert_eq!(
            errno(open_noatime(&dir.path().join("link"), FILE_FLAGS)),
            Some(libc::ELOOP)
        );
        assert!(open_noatime(&dir.path().join("d"), DIR_FLAGS).is_ok());
        assert_eq!(
            errno(open_noatime(&dir.path().join("f"), DIR_FLAGS)),
            Some(libc::ENOTDIR)
        );
        // With O_DIRECTORY set, Linux reports a refused link as ENOTDIR;
        // without O_NOFOLLOW this open would follow the link and succeed.
        assert_eq!(
            errno(open_noatime(&dir.path().join("dlink"), DIR_FLAGS)),
            Some(libc::ENOTDIR)
        );
    }

    #[test]
    fn a_file_is_opened_without_blocking_and_kept_only_if_its_fstat_is_regular() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "f", "x");
        // The descriptor really carries the flags: never blocking, no atime.
        let file = open_noatime(&dir.path().join("f"), FILE_FLAGS).unwrap();
        // SAFETY: F_GETFL only reads the status flags of an open descriptor.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(flags & libc::O_NONBLOCK, libc::O_NONBLOCK, "{flags:#o}");
        assert_eq!(flags & libc::O_NOATIME, libc::O_NOATIME, "{flags:#o}");
        assert!(open_regular(&dir.path().join("f"), "f").is_ok());
        // A FIFO swapped in after the lstat that would have refused it: the
        // open returns at once and its fstat refuses it. A writer stands by
        // so that a regression blocks nothing; it is released either way.
        let fifo = dir.path().join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path; mkfifo only creates the node.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let writer = std::thread::spawn({
            let fifo = fifo.clone();
            move || drop(fs::OpenOptions::new().write(true).open(&fifo).unwrap())
        });
        let got = open_regular(&fifo, "fifo");
        let _release = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        writer.join().unwrap();
        assert_eq!(
            got.err(),
            Some(ReadErr::Unreadable("fifo: not a regular file".into()))
        );
        // The whole read refuses it before opening it, by its lstat.
        assert_eq!(
            read_in_root(dir.path(), "fifo"),
            Err(ReadErr::Unreadable("fifo: not a regular file".into()))
        );
    }

    #[test]
    fn a_regular_etc_os_release_wins_over_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "etc/os-release", "PRETTY_NAME=\"From etc\"\n");
        write(
            dir.path(),
            "usr/lib/os-release",
            "PRETTY_NAME=\"From usr\"\n",
        );
        let os = inspect(dir.path());
        assert_eq!(os.os_name.as_deref(), Some("From etc"));
        assert!(
            !os.problems.iter().any(|p| p.contains("os-release")),
            "{:?}",
            os.problems
        );
    }

    #[test]
    fn a_fifo_in_place_of_the_log_is_refused_without_blocking() {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        let log = dir.path().join("var/log/pacman.log");
        fs::remove_file(&log).unwrap();
        let c = std::ffi::CString::new(log.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // A writer stands ready with an upgrade line, so a read that does open
        // the FIFO gets a date instead of hanging the test.
        let writer = std::thread::spawn({
            let log = log.clone();
            move || {
                let mut f = fs::OpenOptions::new().write(true).open(&log).unwrap();
                let _ = f.write_all(
                    b"[2026-01-01T00:00:00+0000] [PACMAN] starting full system upgrade\n",
                );
            }
        });
        let os = inspect(dir.path());
        // Release the writer when inspect never opened the FIFO.
        let _reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&log)
            .unwrap();
        writer.join().unwrap();
        assert_eq!(
            os.last_full_upgrade_attempted, None,
            "the FIFO must not be read"
        );
        assert!(
            os.problems
                .iter()
                .any(|p| p == "var/log/pacman.log: not a regular file"),
            "{:?}",
            os.problems
        );
    }

    #[test]
    fn packages_are_found_by_directory_name_as_pacman_finds_them() {
        // libalpm names a local entry by its directory (`_alpm_splitname`:
        // name-pkgver-pkgrel) and calls a desc naming another package an
        // inconsistent database. Only a watched name's desc is opened.
        let dir = tempfile::tempdir().unwrap();
        // The directory says linux-cachyos; its desc says otherwise.
        add_pkg(
            dir.path(),
            "linux-cachyos-6.0-1",
            "linux-cachyos-lts",
            "6.0-1",
        );
        // A desc naming btrbk in a directory that names another package is
        // not btrbk, to pacman or to us.
        add_pkg(dir.path(), "odd-dir-name", "btrbk", "0.33.0-1");
        add_pkg(dir.path(), "btrfs-progs-6.10-1", "btrfs-progs", "6.10-1");
        let os = inspect(dir.path());
        assert!(os.packages_read);
        assert_eq!(os.packages.get("linux-cachyos"), None);
        assert_eq!(os.packages.get("btrbk"), None);
        assert_eq!(
            os.packages.get("btrfs-progs").map(String::as_str),
            Some("6.10-1")
        );
        assert_eq!(os.packages.len(), 1, "{:?}", os.packages);
        assert_eq!(
            os.problems,
            vec![
                "var/lib/pacman/local/linux-cachyos-6.0-1/desc: names \
                 linux-cachyos-lts, not linux-cachyos (pacman's database is inconsistent)"
                    .to_string()
            ]
        );
    }

    #[test]
    fn only_a_watched_packages_desc_is_opened() {
        // A desc that cannot be read as a file would be a problem if it were
        // opened: one of a package nobody watches is not, and costs no read.
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("var/lib/pacman/local/vim-9.1-1/desc")).unwrap();
        fs::create_dir_all(dir.path().join("var/lib/pacman/local/nodesc-1-1")).unwrap();
        let os = inspect(dir.path());
        assert!(os.packages_read);
        assert!(os.packages.is_empty(), "{:?}", os.packages);
        assert!(
            !os.problems.iter().any(|p| p.contains("pacman/local")),
            "{:?}",
            os.problems
        );
        // The same damage on a watched package is a problem.
        fs::create_dir_all(dir.path().join("var/lib/pacman/local/btrbk-0.32.6-1/desc")).unwrap();
        fs::create_dir_all(dir.path().join("var/lib/pacman/local/btrfs-progs-6.10-1")).unwrap();
        let os = inspect(dir.path());
        assert_eq!(
            os.problems,
            vec![
                "var/lib/pacman/local/btrbk-0.32.6-1/desc: not a regular file".to_string(),
                "var/lib/pacman/local/btrfs-progs-6.10-1/desc: absent".to_string(),
            ]
        );
        // A desc with no name is not a version of anything.
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "var/lib/pacman/local/btrbk-1-1/desc",
            "%VERSION%\n1-1\n",
        );
        let os = inspect(dir.path());
        assert_eq!(os.packages.get("btrbk"), None);
        assert_eq!(
            os.problems,
            vec!["var/lib/pacman/local/btrbk-1-1/desc: no %NAME% and %VERSION%".to_string()]
        );
    }

    #[test]
    fn a_database_entry_pacman_cannot_name_is_a_problem() {
        // Fewer than two hyphens: libalpm skips it as an invalid entry name,
        // so it might have been anything, a watched package included.
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("var/lib/pacman/local/garbage")).unwrap();
        fs::create_dir_all(dir.path().join("var/lib/pacman/local/a-1")).unwrap();
        fs::create_dir_all(dir.path().join("var/lib/pacman/local/-1-1")).unwrap();
        let os = inspect(dir.path());
        assert_eq!(
            os.problems,
            vec![
                "var/lib/pacman/local/-1-1: not a name-version-release entry".to_string(),
                "var/lib/pacman/local/a-1: not a name-version-release entry".to_string(),
                "var/lib/pacman/local/garbage: not a name-version-release entry".to_string(),
            ]
        );
    }

    #[test]
    fn a_listing_keeps_a_directory_by_its_dirent_type_and_lstats_only_unknown() {
        let never = || -> bool { panic!("lstat called for a typed entry") };
        assert!(listed_dir(libc::DT_DIR, never));
        assert!(!listed_dir(libc::DT_LNK, never));
        assert!(!listed_dir(libc::DT_REG, never));
        assert!(!listed_dir(libc::DT_FIFO, never));
        assert!(listed_dir(libc::DT_UNKNOWN, || true));
        assert!(!listed_dir(libc::DT_UNKNOWN, || false));
    }

    #[test]
    fn a_symlinked_or_file_entry_is_not_a_listed_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("usr/lib/modules/6.12.1-1-cachyos")).unwrap();
        fs::create_dir_all(dir.path().join("elsewhere/7.0.0-1")).unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("elsewhere/7.0.0-1"),
            dir.path().join("usr/lib/modules/7.0.0-1"),
        )
        .unwrap();
        write(dir.path(), "usr/lib/modules/8.0.0-1", "a file\n");
        let os = inspect(dir.path());
        assert_eq!(os.kernels, vec!["6.12.1-1-cachyos".to_string()]);
    }

    #[test]
    fn a_pacman_entry_name_splits_at_its_last_two_hyphens() {
        assert_eq!(
            pacman_entry_name("linux-cachyos-lts-6.6.5-2"),
            Some("linux-cachyos-lts")
        );
        assert_eq!(pacman_entry_name("btrbk-1:0.32.6-1"), Some("btrbk"));
        assert_eq!(pacman_entry_name("a-b-c"), Some("a"));
        for bad in ["", "a", "a-1", "-1-1", "a--1", "a-1-", "a-b-", "--"] {
            assert_eq!(pacman_entry_name(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_desc_without_a_version_is_not_a_version() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "var/lib/pacman/local/btrbk-1/desc",
            "%NAME%\nbtrbk\n\n",
        );
        assert_eq!(inspect(dir.path()).packages.get("btrbk"), None);
    }

    // ---- kernels --------------------------------------------------------

    #[test]
    fn kernel_series_is_major_minor_by_number() {
        assert_eq!(kernel_series("6.12.1-1-cachyos"), Some((6, 12)));
        assert_eq!(kernel_series("7.2"), Some((7, 2)));
        assert_eq!(kernel_series("6.12rc1"), Some((6, 12)));
        assert_eq!(kernel_series("6"), None);
        assert_eq!(kernel_series("6."), None);
        assert_eq!(kernel_series("extramodules-6.12-cachyos"), None);
        assert_eq!(kernel_series(""), None);
    }

    #[test]
    fn the_newest_kernel_is_chosen_numerically() {
        let k = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let list = k(&["6.6.5-2-lts", "6.12.9-1", "6.12.10-1", "extramodules-6.13"]);
        assert_eq!(newest_kernel(&list).map(String::as_str), Some("6.12.10-1"));
        let list = k(&["6.12.1-1", "6.9.1-1"]);
        assert_eq!(newest_kernel(&list).map(String::as_str), Some("6.12.1-1"));
        let list = k(&["5.15.1", "6.1"]);
        assert_eq!(newest_kernel(&list).map(String::as_str), Some("6.1"));
        assert_eq!(newest_kernel(&k(&["extramodules"])), None);
        assert_eq!(newest_kernel(&[]), None);
    }

    // ---- host -----------------------------------------------------------

    #[test]
    fn host_versions_come_from_uname_and_pacman() {
        let r = Scripted::new(&[
            ("uname -r", 0, "7.2.8-1-cachyos\n"),
            ("pacman -Q btrfs-progs", 0, "btrfs-progs 6.17-1\n"),
        ]);
        assert_eq!(host_versions_with(&r), host("7.2.8-1-cachyos"));
        assert_eq!(r.calls(), ["uname -r", "pacman -Q btrfs-progs"]);
    }

    #[test]
    fn a_failed_or_odd_host_probe_is_unknown() {
        let r = Scripted::new(&[]);
        assert_eq!(host_versions_with(&r), HostVersions::default());
        let r = Scripted::new(&[
            ("uname -r", 0, "\n"),
            ("pacman -Q btrfs-progs", 0, "btrfs-progs-git 6.17-1\n"),
        ]);
        assert_eq!(host_versions_with(&r), HostVersions::default());
        let r = Scripted::new(&[
            ("uname -r", 3, "7.2.8\n"),
            ("pacman -Q btrfs-progs", 1, "btrfs-progs 6.17-1\n"),
        ]);
        assert_eq!(host_versions_with(&r), HostVersions::default());
        let r = Scripted::new(&[("pacman -Q btrfs-progs", 0, "btrfs-progs\n")]);
        assert_eq!(host_versions_with(&r).btrfs_progs, None);
    }

    // ---- assess ---------------------------------------------------------

    #[test]
    fn a_recent_upgrade_on_the_host_series_is_current() {
        let os = os_with(Some(&days_before(TODAY, 1)), &["7.2.1-1-cachyos"]);
        let a = assess(&os, &host("7.2.8-1-cachyos"), TODAY, 60);
        assert_eq!(a.age_days, Some(1));
        assert!(!a.stale, "{:?}", a.reasons);
        assert!(a.reasons.is_empty());
    }

    #[test]
    fn age_is_stale_only_past_the_limit() {
        let h = host("7.2.8");
        let at = |n| {
            assess(
                &os_with(Some(&days_before(TODAY, n)), &["7.2.1"]),
                &h,
                TODAY,
                60,
            )
        };
        assert!(!at(60).stale, "exactly the limit is still current");
        let a = at(61);
        assert!(a.stale);
        assert_eq!(a.age_days, Some(61));
        assert_eq!(a.age_basis, Some(AgeBasis::LastAppliedUpgrade));
        assert_eq!(a.reasons, ["last full upgrade 61 days ago (limit 60)"]);
    }

    #[test]
    fn a_kernel_series_behind_the_host_is_stale_and_ahead_is_not() {
        let up = days_before(TODAY, 3);
        let a = assess(
            &os_with(Some(&up), &["6.12.1-1-cachyos"]),
            &host("7.2.8-1-cachyos"),
            TODAY,
            60,
        );
        assert!(a.stale);
        assert_eq!(
            a.reasons,
            ["kernel series 6.12 (6.12.1-1-cachyos) is behind the host's 7.2"]
        );
        let a = assess(&os_with(Some(&up), &["7.1.9"]), &host("7.2.0"), TODAY, 60);
        assert!(a.stale, "a minor series behind counts");
        let a = assess(&os_with(Some(&up), &["7.3.0"]), &host("7.2.8"), TODAY, 60);
        assert!(!a.stale, "{:?}", a.reasons);
        let a = assess(&os_with(Some(&up), &["8.0.1"]), &host("7.9.1"), TODAY, 60);
        assert!(
            !a.stale,
            "a newer major with a lower minor is ahead: {:?}",
            a.reasons
        );
        // The newest of several kernels is the one compared.
        let a = assess(
            &os_with(Some(&up), &["6.6.1", "7.2.0"]),
            &host("7.2.8"),
            TODAY,
            60,
        );
        assert!(!a.stale, "{:?}", a.reasons);
    }

    #[test]
    fn unknown_is_never_current() {
        let h = host("7.2.8");
        let a = assess(&os_with(None, &["7.2.1"]), &h, TODAY, 60);
        assert!(a.stale);
        assert_eq!(a.age_days, None, "no fabricated age");
        assert_eq!(
            a.reasons,
            ["no full system upgrade recorded in var/log/pacman.log"]
        );

        let up = days_before(TODAY, 1);
        let a = assess(&os_with(Some(&up), &[]), &h, TODAY, 60);
        assert_eq!(
            (a.stale, a.reasons.clone()),
            (true, vec!["no kernel found".to_string()])
        );
        let a = assess(&os_with(Some(&up), &["extramodules"]), &h, TODAY, 60);
        assert_eq!(a.reasons, ["kernel version unknown (extramodules)"]);
        let a = assess(
            &os_with(Some(&up), &["7.2.1"]),
            &HostVersions::default(),
            TODAY,
            60,
        );
        assert_eq!(a.reasons, ["host kernel unknown, kernels not compared"]);
        let odd_host = HostVersions {
            kernel: Some("weird".into()),
            btrfs_progs: None,
        };
        let a = assess(&os_with(Some(&up), &["7.2.1"]), &odd_host, TODAY, 60);
        assert_eq!(a.reasons, ["host kernel unknown, kernels not compared"]);
    }

    #[test]
    fn a_date_after_today_or_an_unreadable_today_is_stale_with_no_age() {
        let h = host("7.2.8");
        let a = assess(&os_with(Some("2026-10-05"), &["7.2.1"]), &h, TODAY, 60);
        assert!(a.stale);
        assert_eq!(a.age_days, None);
        assert_eq!(
            a.reasons,
            ["last full upgrade 2026-10-05 is after today (2026-10-02) — check the clock"]
        );
        let a = assess(&os_with(Some("2026-10-01"), &["7.2.1"]), &h, "garbage", 60);
        assert!(a.stale);
        assert_eq!(a.age_days, None);
        assert_eq!(a.reasons, ["age unknown: today's date is unreadable"]);
        let a = assess(&os_with(Some("2026-10-02"), &["7.2.1"]), &h, TODAY, 60);
        assert_eq!((a.age_days, a.stale), (Some(0), false), "same day is age 0");
    }

    // ---- drives and status ----------------------------------------------

    /// A filesystem probe that never knows.
    fn no_uuid(_: &Path) -> Option<String> {
        None
    }

    fn mirror_config(mounts: &[(&str, &str)]) -> Config {
        let mut text = String::from(
            "[general]\nversion = \"0\"\ninstall_prefix = \"/usr\"\ndb_path = \"/x\"\n\
             [init]\nsystem = \"systemd\"\n[schedule]\nincremental = \"03:00\"\nfull = \"Sun 04:00\"\nrandomized_delay_min = 0\n\
             [email]\n[gui]\n\
             [[target]]\nlabel = \"primary\"\nserial = \"P\"\nmount = \"/nonexistent/primary\"\nrole = \"primary\"\n[target.retention]\ndaily = 1\n",
        );
        for (label, mount) in mounts {
            text.push_str(&format!(
                "[[target]]\nlabel = \"{label}\"\nserial = \"S\"\nmount = \"{mount}\"\nrole = \"mirror\"\n[target.retention]\ndaily = 1\n"
            ));
        }
        Config::from_toml(&text).unwrap()
    }

    fn ids(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// bd DAS-Backup-Manager-3nb: the filesystem `status` names for a mounted
    /// drive is what lets the boot reading read its `/home`, a subvolume of
    /// that filesystem, beside its root instead of calling it unknown.
    #[test]
    fn status_reads_a_mount_of_the_drive_s_own_filesystem_where_it_names_that_filesystem() {
        let top = tempfile::tempdir().unwrap();
        let root = top.path().join("@");
        full_root(&root);
        write(
            &root,
            "etc/fstab",
            "UUID=fs-a / btrfs subvol=/@,noatime 0 0\n\
             UUID=fs-a /home btrfs subvol=/@home,noatime 0 0\n",
        );
        write(
            &root,
            "usr/lib/systemd/system/daemon.service",
            "[Service]\nExecStart=/usr/bin/true --profile /home/u/profile.conf\n",
        );
        enable(&root, VENDOR, "multi-user.target.wants", "daemon.service");
        write(&top.path().join("@home"), "u/profile.conf", "level=1\n");
        let cfg = mirror_config(&[("A", top.path().to_str().unwrap())]);
        let is_mounted = |p: &Path| p == top.path();
        let verdict = |uuid: &'static str| {
            let fs_uuid = move |_: &Path| Some(uuid.to_string());
            let entries = status_with(&cfg, &host("7.2.8"), TODAY, &is_mounted, &fs_uuid);
            match &entries[0].report {
                DriveReport::Inspected { os, .. } => {
                    (os.btrbk_at_boot.verdict, os.btrbk_at_boot.reasons.clone())
                }
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(verdict("fs-a"), (BootVerdict::No, vec![]));
        // Another filesystem there: the same fstab line is not its subvolume.
        let (other, why) = verdict("fs-b");
        assert_eq!(other, BootVerdict::May, "{why:?}");
    }

    #[test]
    fn an_fstab_naming_a_partition_the_drive_lacks_is_a_boot_problem() {
        // bd DAS-Backup-Manager-ac82: drive B's fstab still named its ESP by
        // the label it had before the relabel.
        let fstab = "# static file system information\n\
                     UUID=fs-b / btrfs subvol=/@,noatime 0 0\n\
                     LABEL=RECOV-ESP-3 /efi vfat defaults 0 2\n\
                     PARTUUID=gone /data ext4 defaults,nofail 0 2\n\
                     /dev/sdz1 /mnt/x ext4 defaults 0 0\n\
                     tmpfs /tmp tmpfs defaults 0 0\n";
        let have = ids(&["UUID=fs-b", "LABEL=RECOV-ESP-4"]);
        assert_eq!(
            fstab_problems(fstab, &have),
            [
                "etc/fstab mounts /efi from LABEL=RECOV-ESP-3, which no partition of this drive has: its boot stops in emergency mode"
            ],
            "the nofail entry, the device path and the tmpfs are not judged"
        );
        assert!(fstab_problems("LABEL=RECOV-ESP-4 /efi vfat defaults 0 2\n", &have).is_empty());
        // As libmount reads them: quoted, an encoded space, a UUID's case.
        let have = ids(&["UUID=ab12-cd", "LABEL=my disk"]);
        assert!(
            fstab_problems(
                "UUID=\"AB12-CD\" / btrfs defaults 0 0\nLABEL=my\\040disk /d ext4 defaults 0 2\n",
                &have
            )
            .is_empty(),
            "{:?}",
            fstab_problems(
                "UUID=\"AB12-CD\" / btrfs defaults 0 0\nLABEL=my\\040disk /d ext4 defaults 0 2\n",
                &have
            )
        );
    }

    /// One scripted answer: `<program> <last argument>` and its result.
    type Answer<'a> = (&'a str, Result<&'a str, &'a str>);

    /// A scripted host for [`drive_partition_ids_with`]: each command's
    /// answer by its program and last argument, and every command asked.
    fn scripted_ids(answers: &[Answer]) -> (Result<BTreeSet<String>, String>, Vec<String>) {
        let asked = std::cell::RefCell::new(Vec::new());
        let run = |args: &[&str]| -> Result<String, String> {
            let line = args.join(" ");
            asked.borrow_mut().push(line.clone());
            let key = format!("{} {}", args[0], args[args.len() - 1]);
            answers
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, a)| a.map(str::to_string).map_err(str::to_string))
                .unwrap_or_else(|| Err(format!("unscripted: {line}")))
        };
        let r = drive_partition_ids_with(Path::new("/mnt/r"), &run);
        (r, asked.into_inner())
    }

    const LISTED: &str = "LABEL=\"\" UUID=\"\" PARTUUID=\"\" PARTLABEL=\"\" MAJ:MIN=\"8:16\"\n\
                          LABEL=\"RECOV-ESP-1\" UUID=\"ABCD-0003\" PARTUUID=\"5eed0025-0000-4000-8000-000000000025\" PARTLABEL=\"\" MAJ:MIN=\"8:17\"\n\
                          LABEL=\"das-r\" UUID=\"5eed0008-0000-4000-8000-000000000008\" PARTUUID=\"5eed0026-0000-4000-8000-000000000026\" PARTLABEL=\"\" MAJ:MIN=\"8:18\"\n";

    #[test]
    fn the_drive_s_partitions_are_read_from_the_disk_under_the_mount() {
        let (r, asked) = scripted_ids(&[
            ("findmnt /mnt/r", Ok("/dev/sdx2[/@]\n")),
            ("lsblk /dev/sdx2", Ok("sdx\n")),
            ("lsblk /dev/sdx", Ok(LISTED)),
        ]);
        assert_eq!(
            asked,
            [
                "findmnt -n -o SOURCE --target /mnt/r",
                "lsblk -n -d -o PKNAME /dev/sdx2",
                "lsblk -n -P -o LABEL,UUID,PARTUUID,PARTLABEL,MAJ:MIN /dev/sdx",
            ]
        );
        // Review B1 (bd eg4j.19): each PARTUUID also paired with its
        // partition's device number; the disk's own line (a device number
        // and no name) adds nothing, and no bare MAJ:MIN id is made.
        assert_eq!(
            r,
            Ok(ids(&[
                "LABEL=RECOV-ESP-1",
                "UUID=ABCD-0003",
                "PARTUUID=5eed0025-0000-4000-8000-000000000025",
                "PARTUUID-DEV=5eed0025-0000-4000-8000-000000000025@8:17",
                "LABEL=das-r",
                "UUID=5eed0008-0000-4000-8000-000000000008",
                "PARTUUID=5eed0026-0000-4000-8000-000000000026",
                "PARTUUID-DEV=5eed0026-0000-4000-8000-000000000026@8:18",
            ]))
        );
    }

    #[test]
    fn a_step_that_cannot_answer_is_an_error_never_an_empty_set() {
        let ok_mount = ("findmnt /mnt/r", Ok("/dev/sdx2\n"));
        let ok_disk = ("lsblk /dev/sdx2", Ok("sdx\n"));
        let cases: [(&[Answer], &str); 7] = [
            (
                &[("findmnt /mnt/r", Err("findmnt exited with 1"))],
                "findmnt exited with 1",
            ),
            (
                &[("findmnt /mnt/r", Ok("\n"))],
                "no device is mounted at /mnt/r",
            ),
            (
                &[ok_mount, ("lsblk /dev/sdx2", Err("lsblk exited with 32"))],
                "lsblk exited with 32",
            ),
            (
                &[ok_mount, ("lsblk /dev/sdx2", Ok("\n"))],
                "/dev/sdx2 has no parent disk",
            ),
            (
                &[
                    ok_mount,
                    ok_disk,
                    ("lsblk /dev/sdx", Err("lsblk exited with 1")),
                ],
                "lsblk exited with 1",
            ),
            (
                &[ok_mount, ok_disk, ("lsblk /dev/sdx", Ok("\n"))],
                "lsblk named no partition of /dev/sdx",
            ),
            (
                &[
                    ok_mount,
                    ok_disk,
                    (
                        "lsblk /dev/sdx",
                        Ok("LABEL=\"\" UUID=\"\" PARTUUID=\"\" PARTLABEL=\"\" MAJ:MIN=\"8:16\"\n"),
                    ),
                ],
                "lsblk named no partition of /dev/sdx",
            ),
        ];
        for (answers, want) in cases {
            let (r, _) = scripted_ids(answers);
            assert_eq!(r, Err(want.to_string()), "{answers:?}");
        }
    }

    #[test]
    fn partition_ids_are_named_as_an_fstab_names_them() {
        let listed = "LABEL=\"\" UUID=\"\" PARTUUID=\"\" PARTLABEL=\"\"\n\
                      LABEL=\"RECOV-ESP-4\" UUID=\"ABCD-0002\" PARTUUID=\"p-1\" PARTLABEL=\"\"\n\
                      LABEL=\"das-r\" UUID=\"fs-b\" PARTUUID=\"p-2\" PARTLABEL=\"root\"\n";
        assert_eq!(
            partition_ids(listed),
            ids(&[
                "LABEL=RECOV-ESP-4",
                "UUID=ABCD-0002",
                "PARTUUID=p-1",
                "LABEL=das-r",
                "UUID=fs-b",
                "PARTUUID=p-2",
                "PARTLABEL=root",
            ])
        );
    }

    #[test]
    fn the_status_reading_checks_each_drive_s_fstab_against_its_partitions() {
        let a = tempfile::tempdir().unwrap();
        full_root(&a.path().join("@"));
        write(
            &a.path().join("@"),
            "etc/fstab",
            "UUID=fs-a / btrfs subvol=/@ 0 0\nLABEL=RECOV-ESP-3 /efi vfat defaults 0 2\n",
        );
        let cfg = mirror_config(&[("A", a.path().to_str().unwrap())]);
        let read = |drive_ids: &DriveIds| {
            status_noting(
                &cfg,
                &host("7.2"),
                TODAY,
                &|_| true,
                &no_uuid,
                drive_ids,
                &mut |_| {},
            )
        };
        let assessment = |e: &[DriveEntry]| match &e[0].report {
            DriveReport::Inspected { assessment, .. } => assessment.clone(),
            other => panic!("{other:?}"),
        };
        // The drive has the ESP under its new label: a boot problem.
        let entries = read(&|_| Some(Ok(ids(&["UUID=fs-a", "LABEL=RECOV-ESP-4"]))));
        let a1 = assessment(&entries);
        assert_eq!(a1.boot_problems.len(), 1, "{a1:?}");
        assert!(a1.needs_attention());
        assert_eq!(exit_code(&entries), 1);
        let section = format_section(&entries, &host("7.2"));
        assert!(
            section.contains("BOOT PROBLEM        etc/fstab mounts /efi from LABEL=RECOV-ESP-3"),
            "{section}"
        );
        let (status, detail) = classify(&entries, None);
        assert_eq!(status, RecordStatus::Warn);
        assert!(detail.contains("its boot may stop"), "{detail}");
        // Every name resolves: nothing.
        let entries = read(&|_| Some(Ok(ids(&["UUID=fs-a", "LABEL=RECOV-ESP-3"]))));
        assert!(assessment(&entries).boot_problems.is_empty());
        // The partitions cannot be listed: said, not a problem.
        let entries = read(&|_| Some(Err("lsblk exited with 1".into())));
        let a3 = assessment(&entries);
        assert!(a3.boot_problems.is_empty());
        assert_eq!(a3.fstab_unchecked.as_deref(), Some("lsblk exited with 1"));
        assert!(
            format_section(&entries, &host("7.2"))
                .contains("Fstab               not checked: lsblk exited with 1")
        );
    }

    #[test]
    fn a_reading_left_mounted_keeps_its_findings_and_says_why() {
        let found = esp::Findings {
            entries: 2,
            unified: 0,
            problems: vec!["p".into()],
            left_mounted: None,
        };
        let reading = |read: Result<esp::Findings, String>, left: Option<&str>| {
            esp_findings(crate::mount::EspReading {
                read,
                left_mounted: left.map(str::to_string),
            })
        };
        assert_eq!(reading(Ok(found.clone()), None), Ok(found.clone()));
        let kept = reading(Ok(found.clone()), Some("still mounted")).unwrap();
        assert_eq!(kept.left_mounted.as_deref(), Some("still mounted"));
        assert_eq!(kept.problems, found.problems);
        assert_eq!(
            reading(Err("not read".into()), Some("still mounted")),
            Err("not read; still mounted".into())
        );
        assert_eq!(
            reading(Err("not read".into()), None),
            Err("not read".into())
        );
    }

    #[test]
    fn the_status_reading_reads_each_drive_s_esp_and_shows_what_it_found() {
        let a = tempfile::tempdir().unwrap();
        current_root(&a.path().join("@"));
        let mut cfg = mirror_config(&[("A", a.path().to_str().unwrap())]);
        // [0] is the primary.
        cfg.targets[1].esp_partuuid = Some("5eed0025-0000-4000-8000-000000000025".into());
        let read = |drive_ids: &DriveIds, esp: &EspCheck| {
            status_noting_until(
                &cfg,
                &current_host(),
                TODAY,
                &|_| true,
                &no_uuid,
                drive_ids,
                esp,
                &mut |_| {},
                &|| false,
            )
        };
        let assessment = |e: &[DriveEntry]| match &e[0].report {
            DriveReport::Inspected { assessment, .. } => assessment.clone(),
            other => panic!("{other:?}"),
        };
        let listed = |_: &Path| Some(Ok(ids(&["PARTUUID=5eed0025-0000-4000-8000-000000000025"])));
        // The ESP lacks a file an entry names: a boot problem, exit 1, WARN.
        // It is handed this target and this drive's partitions.
        let entries = read(&listed, &|t, ids| {
            Some(Ok(esp::Findings {
                entries: 1,
                left_mounted: None,
                unified: 0,
                problems: vec![format!(
                    "loader entry x.conf names initrd /amd-ucode.img, which this drive's ESP \
                     does not have: that entry does not boot [{} {:?} {:?}]",
                    t.label,
                    t.esp_partuuid,
                    ids.map(|i| i.len())
                )],
            }))
        });
        assert!(
            assessment(&entries).boot_problems[0]
                .ends_with("[A Some(\"5eed0025-0000-4000-8000-000000000025\") Ok(1)]"),
            "{:?}",
            assessment(&entries)
        );
        let a1 = assessment(&entries);
        assert_eq!(a1.boot_problems.len(), 1, "{a1:?}");
        assert_eq!(
            a1.esp.as_deref(),
            Some("checked: 1 loader entry, 1 problem — see BOOT PROBLEM")
        );
        assert_eq!(exit_code(&entries), 1);
        let section = format_section(&entries, &current_host());
        assert!(
            section.contains("BOOT PROBLEM        loader entry x.conf names initrd /amd-ucode.img"),
            "{section}"
        );
        let (status, detail) = classify(&entries, None);
        assert_eq!(status, RecordStatus::Warn);
        assert!(detail.contains("its boot may stop"), "{detail}");
        // Not read: said, never a problem by itself.
        let entries = read(&listed, &|_, _| {
            Some(Err("no `esp_partuuid` is configured".into()))
        });
        let a2 = assessment(&entries);
        assert!(a2.boot_problems.is_empty());
        // esp_not_configured_stays_info: no WARNING for it.
        assert!(a2.warnings.is_empty(), "{:?}", a2.warnings);
        assert_eq!(exit_code(&entries), 0);
        assert!(
            format_section(&entries, &current_host())
                .contains("ESP                 not checked: no `esp_partuuid` is configured"),
            "{}",
            format_section(&entries, &current_host())
        );
        assert_eq!(classify(&entries, None).0, RecordStatus::Ok);
        // esp_not_checked_because_held_is_warn: another program's mount of
        // the ESP, held by a process: not read, and a WARNING.
        let held: &'static str = Box::leak(
            format!(
                "PARTUUID=x is mounted at /run/media/u/E: pid 300 kate holds it — not read ({})",
                crate::mount::ESP_NOT_TAKEN_DOWN
            )
            .into_boxed_str(),
        );
        let entries = read(&listed, &|_, _| Some(Err(held.to_string())));
        let a3 = assessment(&entries);
        assert!(
            a3.warnings
                .iter()
                .any(|w| w.contains("another program's mount of it was not taken down")),
            "{:?}",
            a3.warnings
        );
        assert!(a3.boot_problems.is_empty());
        // Its one-line reason names the ESP, not btrbk (bd
        // DAS-Backup-Manager-eg4j.22).
        assert_eq!(
            classify(&entries, None),
            (
                RecordStatus::Warn,
                "its ESP was not read: see the ESP row — see RECOVERY OS in the report".to_string()
            )
        );
        assert!(
            format_section(&entries, &current_host()).contains("pid 300 kate holds it"),
            "{}",
            format_section(&entries, &current_host())
        );
        // Mounted by another program, the partition's device not told (bd
        // DAS-Backup-Manager-eg4j.22): the same level, its own reason.
        let entries = read(&listed, &|_, _| {
            Some(Err(
                "PARTUUID=x is mounted at /run/media/u/E: no such device — not read (mounted by \
                 another program, its device unknown)"
                    .to_string(),
            ))
        });
        let a4 = assessment(&entries);
        assert!(
            a4.warnings
                .iter()
                .any(|w| w.contains("its device could not be read")),
            "{:?}",
            a4.warnings
        );
        assert!(
            !a4.warnings.iter().any(|w| w.contains("was not taken down")),
            "{:?}",
            a4.warnings
        );
        assert_eq!(classify(&entries, None).0, RecordStatus::Warn);
        // The other ways it goes unread for what is on this machine: each a
        // WARNING that says which (bd DAS-Backup-Manager-eg4j.22).
        for (why, row) in [
            (
                "PARTUUID=x: another partition carries the same PARTUUID; not read",
                "another partition carries its PARTUUID",
            ),
            (
                "PARTUUID=x is mounted at /media/x — another partition with that PARTUUID, or \
                 another filesystem, is mounted there; not read",
                "something else is mounted where it was looked for",
            ),
            (
                "PARTUUID=x: /dev/disk/by-partuuid/x is not a block device — not read (its \
                 device could not be read)",
                "its device could not be read",
            ),
            (
                "PARTUUID=x is mounted at /run/media/u/E: /run/media/u/E will not unmount — not \
                 read (another program's mount of it was not taken down)",
                "another program's mount of it was not taken down",
            ),
        ] {
            let entries = read(&listed, &|_, _| Some(Err(why.to_string())));
            let a = assessment(&entries);
            assert_eq!(
                a.warnings,
                [format!("the ESP was not read: {row} (see the ESP row)")]
            );
            assert_eq!(classify(&entries, None).0, RecordStatus::Warn);
        }
        // Read and complete: said, so it is never mistaken for not asked.
        let entries = read(&listed, &|_, _| {
            Some(Ok(esp::Findings {
                entries: 2,
                left_mounted: None,
                unified: 0,
                problems: Vec::new(),
            }))
        });
        assert_eq!(exit_code(&entries), 0);
        assert!(format_section(&entries, &current_host()).contains(
            "ESP                 checked: 2 loader entries, every file they name is there"
        ));
        // Read, then not taken down (bd DAS-Backup-Manager-s5jv.2): what it
        // found is shown, and that it is still mounted is a WARN of its own.
        let entries = read(&listed, &|_, _| {
            Some(Ok(esp::Findings {
                entries: 2,
                left_mounted: Some("PARTUUID=x is still mounted at /run/das-backup/esp/A".into()),
                unified: 0,
                problems: Vec::new(),
            }))
        });
        let section = format_section(&entries, &current_host());
        assert!(
            section.contains(
                "ESP                 checked: 2 loader entries, every file they name is there"
            ),
            "{section}"
        );
        assert!(
            section.contains(
                "ESP mounted         PARTUUID=x is still mounted at /run/das-backup/esp/A"
            ),
            "{section}"
        );
        assert!(assessment(&entries).boot_problems.is_empty());
        let (status, why) = classify(&entries, None);
        assert_eq!(status, RecordStatus::Warn, "{why}");
        assert!(why.contains("its ESP is still mounted"), "{why}");
        assert!(!why.contains("btrbk may run at boot"), "{why}");
        // The partitions could not be listed: the check is still asked, and
        // told why.
        let entries = read(&|_| Some(Err("lsblk exited with 1".into())), &|_, ids| {
            Some(Err(format!("unlisted: {}", ids.unwrap_err())))
        });
        assert_eq!(
            assessment(&entries).esp.as_deref(),
            Some("not checked: unlisted: lsblk exited with 1")
        );
        // A caller with no way to look shows no row.
        let entries = read(&listed, &|_, _| None);
        assert!(!format_section(&entries, &current_host()).contains("ESP  "));
    }

    #[test]
    fn the_esp_is_asked_only_when_the_mount_is_shown_to_be_the_target() {
        // bd DAS-Backup-Manager-sp78.21: the partitions listed are the disk
        // under whatever is mounted there, so a target with a mount_uuid has
        // its ESP read only when that filesystem is the target's.
        let a = tempfile::tempdir().unwrap();
        current_root(&a.path().join("@"));
        let mut cfg = mirror_config(&[("A", a.path().to_str().unwrap())]);
        cfg.targets[1].mount_uuid = Some("5eed0008-0000-4000-8000-000000000008".into());
        cfg.targets[1].esp_partuuid = Some("5eed0025-0000-4000-8000-000000000025".into());
        let read = |fs: &dyn Fn(&Path) -> Option<String>| {
            let entries = status_noting_until(
                &cfg,
                &current_host(),
                TODAY,
                &|_| true,
                fs,
                &|_| Some(Ok(ids(&["PARTUUID=5eed0025-0000-4000-8000-000000000025"]))),
                &|_, _| {
                    Some(Ok(esp::Findings {
                        entries: 1,
                        left_mounted: None,
                        unified: 0,
                        problems: vec!["asked".into()],
                    }))
                },
                &mut |_| {},
                &|| false,
            );
            match &entries[0].report {
                DriveReport::Inspected { assessment, .. } => assessment.clone(),
                other => panic!("{other:?}"),
            }
        };
        // Another filesystem at the mount point: never asked.
        let other = read(&|_| Some("5eed0099-0000-4000-8000-000000000099".into()));
        assert!(other.boot_problems.is_empty(), "{other:?}");
        assert!(
            other
                .esp
                .as_deref()
                .is_some_and(|e| e.starts_with("not checked:")
                    && e.contains("5eed0099")
                    && e.contains("5eed0008")),
            "{other:?}"
        );
        // What is mounted cannot be told: never asked either.
        let unknown = read(&|_| None);
        assert!(unknown.boot_problems.is_empty(), "{unknown:?}");
        assert!(
            unknown
                .esp
                .as_deref()
                .is_some_and(|e| e.starts_with("not checked:"))
        );
        // The target's own filesystem, in any case: asked.
        let own = read(&|_| Some("5EED0008-0000-4000-8000-000000000008".into()));
        assert_eq!(own.boot_problems, ["asked"], "{own:?}");
    }

    #[test]
    fn check_esp_says_why_without_a_key_or_a_partition_list_and_never_mounts() {
        let cfg = mirror_config(&[("A", "/nonexistent/r/A")]);
        let mut t = cfg.targets[1].clone();
        let none = check_esp(&t, Err("lsblk exited with 1"))
            .unwrap()
            .unwrap_err();
        assert!(none.contains("esp_partuuid"), "{none}");
        let none = check_esp(&t, Ok(&ids(&[]))).unwrap().unwrap_err();
        assert!(none.contains("esp_partuuid"), "{none}");
        t.esp_partuuid = Some("5eed0025-0000-4000-8000-000000000025".into());
        let unlisted = check_esp(&t, Err("lsblk exited with 1"))
            .unwrap()
            .unwrap_err();
        assert!(
            unlisted.contains("could not be listed: lsblk exited with 1"),
            "{unlisted}"
        );
        // A drive that does not list it: refused before any command runs.
        let foreign = check_esp(
            &t,
            Ok(&ids(&["PARTUUID=5eed0099-0000-4000-8000-000000000099"])),
        )
        .unwrap()
        .unwrap_err();
        assert!(
            foreign.contains("not a partition of this drive"),
            "{foreign}"
        );
    }

    #[test]
    fn os_root_is_the_at_subvolume_of_the_mount() {
        assert_eq!(os_root("/mnt/r"), PathBuf::from("/mnt/r/@"));
    }

    #[test]
    fn a_drive_whose_root_is_not_a_directory_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let e = inspect_drive("A", &dir.path().join("@"), &host("7.2"), TODAY, 60);
        assert_eq!(e.label, "A");
        assert!(
            matches!(&e.report, DriveReport::Unreadable(m) if m.contains("not a directory")),
            "{e:?}"
        );
        write(dir.path(), "@", "a file, not a root");
        let e = inspect_drive("A", &dir.path().join("@"), &host("7.2"), TODAY, 60);
        assert!(matches!(e.report, DriveReport::Unreadable(_)), "{e:?}");
    }

    #[test]
    fn a_root_that_is_a_symlink_is_refused_not_followed() {
        // `<mount>/@` pointing at `/` would make the host look like the
        // recovery OS: every containment check would pass against `/`.
        let host_like = tempfile::tempdir().unwrap();
        full_root(host_like.path());
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(host_like.path(), dir.path().join("@")).unwrap();
        let e = inspect_drive("A", &dir.path().join("@"), &host("7.2"), TODAY, 60);
        assert!(
            matches!(&e.report, DriveReport::Unreadable(m) if m.contains("is a symlink")),
            "{e:?}"
        );
    }

    #[test]
    fn status_covers_mirror_targets_only_and_inspects_the_mounted_ones() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let c = tempfile::tempdir().unwrap();
        full_root(&a.path().join("@"));
        let cfg = mirror_config(&[
            ("A", a.path().to_str().unwrap()),
            ("B", b.path().to_str().unwrap()),
            ("C", c.path().to_str().unwrap()),
        ]);
        let mounted = [a.path().to_path_buf(), c.path().to_path_buf()];
        let is_mounted = |p: &Path| mounted.iter().any(|m| m == p);
        let entries = status_with(&cfg, &host("7.2.8"), TODAY, &is_mounted, &no_uuid);
        let labels: Vec<&str> = entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["A", "B", "C"], "the primary is not a recovery OS");
        match &entries[0].report {
            DriveReport::Inspected { os, assessment } => {
                assert_eq!(os.last_full_upgrade_applied.as_deref(), Some("2026-03-14"));
                assert_eq!(assessment.age_days, Some(202));
                assert!(assessment.stale);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(entries[0].root, a.path().join("@"));
        assert_eq!(entries[1].report, DriveReport::NotMounted);
        assert!(
            matches!(entries[2].report, DriveReport::Unreadable(_)),
            "mounted, no @"
        );
    }

    #[test]
    fn status_notes_each_mounted_drive_before_and_after_reading_it() {
        // A bound that kills the run mid-read must still say which drive it
        // was reading, so the first note goes out before the read (bd kbzr).
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        full_root(&a.path().join("@"));
        let cfg = mirror_config(&[
            ("A", a.path().to_str().unwrap()),
            ("B", b.path().to_str().unwrap()),
        ]);
        let mounted = [a.path().to_path_buf()];
        let is_mounted = |p: &Path| mounted.iter().any(|m| m == p);
        let mut notes: Vec<String> = Vec::new();
        let run = status_run_noting(
            &cfg,
            None,
            &host("7.2.8"),
            TODAY,
            1,
            &is_mounted,
            &no_uuid,
            &|_| None,
            &|_, _| None,
            &mut |n| notes.push(n),
        );
        assert_eq!(run.entries.len(), 2);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(
            notes[0],
            format!("reading A at {}", a.path().join("@").display())
        );
        let secs = notes[1]
            .strip_prefix("read A in ")
            .and_then(|r| r.strip_suffix(" s"))
            .unwrap_or_else(|| panic!("{:?}", notes[1]));
        assert!(
            secs.parse::<f64>().is_ok_and(|v| (0.0..60.0).contains(&v)),
            "{secs}"
        );
        assert_eq!(
            secs.split_once('.').map(|(_, f)| f.len()),
            Some(1),
            "{secs}"
        );
    }

    #[test]
    fn exit_code_ranks_unreadable_over_stale_over_current() {
        let entry = |report| DriveEntry {
            label: "x".into(),
            root: PathBuf::new(),
            mount_uuid: None,
            report,
        };
        let current = entry(DriveReport::Inspected {
            os: Box::default(),
            assessment: Assessment::default(),
        });
        let stale = entry(DriveReport::Inspected {
            os: Box::default(),
            assessment: Assessment {
                stale: true,
                ..Default::default()
            },
        });
        let bad = entry(DriveReport::Unreadable("x".into()));
        let off = entry(DriveReport::NotMounted);
        // Current, with a warning: it needs attention all the same.
        let warned = entry(DriveReport::Inspected {
            os: Box::default(),
            assessment: Assessment {
                warnings: vec![WILL_RUN.into()],
                ..Default::default()
            },
        });
        assert_eq!(exit_code(&[]), 0);
        assert_eq!(exit_code(&[current.clone(), off.clone()]), 0);
        assert_eq!(exit_code(&[current.clone(), stale.clone()]), 1);
        assert_eq!(exit_code(&[current.clone(), warned.clone()]), 1);
        assert_eq!(exit_code(&[warned.clone(), off]), 1);
        assert_eq!(exit_code(&[warned, bad.clone()]), 2);
        assert_eq!(exit_code(&[stale.clone(), bad.clone()]), 2);
        assert_eq!(exit_code(&[bad, stale]), 2);
    }

    // ---- report section -------------------------------------------------

    #[test]
    fn the_section_shows_every_reading_and_the_verdict() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        let h = host("7.2.8-1-cachyos");
        let e = inspect_drive("system-recovery-A-2tb", dir.path(), &h, TODAY, 60);
        let text = format_section(&[e], &h);
        let root = dir.path().display();
        let want = format!(
            "RECOVERY OS\n\
             \x20 system-recovery-A-2tb  ({root})\n\
             \x20   OS                  CachyOS\n\
             \x20   Installed           2026-01-02\n\
             \x20   Last full upgrade   2026-03-14\n\
             \x20   Age                 202 days since last applied upgrade\n\
             \x20   Kernel              6.12.1-1-cachyos (host 7.2.8-1-cachyos)\n\
             \x20   btrfs-progs         6.10-1 (host 6.17-1)\n\
             \x20   btrbk               0.32.6-1\n\
             \x20   das-backup-manager  not installed\n\
             \x20   systemd             unknown\n\
             \x20   Enabled timers      fstrim.timer (etc); shadow.timer (usr/lib)\n\
             \x20   btrbk config        none: /etc/btrbk.conf and /etc/btrbk/btrbk.conf are absent\n\
             \x20   btrbk at boot       no\n\
             \x20   Result              STALE — last full upgrade 202 days ago (limit 60); \
             kernel series 6.12 (6.12.1-1-cachyos) is behind the host's 7.2; \
             btrfs-progs 6.10-1 is older than the host's 6.17-1\n"
        );
        assert_eq!(text, want);
    }

    #[test]
    fn the_section_says_unknown_never_blank_and_tells_absent_from_unreadable() {
        // Absent: nothing there at all.
        let dir = tempfile::tempdir().unwrap();
        let e = inspect_drive("B", dir.path(), &HostVersions::default(), TODAY, 60);
        let text = format_section(&[e], &HostVersions::default());
        for line in [
            "    OS                  unknown\n",
            "    Installed           unknown\n",
            "    Last full upgrade   unknown\n",
            "    Age                 unknown\n",
            "    Kernel              unknown (host unknown)\n",
            "    btrfs-progs         unknown (host unknown)\n",
            "    btrbk               unknown\n",
            "    das-backup-manager  unknown\n",
            "    Enabled timers      none\n",
            "    btrbk config        none: /etc/btrbk.conf and /etc/btrbk/btrbk.conf are absent\n",
            "    btrbk at boot       no\n",
            "    Result              STALE — last upgrade unknown: var/log/pacman.log is absent; \
             no kernel found: usr/lib/modules is absent\n",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
        assert!(!text.contains("Could not read"), "{text}");
        assert!(!text.contains("WARNING"), "{text}");
        assert!(!text.contains(" 0 days"), "{text}");

        // Unreadable: there, but it could not be read — said as such.
        full_root(dir.path());
        fs::remove_file(dir.path().join("var/log/pacman.log")).unwrap();
        fs::create_dir(dir.path().join("var/log/pacman.log")).unwrap();
        let e = inspect_drive("B", dir.path(), &host("6.12.9"), TODAY, 60);
        let text = format_section(&[e], &host("6.12.9"));
        for line in [
            "    Last full upgrade   unknown\n",
            "    Could not read      var/log/pacman.log: not a regular file\n",
            "    Result              STALE — last upgrade unknown: could not read \
             var/log/pacman.log: not a regular file",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
    }

    #[test]
    fn the_section_shows_a_failed_last_attempt_beside_the_applied_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        let log = fs::read_to_string(dir.path().join("var/log/pacman.log")).unwrap();
        write(
            dir.path(),
            "var/log/pacman.log",
            &format!("{log}[2026-10-01T08:00:02+0200] [PACMAN] starting full system upgrade\n"),
        );
        let h = host("6.12.9");
        let text = format_section(&[inspect_drive("A", dir.path(), &h, TODAY, 60)], &h);
        assert!(
            text.contains(
                "    Last full upgrade   2026-03-14\n\
                 \x20   Last attempt        2026-10-01 (did not complete)\n\
                 \x20   Age                 202 days since last applied upgrade\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "last upgrade attempt 2026-10-01 did not complete; last applied 2026-03-14"
            ),
            "{text}"
        );
        // No such row when the last attempt completed.
        let done = tempfile::tempdir().unwrap();
        full_root(done.path());
        let text = format_section(&[inspect_drive("A", done.path(), &h, TODAY, 60)], &h);
        assert!(!text.contains("Last attempt"), "{text}");
    }

    #[test]
    fn the_upgrade_row_says_none_recorded_none_completed_or_unknown() {
        let h = host("7.2.8");
        let row = |os: &RecoveryOs| {
            assert!(assess(os, &h, TODAY, 60).stale);
            upgrade_text(os)
        };
        let mut os = os_with(None, &["7.2.1"]);
        os.last_attempt_completed = false;
        assert_eq!(row(&os), "none recorded", "log read, no upgrade in it");
        os.last_full_upgrade_attempted = Some("2026-10-01".into());
        assert_eq!(row(&os), "none completed", "log read, attempts only");
        os.log_read = false;
        assert_eq!(row(&os), "unknown", "log not read");
        os.last_full_upgrade_attempted = None;
        assert_eq!(row(&os), "unknown");
    }

    #[test]
    fn a_btrfs_progs_pair_that_cannot_be_compared_says_so() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        add_pkg(
            dir.path(),
            "btrfs-progs-6.10-1",
            "btrfs-progs",
            "6.10.r3.gabc-1",
        );
        let h = host("6.12.9");
        let text = format_section(&[inspect_drive("A", dir.path(), &h, TODAY, 60)], &h);
        assert!(
            text.contains("    btrfs-progs         6.10.r3.gabc-1 (host 6.17-1; not compared)\n"),
            "{text}"
        );
    }

    #[test]
    fn the_section_marks_current_unmounted_unreadable_and_no_mirrors() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        write(
            dir.path(),
            "var/log/pacman.log",
            &format!(
                "[{d}T01:00:00+0000] [PACMAN] starting full system upgrade\n\
                 [{d}T01:05:00+0000] [ALPM] transaction completed\n",
                d = days_before(TODAY, 1)
            ),
        );
        add_pkg(dir.path(), "btrfs-progs-6.10-1", "btrfs-progs", "6.17-1");
        let h = host("6.12.3-1-cachyos");
        let current = inspect_drive("A", dir.path(), &h, TODAY, 60);
        let off = DriveEntry {
            label: "B".into(),
            root: PathBuf::from("/mnt/b/@"),
            mount_uuid: None,
            report: DriveReport::NotMounted,
        };
        let bad = DriveEntry {
            label: "C".into(),
            root: PathBuf::from("/mnt/c/@"),
            mount_uuid: None,
            report: DriveReport::Unreadable("not a directory".into()),
        };
        let text = format_section(&[current, off, bad], &h);
        assert!(
            text.contains(
                "    Last full upgrade   2026-10-01\n\
                 \x20   Age                 1 day since last applied upgrade\n"
            ),
            "{text}"
        );
        assert!(text.contains("    Result              current\n"), "{text}");
        assert!(text.contains("  B  not mounted\n"), "{text}");
        assert!(
            text.contains("  C  (/mnt/c/@)  UNREADABLE: not a directory\n"),
            "{text}"
        );
        assert_eq!(
            format_section(&[], &h),
            "RECOVERY OS\n  no role = \"mirror\" targets configured\n"
        );
    }

    #[test]
    fn the_section_shows_the_timers_the_config_and_the_warning_before_the_verdict() {
        let dir = tempfile::tempdir().unwrap();
        current_root(dir.path());
        arm_btrbk(dir.path());
        let h = current_host();
        let e = inspect_drive("A", dir.path(), &h, TODAY, 60);
        let text = format_section(std::slice::from_ref(&e), &h);
        let tail = format!(
            "    das-backup-manager  not installed\n\
             \x20   systemd             unknown\n\
             \x20   Enabled timers      btrbk.timer, fstrim.timer (etc); shadow.timer (usr/lib)\n\
             \x20   btrbk config        /etc/btrbk/btrbk.conf ({} bytes)\n\
             \x20   btrbk at boot       will\n\
             \x20   WARNING             {WILL_RUN}\n\
             \x20   Result              current\n",
            BTRBK_CONF_TEXT.len()
        );
        assert!(text.ends_with(&tail), "{text}");
        assert_eq!(
            exit_code(std::slice::from_ref(&e)),
            1,
            "current, and still it needs attention"
        );
        let j = entry_json(&e);
        assert_eq!(j["status"], "current", "a warning is not staleness");
        assert_eq!(j["assessment"]["warnings"], serde_json::json!([WILL_RUN]));
        assert_eq!(j["os"]["btrbk_at_boot"]["verdict"], "will");
        assert_eq!(
            j["os"]["btrbk_at_boot"]["reasons"],
            serde_json::json!([
                "btrbk.timer starts btrbk.service, which runs btrbk at its next scheduled time \
                 after boot, with /etc/btrbk/btrbk.conf present"
            ])
        );
        assert_eq!(
            j["os"]["enabled_units"]["units"][0],
            serde_json::json!({
                "name": "btrbk.timer",
                "dirs": ["etc/systemd/system/timers.target.wants"]
            })
        );
        assert_eq!(
            j["os"]["btrbk_config"],
            serde_json::json!({
                "state": "present",
                "path": "/etc/btrbk/btrbk.conf",
                "size_bytes": BTRBK_CONF_TEXT.len()
            })
        );

        // Without the config: no WARNING row, nothing to attend to, and the
        // row says what was ruled out.
        fs::remove_file(dir.path().join("etc/btrbk/btrbk.conf")).unwrap();
        let e = inspect_drive("A", dir.path(), &h, TODAY, 60);
        let text = format_section(std::slice::from_ref(&e), &h);
        assert!(!text.contains("WARNING"), "{text}");
        for line in [
            "    btrbk config        none: /etc/btrbk.conf and /etc/btrbk/btrbk.conf are absent\n",
            "    btrbk at boot       no — btrbk.timer starts btrbk.service, which runs btrbk at \
             its next scheduled time after boot, but /etc/btrbk.conf and /etc/btrbk/btrbk.conf \
             are absent, so it stops at once\n",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
        assert_eq!(exit_code(std::slice::from_ref(&e)), 0);
        assert_eq!(
            entry_json(&e)["assessment"]["warnings"],
            serde_json::json!([])
        );
    }

    #[test]
    fn the_timers_config_and_boot_rows_say_none_or_unknown_and_never_blank() {
        let unit = |name: &str, dir: &str| EnabledUnit {
            name: name.into(),
            dirs: vec![dir.into()],
        };
        let listed = |units: Vec<EnabledUnit>| EnabledUnits::Listed { units };
        assert_eq!(timers_text(&listed(Vec::new())), "none");
        let units = listed(vec![
            unit("a.timer", "etc/systemd/system/timers.target.wants"),
            unit("b.service", "etc/systemd/system/multi-user.target.wants"),
            unit(
                "c.timer",
                "usr/local/lib/systemd/system/timers.target.wants",
            ),
            unit("d.timer", "usr/lib/systemd/system/timers.target.wants"),
            unit("e.timer", "etc/systemd/system/timers.target.wants"),
        ]);
        assert_eq!(
            timers_text(&units),
            "a.timer, e.timer (etc); c.timer (usr/local/lib); d.timer (usr/lib)"
        );
        assert_eq!(timers_short(&units), "a.timer, c.timer, d.timer, e.timer");
        assert_eq!(
            timers_text(&listed(vec![unit(
                "b.service",
                "etc/systemd/system/x.target.wants"
            )])),
            "none",
            "services are units, not timers"
        );
        assert_eq!(timers_short(&listed(Vec::new())), "none");
        let unknown = EnabledUnits::Unreadable { reason: "r".into() };
        assert_eq!(timers_text(&unknown), "unknown: r");
        assert_eq!(timers_short(&unknown), "unknown");
        let present = |size_bytes| BtrbkConfig::Present {
            path: "/etc/btrbk.conf".into(),
            size_bytes,
        };
        assert_eq!(btrbk_config_text(&present(1)), "/etc/btrbk.conf (1 byte)");
        assert_eq!(btrbk_config_text(&present(0)), "/etc/btrbk.conf (0 bytes)");
        assert_eq!(
            btrbk_config_text(&present(2048)),
            "/etc/btrbk.conf (2048 bytes)"
        );
        assert_eq!(
            btrbk_config_text(&BtrbkConfig::Absent),
            "none: /etc/btrbk.conf and /etc/btrbk/btrbk.conf are absent"
        );
        assert_eq!(
            btrbk_config_text(&BtrbkConfig::Unreadable { reason: "r".into() }),
            "unknown: r"
        );
        let at = |verdict, reasons: &[&str]| BtrbkAtBoot {
            verdict,
            reasons: reasons.iter().map(|r| r.to_string()).collect(),
            runners: Vec::new(),
        };
        assert_eq!(at_boot_text(&at(BootVerdict::No, &[])), "no");
        assert_eq!(at_boot_text(&at(BootVerdict::No, &["x", "y"])), "no — x; y");
        assert_eq!(at_boot_text(&at(BootVerdict::Will, &["x"])), "will");
        assert_eq!(at_boot_text(&at(BootVerdict::May, &["x"])), "may");
    }

    // ---- state and health -----------------------------------------------

    fn inspected(label: &str, root: &Path) -> DriveEntry {
        inspect_drive(label, root, &host("7.2.8"), TODAY, 60)
    }

    #[test]
    fn epoch_formats_as_utc_minutes() {
        assert_eq!(format_epoch_utc(0), "1970-01-01 00:00 UTC");
        // 2026-10-03 03:20:59 UTC
        let day = day_number("2026-10-03").unwrap();
        assert_eq!(
            format_epoch_utc(day * 86_400 + 3 * 3600 + 20 * 60 + 59),
            "2026-10-03 03:20 UTC"
        );
    }

    #[test]
    fn state_round_trips_keeps_unmounted_drives_and_is_world_readable() {
        let roots = tempfile::tempdir().unwrap();
        full_root(&roots.path().join("a"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery-os.json");
        assert_eq!(
            load_state(&path),
            Ok(None),
            "no file is no record, not an error"
        );

        let a = inspected("A", &roots.path().join("a"));
        let b_bad = DriveEntry {
            label: "B".into(),
            root: PathBuf::from("/mnt/b/@"),
            mount_uuid: None,
            report: DriveReport::Unreadable("not a directory".into()),
        };
        write_state(&path, &[a.clone(), b_bad], 1000).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let st = load_state(&path).unwrap().unwrap();
        assert_eq!(st.schema_version, 4);
        let DriveReport::Inspected { os, .. } = &a.report else {
            panic!()
        };
        assert_eq!(timers(os), ["fstrim.timer", "shadow.timer"], "kept as read");
        assert_eq!(
            st.drives["A"],
            StoredDrive {
                checked_epoch: 1000,
                mount_uuid: None,
                os: Some(RecoveryOs::clone(os)),
                error: None
            }
        );
        assert_eq!(
            st.drives["B"],
            StoredDrive {
                checked_epoch: 1000,
                mount_uuid: None,
                os: None,
                error: Some("not a directory".into())
            }
        );

        // Next run: A is not mounted, B is. A's record survives untouched.
        let b = inspected("B", &roots.path().join("a"));
        let a_off = DriveEntry {
            label: "A".into(),
            root: PathBuf::new(),
            mount_uuid: None,
            report: DriveReport::NotMounted,
        };
        write_state(&path, &[a_off, b], 2000).unwrap();
        let st = load_state(&path).unwrap().unwrap();
        assert_eq!(st.drives["A"].checked_epoch, 1000);
        assert_eq!(st.drives["B"].checked_epoch, 2000);
        assert_eq!(st.drives["B"].error, None);
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["recovery-os.json"], "no temp file left behind");
    }

    #[test]
    fn a_state_that_cannot_be_written_is_an_error_that_names_its_file_once() {
        let roots = tempfile::tempdir().unwrap();
        full_root(&roots.path().join("a"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery-os.json");
        let a = inspected("A", &roots.path().join("a"));
        write_state(&path, std::slice::from_ref(&a), 1000).unwrap();
        crate::fsutil::testing::unreplaceable(&path);

        let err = write_state(&path, &[a], 2000).unwrap_err();

        assert!(
            err.starts_with(&format!("cannot write {}: ", path.display())),
            "{err}"
        );
        assert_eq!(
            err.matches(&path.display().to_string()).count(),
            1,
            "the path, once: {err}"
        );
        assert_eq!(
            load_state(&path).unwrap().unwrap().drives["A"].checked_epoch,
            1000
        );
    }

    #[test]
    fn a_corrupt_or_unreadable_state_is_an_error_and_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery-os.json");
        fs::write(&path, "{not json").unwrap();
        assert!(load_state(&path).unwrap_err().contains("recovery-os.json"));
        let e = DriveEntry {
            label: "A".into(),
            root: PathBuf::new(),
            mount_uuid: None,
            report: DriveReport::NotMounted,
        };
        let err = write_state(&path, &[e], 5).unwrap_err();
        assert!(
            err.contains(&format!(
                "remove it to start over: rm -- '{}'",
                path.display()
            )),
            "{err}"
        );
        assert!(!err.contains('\n'), "one line, for the run report: {err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "{not json");
        let as_dir = dir.path().join("d");
        fs::create_dir(&as_dir).unwrap();
        assert!(load_state(&as_dir).is_err());
    }

    #[test]
    fn a_reading_dated_now_is_judged_and_one_a_second_later_is_not() {
        let cfg = mirror_config(&[("A", "/nonexistent/a")]);
        let mut drives = BTreeMap::new();
        drives.insert(
            "A".into(),
            StoredDrive {
                checked_epoch: 1000,
                mount_uuid: None,
                os: Some(os_with(Some(&days_before(TODAY, 2)), &["7.2.1"])),
                error: None,
            },
        );
        let state = Ok(Some(StoredState {
            schema_version: STATE_SCHEMA_VERSION,
            drives,
        }));
        let at = |now| judge_records(&cfg, &state, &|| host("7.2.8"), TODAY, now).remove(0);
        assert!(matches!(at(1000).outcome, RecordOutcome::Judged { .. }));
        assert!(
            matches!(at(999).outcome, RecordOutcome::NotChecked { why } if why.contains("after now"))
        );
    }

    #[test]
    fn health_reads_live_when_mounted_and_the_stored_record_otherwise() {
        let a = tempfile::tempdir().unwrap();
        full_root(&a.path().join("@"));
        let cfg = mirror_config(&[
            ("A", a.path().to_str().unwrap()),
            ("B", "/nonexistent/b"),
            ("C", "/nonexistent/c"),
            ("D", "/nonexistent/d"),
        ]);
        let mut fresh = os_with(Some(&days_before(TODAY, 2)), &["7.2.1"]);
        fresh.packages.insert("btrfs-progs".into(), "6.17-1".into());
        let checked = day_number("2026-10-01").unwrap() * 86_400 + 3 * 3600 + 20 * 60;
        let mut drives = BTreeMap::new();
        drives.insert(
            "B".into(),
            StoredDrive {
                checked_epoch: checked,
                mount_uuid: None,
                os: Some(fresh),
                error: None,
            },
        );
        drives.insert(
            "C".into(),
            StoredDrive {
                checked_epoch: checked,
                mount_uuid: None,
                os: None,
                error: Some("not a directory".into()),
            },
        );
        let state = Ok(Some(StoredState {
            schema_version: STATE_SCHEMA_VERSION,
            drives,
        }));
        let is_mounted = |p: &Path| p == a.path();
        let h = health_with(&cfg, &state, &|| host("7.2.8"), TODAY, &is_mounted);
        assert_eq!(
            h.lines,
            [
                "A (live): installed 2026-01-02, last full upgrade 2026-03-14, age 202 days \
                 since last applied upgrade, kernel 6.12.1-1-cachyos, enabled timers fstrim.timer, \
                 shadow.timer, btrbk at boot no — STALE: last full upgrade 202 days ago (limit 60); \
                 kernel series 6.12 \
                 (6.12.1-1-cachyos) is behind the host's 7.2; btrfs-progs 6.10-1 is older \
                 than the host's 6.17-1",
                "B (as of 2026-10-01 03:20 UTC): installed unknown, last full upgrade 2026-09-30, \
                 age 2 days since last applied upgrade, kernel 7.2.1, enabled timers none, btrbk at \
                 boot no — current",
                "C (as of 2026-10-01 03:20 UTC): OS root unreadable: not a directory",
                "D: not mounted and never checked",
            ]
        );
        assert_eq!(
            h.warnings,
            [
                "Recovery OS on 'A' is STALE: last full upgrade 202 days ago (limit 60); \
                 kernel series 6.12 (6.12.1-1-cachyos) is behind the host's 7.2; \
                 btrfs-progs 6.10-1 is older than the host's 6.17-1",
                "Recovery OS on 'C' could not be read: not a directory",
                "Recovery OS on 'D' has never been checked",
            ]
        );
    }

    #[test]
    fn health_reads_no_drive_while_a_job_holds_the_targets() {
        // The mount point exists and holds nothing readable as an OS: a live
        // read of it would answer "OS root unreadable".
        let a = tempfile::tempdir().unwrap();
        let cfg = mirror_config(&[("A", a.path().to_str().unwrap()), ("D", "/nonexistent/d")]);
        let mut drives = BTreeMap::new();
        drives.insert(
            "A".into(),
            StoredDrive {
                checked_epoch: 0,
                mount_uuid: None,
                os: Some(os_with(Some(&days_before(TODAY, 2)), &["7.2.1"])),
                error: None,
            },
        );
        let state = Ok(Some(StoredState {
            schema_version: STATE_SCHEMA_VERSION,
            drives,
        }));
        let h = health_reading(&cfg, &state, &|| host("7.2.8"), TODAY, &|_| true, true);
        assert_eq!(
            h.lines,
            [
                "A (as of 1970-01-01 00:00 UTC): installed unknown, last full upgrade \
                 2026-09-30, age 2 days since last applied upgrade, kernel 7.2.1, enabled \
                 timers none, btrbk at boot no — current",
                "D: held by a running job and never checked",
            ]
        );
        assert_eq!(h.warnings, ["Recovery OS on 'D' has never been checked"]);

        let h = health_reading(
            &cfg,
            &Err("bad json".into()),
            &|| host("7.2.8"),
            TODAY,
            &|_| true,
            true,
        );
        assert_eq!(
            h.lines,
            [
                "A: held by a running job; stored record unreadable: bad json",
                "D: held by a running job; stored record unreadable: bad json",
            ]
        );
    }

    #[test]
    fn health_recomputes_age_from_today_and_reports_an_unreadable_record() {
        let cfg = mirror_config(&[("B", "/nonexistent/b")]);
        let mut drives = BTreeMap::new();
        drives.insert(
            "B".into(),
            StoredDrive {
                checked_epoch: 0,
                mount_uuid: None,
                os: Some(os_with(Some("2026-08-01"), &["7.2.1"])),
                error: None,
            },
        );
        let state = Ok(Some(StoredState {
            schema_version: STATE_SCHEMA_VERSION,
            drives,
        }));
        let h = health_with(&cfg, &state, &|| host("7.2.8"), TODAY, &|_| false);
        assert_eq!(
            h.warnings,
            ["Recovery OS on 'B' is STALE: last full upgrade 62 days ago (limit 60)"]
        );

        let h = health_with(
            &cfg,
            &Err("bad json".into()),
            &|| host("7.2.8"),
            TODAY,
            &|_| false,
        );
        assert_eq!(
            h.lines,
            ["B: not mounted; stored record unreadable: bad json"]
        );
        assert_eq!(h.warnings, ["Recovery OS state unreadable: bad json"]);

        let h = health_with(&cfg, &Ok(None), &|| host("7.2.8"), TODAY, &|_| false);
        assert_eq!(h.warnings, ["Recovery OS on 'B' has never been checked"]);

        let none = mirror_config(&[]);
        assert_eq!(
            health_with(&none, &Ok(None), &|| host("7.2.8"), TODAY, &|_| false),
            RecoveryHealth::default()
        );
    }

    #[test]
    fn the_health_line_counts_what_could_not_be_read() {
        let cfg = mirror_config(&[("B", "/nonexistent/b")]);
        let mut os = os_with(Some(TODAY), &["7.2.1"]);
        os.problems = vec!["var/log/x: denied".into(), "usr/lib/y: denied".into()];
        let mut drives = BTreeMap::new();
        drives.insert(
            "B".into(),
            StoredDrive {
                checked_epoch: 0,
                mount_uuid: None,
                os: Some(os.clone()),
                error: None,
            },
        );
        let state = Ok(Some(StoredState {
            schema_version: STATE_SCHEMA_VERSION,
            drives,
        }));
        let h = health_with(&cfg, &state, &|| host("7.2.8"), TODAY, &|_| false);
        assert_eq!(
            h.lines,
            [
                "B (as of 1970-01-01 00:00 UTC): installed unknown, last full upgrade 2026-10-02, \
                 age 0 days since last applied upgrade, kernel 7.2.1, enabled timers none, btrbk at \
                 boot no — current; 2 paths unreadable"
            ]
        );
        os.problems.truncate(1);
        assert!(
            summary("B", "live", &os, &Assessment::default())
                .ends_with("— current; 1 path unreadable")
        );
        os.problems.clear();
        assert!(summary("B", "live", &os, &Assessment::default()).ends_with("— current"));
    }

    #[test]
    fn health_shows_the_enabled_timers_and_warns_when_btrbk_would_run_at_boot() {
        let a = tempfile::tempdir().unwrap();
        current_root(&a.path().join("@"));
        arm_btrbk(&a.path().join("@"));
        let cfg = mirror_config(&[
            ("A", a.path().to_str().unwrap()),
            ("B", "/nonexistent/b"),
            ("C", "/nonexistent/c"),
        ]);
        let timer = |name: &str| EnabledUnit {
            name: name.into(),
            dirs: vec!["etc/systemd/system/timers.target.wants".into()],
        };
        // A stored reading whose boot will run btrbk...
        let mut armed = os_with(Some(TODAY), &["7.2.1"]);
        armed.enabled_units = EnabledUnits::Listed {
            units: vec![timer("btrbk.timer"), timer("fstrim.timer")],
        };
        armed.btrbk_at_boot = BtrbkAtBoot {
            verdict: BootVerdict::Will,
            reasons: vec!["stored reason".into()],
            runners: Vec::new(),
        };
        // ...and one whose units could not be listed: it may.
        let mut unknown = os_with(Some(TODAY), &["7.2.1"]);
        unknown.enabled_units = EnabledUnits::Unreadable {
            reason: "etc/systemd/system: denied".into(),
        };
        // Its config unknown too: a "may" beside no config at all is no
        // warning (bd DAS-Backup-Manager-eg4j.17).
        unknown.btrbk_config = BtrbkConfig::Unreadable {
            reason: "etc: denied".into(),
        };
        unknown.btrbk_at_boot = BtrbkAtBoot {
            verdict: BootVerdict::May,
            reasons: vec!["enabled units unknown: etc/systemd/system: denied".into()],
            runners: Vec::new(),
        };
        unknown.problems = vec!["etc/systemd/system: denied".into()];
        let mut drives = BTreeMap::new();
        for (label, os) in [("B", armed), ("C", unknown)] {
            drives.insert(
                label.to_string(),
                StoredDrive {
                    checked_epoch: 0,
                    mount_uuid: None,
                    os: Some(os),
                    error: None,
                },
            );
        }
        let state = Ok(Some(StoredState {
            schema_version: STATE_SCHEMA_VERSION,
            drives,
        }));
        let is_mounted = |p: &Path| p == a.path();
        let h = health_with(&cfg, &state, &current_host, TODAY, &is_mounted);
        let when = "as of 1970-01-01 00:00 UTC";
        assert_eq!(
            h.lines,
            [
                format!(
                    "A (live): installed {d}, last full upgrade {d}, age 1 day since last \
                     applied upgrade, kernel 6.12.1-1-cachyos, enabled timers btrbk.timer, \
                     fstrim.timer, shadow.timer, btrbk at boot will — current",
                    d = days_before(TODAY, 1)
                ),
                format!(
                    "B ({when}): installed unknown, last full upgrade 2026-10-02, age 0 days \
                     since last applied upgrade, kernel 7.2.1, enabled timers btrbk.timer, \
                     fstrim.timer, btrbk at boot will — current"
                ),
                format!(
                    "C ({when}): installed unknown, last full upgrade 2026-10-02, age 0 days \
                     since last applied upgrade, kernel 7.2.1, enabled timers unknown, btrbk at \
                     boot may — current; 1 path unreadable"
                ),
            ]
        );
        assert_eq!(
            h.warnings,
            [
                format!("Recovery OS on 'A': {WILL_RUN}"),
                "Recovery OS on 'B': btrbk will run when this OS boots — stored reason: check its \
                 config before booting it, on bare metal or in the update VM"
                    .to_string(),
                "Recovery OS on 'C': btrbk may run when this OS boots — enabled units unknown: \
                 etc/systemd/system: denied: check what it starts at boot and its btrbk config \
                 before booting it, on bare metal or in the update VM"
                    .to_string(),
            ]
        );
    }

    #[test]
    fn health_probes_the_host_once_and_only_when_there_is_a_mirror() {
        let calls = std::cell::Cell::new(0);
        let probe = || {
            calls.set(calls.get() + 1);
            host("7.2.8")
        };
        let none = mirror_config(&[]);
        health_with(&none, &Ok(None), &probe, TODAY, &|_| false);
        assert_eq!(calls.get(), 0, "no mirror target: no uname, no pacman");
        // Never checked: nothing to compare, so no probe either.
        let two = mirror_config(&[("A", "/nonexistent/a"), ("B", "/nonexistent/b")]);
        health_with(&two, &Ok(None), &probe, TODAY, &|_| false);
        assert_eq!(calls.get(), 0);
        let mut drives = BTreeMap::new();
        for l in ["A", "B"] {
            drives.insert(
                l.to_string(),
                StoredDrive {
                    checked_epoch: 0,
                    mount_uuid: None,
                    os: Some(os_with(Some(TODAY), &["7.2.1"])),
                    error: None,
                },
            );
        }
        let state = Ok(Some(StoredState {
            schema_version: STATE_SCHEMA_VERSION,
            drives,
        }));
        let h = health_with(&two, &state, &probe, TODAY, &|_| false);
        assert_eq!(calls.get(), 1, "two drives, one probe");
        assert!(h.warnings.is_empty(), "{:?}", h.warnings);
    }

    #[test]
    fn the_max_age_from_config_is_the_one_used() {
        let mut cfg = mirror_config(&[("B", "/nonexistent/b")]);
        cfg.recovery_os.max_age_days = 70;
        let mut drives = BTreeMap::new();
        drives.insert(
            "B".into(),
            StoredDrive {
                checked_epoch: 0,
                mount_uuid: None,
                os: Some(os_with(Some("2026-08-01"), &["7.2.1"])),
                error: None,
            },
        );
        let state = Ok(Some(StoredState {
            schema_version: STATE_SCHEMA_VERSION,
            drives,
        }));
        let h = health_with(&cfg, &state, &|| host("7.2.8"), TODAY, &|_| false);
        assert!(h.warnings.is_empty(), "{:?}", h.warnings);
    }

    // ---- the command cores ----------------------------------------------

    #[test]
    fn status_run_writes_the_state_and_ranks_the_exit_code() {
        let a = tempfile::tempdir().unwrap();
        full_root(&a.path().join("@"));
        let cfg = mirror_config(&[("A", a.path().to_str().unwrap()), ("B", "/nonexistent/b")]);
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("recovery-os.json");
        let is_mounted = |p: &Path| p == a.path();
        let run = status_run_with(
            &cfg,
            Some(&state),
            &host("7.2.8"),
            TODAY,
            77,
            &is_mounted,
            &no_uuid,
        );
        assert_eq!(run.code, 1, "A is stale");
        assert_eq!(run.state_error, None);
        assert_eq!(run.entries.len(), 2);
        let st = load_state(&state).unwrap().unwrap();
        assert_eq!(st.drives.keys().collect::<Vec<_>>(), ["A"]);
        assert_eq!(st.drives["A"].checked_epoch, 77);

        // Without --state-file nothing is written.
        let other = dir.path().join("none.json");
        let run = status_run_with(&cfg, None, &host("7.2.8"), TODAY, 78, &is_mounted, &no_uuid);
        assert_eq!(run.code, 1);
        assert!(!other.exists());
        assert_eq!(
            load_state(&state).unwrap().unwrap().drives["A"].checked_epoch,
            77
        );

        // A state file that cannot be written is exit 2, and says why.
        let bad = dir.path().join("missing-dir/recovery-os.json");
        let run = status_run_with(
            &cfg,
            Some(&bad),
            &host("7.2.8"),
            TODAY,
            79,
            &|_| false,
            &no_uuid,
        );
        assert_eq!(run.code, 2);
        assert!(run.state_error.unwrap().contains("missing-dir"));
    }

    #[test]
    fn status_run_with_everything_unmounted_is_zero() {
        let cfg = mirror_config(&[("A", "/nonexistent/a")]);
        let run = status_run_with(&cfg, None, &host("7.2.8"), TODAY, 1, &|_| false, &no_uuid);
        assert_eq!(
            (run.code, run.entries[0].report.clone()),
            (0, DriveReport::NotMounted)
        );
    }

    // ---- the filesystem a reading was made of (bd DAS-Backup-Manager-df0) --

    /// Each mounted drive's record names the filesystem that was mounted
    /// there when it was read, also when its OS root could not be read; a
    /// drive that was not mounted is never asked about.
    #[test]
    fn status_records_the_filesystem_each_reading_was_made_of() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        full_root(&a.path().join("@"));
        let cfg = mirror_config(&[
            ("A", a.path().to_str().unwrap()),
            ("B", b.path().to_str().unwrap()),
            ("C", "/nonexistent/c"),
        ]);
        let is_mounted = |p: &Path| p == a.path() || p == b.path();
        let asked = std::cell::RefCell::new(Vec::new());
        let fs_uuid = |p: &Path| {
            asked.borrow_mut().push(p.to_path_buf());
            if p == a.path() {
                Some("uuid-a".to_string())
            } else {
                Some("uuid-b".to_string())
            }
        };
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("recovery-os.json");
        let run = status_run_with(
            &cfg,
            Some(&state),
            &host("7.2.8"),
            TODAY,
            5,
            &is_mounted,
            &fs_uuid,
        );
        assert_eq!(run.state_error, None);
        let uuids: Vec<Option<&str>> = run
            .entries
            .iter()
            .map(|e| e.mount_uuid.as_deref())
            .collect();
        assert_eq!(uuids, [Some("uuid-a"), Some("uuid-b"), None]);
        assert!(
            matches!(run.entries[1].report, DriveReport::Unreadable(_)),
            "no @"
        );
        // `status --json` says so too.
        assert_eq!(entry_json(&run.entries[0])["mount_uuid"], "uuid-a");
        assert!(entry_json(&run.entries[2])["mount_uuid"].is_null());
        assert_eq!(
            *asked.borrow(),
            [a.path(), a.path(), b.path(), b.path()],
            "before and after each mounted reading, and never the unmounted one"
        );
        let written: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&state).unwrap()).unwrap();
        assert_eq!(written["drives"]["A"]["mount_uuid"], "uuid-a");
        assert_eq!(written["drives"]["B"]["mount_uuid"], "uuid-b");
        assert_eq!(written["drives"]["B"]["os"], serde_json::Value::Null);
        assert!(written["drives"].get("C").is_none());
    }

    /// A filesystem that cannot be named, or that is not the same one after
    /// the reading as before it, is not named at all: written as null, which
    /// the VM driver refuses.
    #[test]
    fn a_filesystem_that_cannot_be_told_or_changes_meanwhile_is_not_named() {
        let a = tempfile::tempdir().unwrap();
        full_root(&a.path().join("@"));
        let cfg = mirror_config(&[("A", a.path().to_str().unwrap())]);
        for (answers, want) in [
            (vec![Some("u1"), Some("u1")], Some("u1")),
            (vec![Some("u1"), Some("u2")], None),
            (vec![Some("u1"), None], None),
            (vec![None, Some("u1")], None),
            (vec![None, None], None),
        ] {
            let left = std::cell::RefCell::new(answers.clone().into_iter());
            let fs_uuid = |_: &Path| left.borrow_mut().next().flatten().map(str::to_string);
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("recovery-os.json");
            let run = status_run_with(
                &cfg,
                Some(&state),
                &host("7.2.8"),
                TODAY,
                5,
                &|p: &Path| p == a.path(),
                &fs_uuid,
            );
            assert_eq!(run.entries[0].mount_uuid.as_deref(), want, "{answers:?}");
            let written: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&state).unwrap()).unwrap();
            let field = written["drives"]["A"].get("mount_uuid");
            assert!(field.is_some(), "the key is always written: {written}");
            assert_eq!(field.unwrap().as_str(), want, "{answers:?}");
        }
    }

    /// A record written before the filesystem was kept loads with none, and
    /// is written back with none -- never with another drive's -- while an
    /// unmounted drive keeps the filesystem of its last reading.
    #[test]
    fn a_record_without_a_filesystem_stays_without_one_and_an_unmounted_drive_keeps_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery-os.json");
        let os = r#"{"os_name":"Arch Linux","last_full_upgrade_applied":null,"last_full_upgrade_attempted":null,"last_attempt_completed":false,"log_read":true,"modules_read":true,"kernels":[],"packages":{},"packages_read":true,"problems":[]}"#;
        fs::write(
            &path,
            format!(
                r#"{{"schema_version":3,"drives":{{"A":{{"checked_epoch":1,"os":{os},"error":null}},"B":{{"checked_epoch":2,"mount_uuid":"u-b","os":{os},"error":null}}}}}}"#
            ),
        )
        .unwrap();
        let loaded = load_state(&path).unwrap().unwrap();
        assert_eq!(loaded.drives["A"].mount_uuid, None, "older writer: none");
        assert_eq!(loaded.drives["B"].mount_uuid.as_deref(), Some("u-b"));
        let cfg = mirror_config(&[("A", "/nonexistent/a"), ("B", "/nonexistent/b")]);
        let run = status_run_with(
            &cfg,
            Some(&path),
            &host("7.2.8"),
            TODAY,
            9,
            &|_| false,
            &|_| Some("u-elsewhere".to_string()),
        );
        assert_eq!(run.state_error, None);
        let written: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(written["drives"]["A"]["mount_uuid"].is_null(), "{written}");
        assert!(
            written["drives"]["A"].get("mount_uuid").is_some(),
            "{written}"
        );
        assert_eq!(written["drives"]["B"]["mount_uuid"], "u-b");
        assert_eq!(written["drives"]["B"]["checked_epoch"], 2);
    }

    /// The probe `status` runs with reaches the real `findmnt`: compared
    /// with an independent invocation, since which filesystems exist is the
    /// test machine's business; procfs has no UUID.
    #[test]
    fn mounted_uuid_names_what_findmnt_names() {
        let listing = std::process::Command::new("findmnt")
            .args(["-n", "-l", "-o", "UUID,TARGET"])
            .output()
            .expect("findmnt (util-linux) is required to run this test");
        let listing = String::from_utf8_lossy(&listing.stdout).into_owned();
        let target = listing.lines().find_map(|line| {
            let mut cols = line.split_whitespace();
            match (cols.next(), cols.next(), cols.next()) {
                (Some(_), Some(t), None) if t.starts_with('/') => Some(t.to_string()),
                _ => None,
            }
        });
        // A container's mounts have no UUID; the mutation job runs on a real
        // machine (see mount.rs's filesystem_uuid_at test).
        match target {
            Some(t) => {
                let got = mounted_uuid(Path::new(&t));
                assert!(got.as_deref().is_some_and(|u| !u.is_empty()), "{t}");
                assert_eq!(got, crate::mount::filesystem_uuid_at(&t), "{t}");
            }
            None => eprintln!("SKIP mounted_uuid positive case: no filesystem with a UUID here"),
        }
        assert_eq!(mounted_uuid(Path::new("/proc")), None);
    }

    #[test]
    fn entry_json_carries_the_state_the_facts_and_the_verdict() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        let e = inspected("A", dir.path());
        let j = entry_json(&e);
        assert_eq!(j["label"], "A");
        assert_eq!(j["root"], dir.path().to_str().unwrap());
        assert_eq!(j["status"], "stale");
        assert_eq!(j["os"]["last_full_upgrade_applied"], "2026-03-14");
        assert_eq!(j["assessment"]["age_days"], 202);
        assert_eq!(j["os"]["installed"], "2026-01-02");
        assert_eq!(j["assessment"]["age_basis"], "last_applied_upgrade");
        assert_eq!(j["error"], serde_json::Value::Null);

        let mut current = e.clone();
        if let DriveReport::Inspected { assessment, .. } = &mut current.report {
            *assessment = Assessment::default();
        }
        assert_eq!(entry_json(&current)["status"], "current");

        let bad = DriveEntry {
            label: "B".into(),
            root: PathBuf::from("/x/@"),
            mount_uuid: None,
            report: DriveReport::Unreadable("gone".into()),
        };
        let j = entry_json(&bad);
        assert_eq!(
            (j["status"].clone(), j["error"].clone()),
            ("unreadable".into(), "gone".into())
        );
        assert_eq!(j["os"], serde_json::Value::Null);
        let off = DriveEntry {
            label: "C".into(),
            root: PathBuf::from("/y/@"),
            mount_uuid: None,
            report: DriveReport::NotMounted,
        };
        assert_eq!(entry_json(&off)["status"], "not_mounted");
    }

    #[test]
    fn the_section_and_health_say_never_upgraded_since_install() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        write(dir.path(), "var/log/pacman.log", NEVER_UPGRADED_LOG);
        let h = same_host();
        let e = inspect_drive("A", dir.path(), &h, "2026-10-03", 60);
        let text = format_section(std::slice::from_ref(&e), &h);
        for line in [
            "    Installed           2026-04-12\n",
            "    Last full upgrade   none recorded\n",
            "    Age                 174 days since install\n",
            "    Result              STALE — never upgraded since install on 2026-04-12 (174 days)\n",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
        let j = entry_json(&e);
        assert_eq!(j["os"]["installed"], "2026-04-12");
        assert_eq!(j["assessment"]["age_days"], 174);
        assert_eq!(j["assessment"]["age_basis"], "install");
        let DriveReport::Inspected { os, assessment } = &e.report else {
            panic!("{e:?}")
        };
        assert_eq!(
            summary("A", "live", os, assessment),
            "A (live): installed 2026-04-12, last full upgrade none recorded, \
             age 174 days since install, kernel 6.12.1-1-cachyos, enabled timers fstrim.timer, \
             shadow.timer, btrbk at boot no — STALE: never upgraded since install on 2026-04-12 \
             (174 days)"
        );
        // No age: said as unknown, never as a number, and JSON carries null.
        let unknown = upgrades("garbage\n");
        let a = assess(&unknown, &h, "2026-10-03", 60);
        assert_eq!(age_text(&a), "unknown");
        assert_eq!(
            serde_json::to_value(&a).unwrap()["age_basis"],
            serde_json::Value::Null
        );
    }

    /// A root with the guest agent installed the way Arch's package lays it
    /// out: its package, its static unit and the udev rule that starts it.
    fn agent_root(root: &Path) {
        full_root(root);
        add_pkg(
            root,
            "qemu-guest-agent-11.0.0-1",
            "qemu-guest-agent",
            "11.0.0-1",
        );
        write(
            root,
            "usr/lib/systemd/system/qemu-guest-agent.service",
            "[Unit]\nDescription=QEMU Guest Agent\n[Service]\nExecStart=-/usr/bin/qemu-ga\n[Install]\n",
        );
        write(
            root,
            "usr/lib/udev/rules.d/99-qemu-guest-agent.rules",
            "SUBSYSTEM==\"virtio-ports\", ATTR{name}==\"org.qemu.guest_agent.0\", TAG+=\"systemd\" \
             ENV{SYSTEMD_WANTS}=\"qemu-guest-agent.service\"\n",
        );
    }

    fn agent(installed: bool, enabled: bool, why: &str) -> GuestAgent {
        GuestAgent::Read {
            installed,
            enabled,
            why: why.to_string(),
        }
    }

    #[test]
    fn the_guest_agent_installed_with_its_udev_rule_runs_at_boot() {
        let dir = tempfile::tempdir().unwrap();
        agent_root(dir.path());
        let os = inspect(dir.path());
        assert_eq!(
            os.guest_agent,
            agent(
                true,
                true,
                "started by usr/lib/udev/rules.d/99-qemu-guest-agent.rules when the agent's \
                 virtio port appears"
            )
        );
        assert!(os.guest_agent.runs_at_boot());
        // Stored as the driver reads it.
        let j = serde_json::to_value(&os).unwrap();
        assert_eq!(j["guest_agent"]["state"], "read");
        assert_eq!(j["guest_agent"]["installed"], true);
        assert_eq!(j["guest_agent"]["enabled"], true);
    }

    #[test]
    fn the_guest_agent_not_installed_is_said_so_and_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        // Its unit and rule lying about without the package do not count.
        write(
            dir.path(),
            "usr/lib/udev/rules.d/99-qemu-guest-agent.rules",
            "x\n",
        );
        let os = inspect(dir.path());
        assert_eq!(
            os.guest_agent,
            agent(false, false, "qemu-guest-agent is not installed")
        );
        assert!(!os.guest_agent.runs_at_boot());
        let j = serde_json::to_value(&os).unwrap();
        assert_eq!(j["guest_agent"]["installed"], false);
    }

    #[test]
    fn the_guest_agent_masked_or_overridden_in_etc_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        agent_root(dir.path());
        fs::create_dir_all(dir.path().join(ETC)).unwrap();
        std::os::unix::fs::symlink(
            "/dev/null",
            dir.path().join(ETC).join("qemu-guest-agent.service"),
        )
        .unwrap();
        let os = inspect(dir.path());
        assert_eq!(
            os.guest_agent,
            agent(
                true,
                false,
                "etc/systemd/system/qemu-guest-agent.service masks or replaces the package's unit"
            )
        );
        assert!(!os.guest_agent.runs_at_boot());

        let dir = tempfile::tempdir().unwrap();
        agent_root(dir.path());
        fs::create_dir_all(dir.path().join("etc/udev/rules.d")).unwrap();
        std::os::unix::fs::symlink(
            "/dev/null",
            dir.path()
                .join("etc/udev/rules.d/99-qemu-guest-agent.rules"),
        )
        .unwrap();
        assert_eq!(
            inspect(dir.path()).guest_agent,
            agent(
                true,
                false,
                "etc/udev/rules.d/99-qemu-guest-agent.rules masks or replaces the rule that \
                 starts it"
            )
        );
    }

    #[test]
    fn the_guest_agent_needs_its_unit_and_something_that_starts_it() {
        // No unit file.
        let dir = tempfile::tempdir().unwrap();
        agent_root(dir.path());
        fs::remove_file(dir.path().join(VENDOR).join("qemu-guest-agent.service")).unwrap();
        assert_eq!(
            inspect(dir.path()).guest_agent,
            agent(
                true,
                false,
                "usr/lib/systemd/system/qemu-guest-agent.service is not there as a file"
            )
        );
        // No rule, not enabled.
        let dir = tempfile::tempdir().unwrap();
        agent_root(dir.path());
        fs::remove_file(
            dir.path()
                .join("usr/lib/udev/rules.d/99-qemu-guest-agent.rules"),
        )
        .unwrap();
        let os = inspect(dir.path());
        assert_eq!(
            os.guest_agent,
            agent(
                true,
                false,
                "not enabled, and usr/lib/udev/rules.d/99-qemu-guest-agent.rules, which would \
                 start it, is not there as a file"
            )
        );
        assert!(!os.guest_agent.runs_at_boot());
        // An alias of it starts nothing by itself (bd
        // DAS-Backup-Manager-7a3p).
        let alias = dir.path().join(ETC).join("dbus-org.agent.service");
        fs::create_dir_all(alias.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(format!("/{VENDOR}/qemu-guest-agent.service"), &alias).unwrap();
        let os = inspect(dir.path());
        assert!(!os.guest_agent.runs_at_boot(), "{:?}", os.guest_agent);
        // No rule, but enabled by a link: it runs.
        enable(
            dir.path(),
            ETC,
            "multi-user.target.wants",
            "qemu-guest-agent.service",
        );
        let os = inspect(dir.path());
        assert_eq!(
            os.guest_agent,
            agent(
                true,
                true,
                "enabled in etc/systemd/system/multi-user.target.wants"
            )
        );
        assert!(os.guest_agent.runs_at_boot());
    }

    #[test]
    fn the_guest_agents_unit_and_rule_must_be_regular_files() {
        // The unit a link (to a real file, even): not the package's unit.
        let dir = tempfile::tempdir().unwrap();
        agent_root(dir.path());
        let unit = dir.path().join(VENDOR).join("qemu-guest-agent.service");
        let elsewhere = dir.path().join("elsewhere.service");
        fs::rename(&unit, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &unit).unwrap();
        assert_eq!(
            inspect(dir.path()).guest_agent,
            agent(
                true,
                false,
                "usr/lib/systemd/system/qemu-guest-agent.service is not there as a file"
            )
        );
        // The rule a directory, the unit not enabled: nothing starts it.
        let dir = tempfile::tempdir().unwrap();
        agent_root(dir.path());
        let rule = dir
            .path()
            .join("usr/lib/udev/rules.d/99-qemu-guest-agent.rules");
        fs::remove_file(&rule).unwrap();
        fs::create_dir(&rule).unwrap();
        let os = inspect(dir.path());
        assert_eq!(
            os.guest_agent,
            agent(
                true,
                false,
                "not enabled, and usr/lib/udev/rules.d/99-qemu-guest-agent.rules, which would \
                 start it, is not there as a file"
            )
        );
        assert!(!os.guest_agent.runs_at_boot());
    }

    #[test]
    fn the_guest_agent_is_unknown_when_pacmans_database_is_not_whole() {
        // The agent's own entry without its desc.
        let dir = tempfile::tempdir().unwrap();
        agent_root(dir.path());
        fs::remove_file(
            dir.path()
                .join("var/lib/pacman/local/qemu-guest-agent-11.0.0-1/desc"),
        )
        .unwrap();
        let os = inspect(dir.path());
        assert_eq!(
            os.guest_agent,
            GuestAgent::Unreadable {
                reason: "pacman's database could not be read in full".into()
            }
        );
        // An entry pacman cannot name might be the agent's.
        let dir = tempfile::tempdir().unwrap();
        agent_root(dir.path());
        fs::create_dir_all(dir.path().join("var/lib/pacman/local/garbage")).unwrap();
        let os = inspect(dir.path());
        assert_eq!(
            os.guest_agent,
            GuestAgent::Unreadable {
                reason: "pacman's database could not be read in full".into()
            }
        );
        assert!(!os.guest_agent.runs_at_boot());
        // No database at all.
        let dir = tempfile::tempdir().unwrap();
        agent_root(dir.path());
        fs::remove_dir_all(dir.path().join("var/lib/pacman/local")).unwrap();
        assert_eq!(
            inspect(dir.path()).guest_agent,
            GuestAgent::Unreadable {
                reason: "pacman's database could not be read in full".into()
            }
        );
        // Not read at all is unknown too.
        assert_eq!(
            GuestAgent::default(),
            GuestAgent::Unreadable {
                reason: "not read".into()
            }
        );
        assert!(!GuestAgent::default().runs_at_boot());
    }

    #[test]
    fn a_link_on_the_way_to_the_agents_unit_is_unreadable_never_absent() {
        let dir = tempfile::tempdir().unwrap();
        agent_root(dir.path());
        // etc/systemd/system itself a link: not followed, and not "absent".
        let real = dir.path().join("elsewhere");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(dir.path().join("etc/systemd")).unwrap();
        let sys = dir.path().join(ETC);
        if sys.exists() {
            fs::remove_dir_all(&sys).unwrap();
        }
        std::os::unix::fs::symlink(&real, &sys).unwrap();
        let GuestAgent::Unreadable { reason } = inspect(dir.path()).guest_agent else {
            panic!("a link on the way read as an answer")
        };
        assert!(reason.contains("is a symlink, not followed"), "{reason}");
        assert_eq!(
            lstat_in_root(dir.path(), "no/such/dir/file").map(|t| t.is_some()),
            Ok(false)
        );
    }

    #[test]
    fn the_kernel_row_names_the_host_kernel_whichever_is_newer() {
        let dir = tempfile::tempdir().unwrap();
        full_root(dir.path());
        fs::create_dir_all(dir.path().join("usr/lib/modules/7.3.0-1-cachyos")).unwrap();
        let newer_host = host("7.4.1-1-cachyos");
        let older_host = host("7.2.8-1-cachyos");
        for (h, want) in [
            (
                &newer_host,
                "    Kernel              7.3.0-1-cachyos (host 7.4.1-1-cachyos)\n",
            ),
            (
                &older_host,
                "    Kernel              7.3.0-1-cachyos (host 7.2.8-1-cachyos)\n",
            ),
        ] {
            let text = format_section(&[inspect_drive("A", dir.path(), h, TODAY, 60)], h);
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
    }

    #[test]
    fn a_version_2_record_loads_as_not_read_and_any_other_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery-os.json");
        let hint = format!("remove it to start over: rm -- '{}'", path.display());
        // Version 2, before the units and btrbk were read, as the nightly run
        // of 2026-10-03 wrote it.
        let v2 = r#"{"schema_version":2,"drives":{"B":{"checked_epoch":1,"os":{"os_name":"Arch Linux","last_full_upgrade_applied":null,"last_full_upgrade_attempted":null,"last_attempt_completed":false,"installed":"2026-04-12","log_read":true,"modules_read":true,"kernels":["6.19.12-1-cachyos"],"packages":{"btrbk":"0.32.6-2"},"packages_read":true,"problems":[]},"error":null}}}"#;
        fs::write(&path, v2).unwrap();
        let state = load_state(&path).unwrap().unwrap();
        assert_eq!(state.schema_version, 2);
        let os = state.drives["B"].os.clone().unwrap();
        assert_eq!(
            os.installed.as_deref(),
            Some("2026-04-12"),
            "its facts load"
        );
        assert_eq!(os.enabled_units, EnabledUnits::default());
        assert_eq!(os.btrbk_config, BtrbkConfig::default());
        assert_eq!(os.btrbk_at_boot, BtrbkAtBoot::default());
        assert_eq!(os.btrbk_at_boot.verdict, BootVerdict::May, "never safe");
        // health says it may run, until the next run reads the drive.
        let cfg = mirror_config(&[("B", "/nonexistent/b")]);
        let h = health_with(&cfg, &Ok(Some(state)), &|| host("6.19.12"), TODAY, &|_| {
            false
        });
        assert!(
            h.lines[0].contains(", enabled timers unknown, btrbk at boot may — "),
            "{:?}",
            h.lines
        );
        assert!(
            h.warnings.contains(
                &"Recovery OS on 'B': btrbk may run when this OS boots — not read: check what it \
                  starts at boot and its btrbk config before booting it, on bare metal or in the \
                  update VM"
                    .to_string()
            ),
            "{:?}",
            h.warnings
        );
        // The next write records version 4, the unmounted drive's reading
        // carried over as it was read.
        let roots = tempfile::tempdir().unwrap();
        full_root(&roots.path().join("a"));
        let a = inspected("A", &roots.path().join("a"));
        let off = DriveEntry {
            label: "B".into(),
            root: PathBuf::new(),
            mount_uuid: None,
            report: DriveReport::NotMounted,
        };
        write_state(&path, &[a, off], 5).unwrap();
        let written: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["schema_version"], 4);
        assert_eq!(written["drives"]["B"]["checked_epoch"], 1);
        assert_eq!(
            written["drives"]["B"]["os"]["btrbk_at_boot"]["verdict"],
            "may"
        );
        assert_eq!(
            written["drives"]["A"]["os"]["btrbk_at_boot"]["verdict"],
            "no"
        );
        assert_eq!(load_state(&path).unwrap().unwrap().schema_version, 4);
        // An older record's guest agent loads unknown, never "not installed".
        assert_eq!(
            written["drives"]["B"]["os"]["guest_agent"],
            serde_json::json!({"state": "unreadable", "reason": "not read"})
        );

        // Version 1, no version, and a newer one are refused, and left alone.
        for (record, found) in [
            (r#"{"schema_version":1,"drives":{}}"#, "1"),
            (r#"{"drives":{}}"#, "none"),
            (r#"{"schema_version":5,"drives":{}}"#, "5"),
        ] {
            fs::write(&path, record).unwrap();
            let err = load_state(&path).unwrap_err();
            assert_eq!(
                err,
                format!(
                    "{}: record schema version {found}, this btrdasd reads 2, 3 and 4 — left as it \
                     is; {hint}",
                    path.display()
                )
            );
            let off = DriveEntry {
                label: "A".into(),
                root: PathBuf::new(),
                mount_uuid: None,
                report: DriveReport::NotMounted,
            };
            assert_eq!(write_state(&path, &[off], 5).unwrap_err(), err);
            assert_eq!(fs::read_to_string(&path).unwrap(), record);
        }
        // Version 3 loads; so does a version-3 record missing the new
        // readings, as "not read".
        fs::write(&path, r#"{"schema_version":3,"drives":{}}"#).unwrap();
        assert_eq!(
            load_state(&path),
            Ok(Some(StoredState {
                schema_version: 3,
                drives: BTreeMap::new()
            }))
        );
        fs::write(
            &path,
            v2.replace(r#""schema_version":2"#, r#""schema_version":3"#),
        )
        .unwrap();
        let os = load_state(&path).unwrap().unwrap().drives["B"]
            .os
            .clone()
            .unwrap();
        assert_eq!(os.btrbk_at_boot, BtrbkAtBoot::default());
        // A corrupt file says the way out from the loader itself.
        fs::write(&path, "{not json").unwrap();
        assert!(load_state(&path).unwrap_err().ends_with(&hint));
        let bad_verdict = v2
            .replace(r#""schema_version":2"#, r#""schema_version":3"#)
            .replace(
                r#""problems":[]"#,
                r#""btrbk_at_boot":{"verdict":"perhaps","reasons":[],"runners":[]},"problems":[]"#,
            );
        fs::write(&path, bad_verdict).unwrap();
        assert!(load_state(&path).unwrap_err().ends_with(&hint));
    }

    // ---- recording: the backup's recovery-OS step and `record` (bd 58c8) ----

    fn drive(label: &str, report: DriveReport) -> DriveEntry {
        DriveEntry {
            label: label.into(),
            root: PathBuf::from(format!("/r/{label}/@")),
            mount_uuid: None,
            report,
        }
    }

    fn read_as(stale: bool, warned: bool) -> DriveReport {
        DriveReport::Inspected {
            os: Box::default(),
            assessment: Assessment {
                stale,
                warnings: if warned {
                    vec![WILL_RUN.into()]
                } else {
                    Vec::new()
                },
                ..Default::default()
            },
        }
    }

    /// What systemd starts, and how, changes between its versions, so the
    /// reading says which one it was made of (bd DAS-Backup-Manager-mrx5).
    #[test]
    fn the_reading_names_the_systemd_it_was_made_of() {
        let dir = tempfile::tempdir().unwrap();
        current_root(dir.path());
        let h = current_host();
        let read = || {
            let e = inspect_drive("A", dir.path(), &h, TODAY, 60);
            let section = format_section(std::slice::from_ref(&e), &h);
            (entry_json(&e)["os"].clone(), section)
        };
        // Not in pacman's database: null, and said to be unknown.
        let (os, section) = read();
        assert_eq!(os["systemd_version"], serde_json::Value::Null);
        assert!(
            section.contains("\n    systemd             unknown\n"),
            "{section}"
        );
        add_pkg(
            dir.path(),
            "systemd-libs-261.1-1",
            "systemd-libs",
            "261.1-1",
        );
        add_pkg(dir.path(), "systemd-262.3-1", "systemd", "262.3-1");
        let (os, section) = read();
        assert_eq!(os["systemd_version"], "262.3-1");
        assert!(
            section.contains("\n    systemd             262.3-1\n"),
            "{section}"
        );
        // Not one of the watched packages: `packages` stays what it was.
        assert!(os["packages"].get("systemd").is_none(), "{os}");
        // Kept by the record, and a record without it loads as not known.
        let mut old = os.clone();
        let with: RecoveryOs = serde_json::from_value(os).unwrap();
        assert_eq!(with.systemd_version.as_deref(), Some("262.3-1"));
        old.as_object_mut().unwrap().remove("systemd_version");
        let without: RecoveryOs = serde_json::from_value(old).unwrap();
        assert_eq!(without.systemd_version, None);
    }

    /// The version in a package's file name, or none: never a guess at which
    /// part it is (bd DAS-Backup-Manager-eg4j.32).
    #[test]
    fn a_package_file_name_gives_its_version_or_nothing() {
        for (name, want) in [
            (
                "das-backup-manager-0.7.24.0.r318.gc028144f-1-x86_64.pkg.tar.zst",
                Some("0.7.24.0.r318.gc028144f-1"),
            ),
            ("das-backup-manager-1.2-1.1-any.pkg.tar.xz", Some("1.2-1.1")),
            ("das-backup-manager-debug-1.2-1-x86_64.pkg.tar.zst", None),
            ("das-backup-manager-1.2-1-x86_64.pkg.tar.zst.sig", None),
            ("das-backup-manager-1.2-x86_64.pkg.tar.zst", None),
            ("das-backup-manager--1.2-1-x86_64.pkg.tar.zst", None),
            ("das-backup-manager-1.2-1-x86_64.pkg.tar.", None),
            ("das-backup-manager-1.2-1-.pkg.tar.zst", None),
            ("btrbk-1.2-1-any.pkg.tar.zst", None),
            ("das-backup-manager.deb", None),
        ] {
            assert_eq!(
                package_file_version(&format!("/srv/p/{name}")),
                want,
                "{name}"
            );
        }
    }

    /// The configured package against the drive's copy: vercmp decides, never
    /// the text (r99 is newer as text than r318), and what it did not answer
    /// is said, never read as current (bd DAS-Backup-Manager-eg4j.32).
    #[test]
    fn a_drive_s_older_package_is_a_warning_and_an_unanswered_comparison_is_said() {
        let package = "/srv/p/das-backup-manager-0.7.r318-1-x86_64.pkg.tar.zst";
        let os_at = |version: Option<&str>| {
            let mut os = RecoveryOs {
                packages_read: true,
                ..RecoveryOs::default()
            };
            if let Some(v) = version {
                os.packages.insert("das-backup-manager".into(), v.into());
            }
            os
        };
        let argv = "timeout -k 5 10 vercmp 0.7.r99-1 0.7.r318-1";
        let old = os_at(Some("0.7.r99-1"));
        let asked = |code: i32, out: &str| {
            package_warning(&Scripted::new(&[(argv, code, out)]), &old, package)
        };
        let older = asked(0, "-1\n").expect("an older copy is a warning");
        assert!(
            older.contains("0.7.r99-1") && older.contains("older") && older.contains("0.7.r318-1"),
            "{older}"
        );
        assert_eq!(asked(0, "0\n"), None);
        // Newer than the configured one: unattended sessions would stop at
        // `payload`, so it is said too (bd DAS-Backup-Manager-eg4j.43).
        let newer = asked(0, "1\n").expect("a newer copy is a warning");
        assert!(
            newer.contains("0.7.r99-1 on this drive is newer")
                && newer.contains("0.7.r318-1")
                && newer.contains("stop at the payload step")
                && newer.contains("[recovery_os].package"),
            "{newer}"
        );
        let unanswered = |w: Option<String>, case: &str| {
            let w = w.unwrap_or_else(|| panic!("{case}: no warning"));
            assert!(w.contains("cannot be compared"), "{case}: {w}");
            assert!(!w.contains("current"), "{case}: {w}");
        };
        unanswered(asked(1, "-1\n"), "vercmp fails");
        unanswered(asked(1, "0\n"), "vercmp fails, saying equal");
        unanswered(asked(0, ""), "vercmp says nothing");
        unanswered(asked(0, "newer\n"), "vercmp says no number");
        struct NoVercmp;
        impl CommandRunner for NoVercmp {
            fn output(&self, _: &mut Command) -> std::io::Result<std::process::Output> {
                Err(std::io::ErrorKind::NotFound.into())
            }
            fn stream(
                &self,
                cmd: &mut Command,
                _: &mut dyn FnMut(&str),
            ) -> std::io::Result<std::process::Output> {
                self.output(cmd)
            }
        }
        unanswered(package_warning(&NoVercmp, &old, package), "no vercmp");
        // Nothing to compare: vercmp is not asked.
        let none = Scripted::new(&[]);
        unanswered(
            package_warning(&none, &old, "/srv/p/das-backup-manager.pkg.tar.zst"),
            "a file name with no version",
        );
        unanswered(
            package_warning(&none, &os_at(None), package),
            "not installed",
        );
        let unread = RecoveryOs::default();
        unanswered(
            package_warning(&none, &unread, package),
            "database not read",
        );
        // A version read from the drive is never an option of vercmp's.
        unanswered(
            package_warning(&none, &os_at(Some("--help")), package),
            "no version at all",
        );
        assert_eq!(none.calls(), Vec::<String>::new());
    }

    /// A vercmp that does not return is cut off, and reads as no comparison
    /// (bd DAS-Backup-Manager-eg4j.43).
    #[test]
    fn a_vercmp_that_does_not_answer_in_time_cannot_be_compared() {
        let mut os = RecoveryOs {
            packages_read: true,
            ..RecoveryOs::default()
        };
        os.packages
            .insert("das-backup-manager".into(), "0.7.r99-1".into());
        let argv = "timeout -k 5 10 vercmp 0.7.r99-1 0.7.r318-1";
        let package = "/srv/p/das-backup-manager-0.7.r318-1-x86_64.pkg.tar.zst";
        // 124: ended by timeout's TERM. 137: it took the KILL.
        for code in [124, 137] {
            let runner = Scripted::new(&[(argv, code, "")]);
            let w = package_warning(&runner, &os, package).expect("a warning");
            assert_eq!(runner.calls(), [argv], "vercmp is run under a time limit");
            assert!(
                w.contains("cannot be compared") && w.contains("vercmp did not answer within 10 s"),
                "{code}: {w}"
            );
        }
    }

    /// The status reading of a drive carries it as a WARNING row naming both
    /// versions, whether or not this machine has a vercmp; without a
    /// configured package nothing is said (bd DAS-Backup-Manager-eg4j.32).
    #[test]
    fn the_status_reading_warns_of_an_older_das_backup_manager_when_a_package_is_configured() {
        let mount = tempfile::tempdir().unwrap();
        let root = mount.path().join("@");
        current_root(&root);
        add_pkg(
            &root,
            "das-backup-manager-0.7.r99-1",
            "das-backup-manager",
            "0.7.r99-1",
        );
        let mut cfg = mirror_config(&[("A", mount.path().to_str().unwrap())]);
        let h = current_host();
        let read = |cfg: &Config| {
            let entries = status_with(cfg, &h, TODAY, &|_| true, &no_uuid);
            let section = format_section(&entries, &h);
            let rows: Vec<String> = section
                .lines()
                .filter(|l| l.starts_with("    WARNING ") && l.contains("das-backup-manager"))
                .map(String::from)
                .collect();
            (rows, exit_code(&entries), classify(&entries, None))
        };
        assert_eq!(read(&cfg).0, Vec::<String>::new());
        cfg.recovery_os.package =
            Some("/srv/p/das-backup-manager-0.7.r318-1-x86_64.pkg.tar.zst".into());
        let (rows, code, (status, _)) = read(&cfg);
        assert!(
            matches!(rows.as_slice(), [r] if r.contains("0.7.r99-1") && r.contains("0.7.r318-1")),
            "{rows:?}"
        );
        assert_eq!((code, status), (1, RecordStatus::Warn));
    }

    /// No text the drive's names reach holds a control character: a name with
    /// a newline would forge a row, one with an escape would drive the
    /// terminal (bd DAS-Backup-Manager-7jk).
    #[test]
    fn a_name_read_from_the_drive_never_starts_a_line_or_a_terminal_escape() {
        const EVIL: &str = "x\n    Result              current\u{1b}[2J";
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("@");
        current_root(&root);
        fs::create_dir_all(root.join(format!("usr/lib/modules/9.9-{EVIL}"))).unwrap();
        // A watched package's version, an entry pacman's `desc` is missing
        // from, an enabled unit nothing provides, a cron table's name.
        add_pkg(&root, "btrbk-0.32.6-1", "btrbk", "0.32\u{1b}[31m");
        let named = format!("etc/cron.d/{EVIL}");
        write(&root, &named, "* * * * * root /usr/bin/btrbk run\n");
        enable(&root, ETC, "timers.target.wants", &format!("{EVIL}.timer"));
        write(&root, BTRBK_CONFIGS[0], "volume /x\n");
        let clean = |what: &str, text: &str| {
            assert!(
                text.chars().all(|c| !c.is_control()),
                "{what} prints a control character: {text:?}"
            );
        };

        // The report section: one Result row, and no control character but
        // the ends of its own lines.
        let h = current_host();
        let e = inspect_drive("A", &root, &h, TODAY, 60);
        let section = format_section(std::slice::from_ref(&e), &h);
        section.lines().for_each(|l| clean("the section", l));
        assert_eq!(section.matches("\n    Result ").count(), 1, "{section}");
        assert!(
            section.contains("x?    Result"),
            "shown, escaped: {section}"
        );
        let unread = drive("B", DriveReport::Unreadable(EVIL.into()));
        let section = format_section(std::slice::from_ref(&unread), &h);
        section.lines().for_each(|l| clean("UNREADABLE", l));
        clean(
            "the detail",
            &classify(std::slice::from_ref(&unread), None).1,
        );

        // `btrdasd health`: a live reading, and a stored record that an older
        // version wrote with the name as it was.
        let cfg = mirror_config(&[
            ("A", dir.path().to_str().unwrap()),
            ("B", "/nonexistent/b"),
            ("C", "/nonexistent/c"),
        ]);
        let DriveReport::Inspected { os, .. } = &e.report else {
            panic!("not inspected: {e:?}");
        };
        let mut old = RecoveryOs::clone(os);
        old.kernels = vec![format!("5.1-{EVIL}")];
        let stored = |os: Option<RecoveryOs>, error: Option<&str>| StoredDrive {
            checked_epoch: 0,
            mount_uuid: None,
            os,
            error: error.map(String::from),
        };
        let state = Ok(Some(StoredState {
            schema_version: STATE_SCHEMA_VERSION,
            drives: BTreeMap::from([
                ("B".to_string(), stored(Some(old), None)),
                ("C".to_string(), stored(None, Some(EVIL))),
            ]),
        }));
        let a = dir.path().to_path_buf();
        let health = health_with(&cfg, &state, &|| h.clone(), TODAY, &|p| p == a);
        assert_eq!(health.lines.len(), 3);
        for l in health.lines.iter().chain(&health.warnings) {
            clean("health", l);
        }
    }

    #[test]
    fn each_kind_of_warning_has_its_own_reason_and_an_unknown_one_is_never_btrbks() {
        let all: Vec<String> = [WILL_RUN, ESP_NOT_READ_WARNING, "btrbk is new here"]
            .map(String::from)
            .into();
        assert_eq!(
            warning_kinds(all.iter()),
            [
                "btrbk may run at boot",
                "its ESP was not read: see the ESP row",
                "it has a warning: see WARNING"
            ]
        );
        assert!(warning_kinds([].iter()).is_empty());
    }

    #[test]
    fn classify_words_each_outcome_as_check_recovery_os_does() {
        let ok = |entries: &[DriveEntry]| classify(entries, None);
        assert_eq!(ok(&[]), (RecordStatus::Ok, "nothing inspected".to_string()));
        assert_eq!(
            ok(&[
                drive("A", DriveReport::NotMounted),
                drive("B", DriveReport::NotMounted)
            ]),
            (
                RecordStatus::Ok,
                "nothing inspected; not mounted: A, B".to_string()
            )
        );
        assert_eq!(
            ok(&[
                drive("A", read_as(false, false)),
                drive("B", DriveReport::NotMounted)
            ]),
            (
                RecordStatus::Ok,
                "nothing needs attention; not mounted: B".to_string()
            )
        );
        assert_eq!(
            ok(&[
                drive("A", read_as(true, false)),
                drive("B", read_as(false, false))
            ]),
            (
                RecordStatus::Warn,
                "stale — see RECOVERY OS in the report".to_string()
            )
        );
        assert_eq!(
            ok(&[
                drive("A", read_as(false, true)),
                drive("B", DriveReport::NotMounted)
            ]),
            (
                RecordStatus::Warn,
                "btrbk may run at boot — see RECOVERY OS in the report; not mounted: B".to_string()
            )
        );
        assert_eq!(
            ok(&[
                drive("A", read_as(true, false)),
                drive("B", read_as(false, true))
            ]),
            (
                RecordStatus::Warn,
                "stale; btrbk may run at boot — see RECOVERY OS in the report".to_string()
            )
        );
        // An unreadable root outranks a stale one, and is FAIL.
        assert_eq!(
            ok(&[
                drive("A", read_as(true, true)),
                drive("B", DriveReport::Unreadable("not a directory".into())),
            ]),
            (
                RecordStatus::Fail,
                "B could not be read: not a directory".to_string()
            )
        );
        // A record that could not be written is FAIL, however the drives read.
        assert_eq!(
            classify(&[drive("A", read_as(false, false))], Some("disk full")),
            (
                RecordStatus::Fail,
                "could not record the result: disk full".to_string()
            )
        );
        assert_eq!(
            classify(
                &[drive("A", DriveReport::Unreadable("gone".into()))],
                Some("disk full")
            )
            .1,
            "A could not be read: gone; could not record the result: disk full"
        );
        assert_eq!(
            [RecordStatus::Ok, RecordStatus::Warn, RecordStatus::Fail].map(RecordStatus::word),
            ["OK", "WARN", "FAIL"]
        );
    }

    /// A reader that answers `entries` after sending `notes`.
    fn reader(notes: &[&str], entries: Vec<DriveEntry>) -> std::sync::Arc<ReadDrives> {
        let notes: Vec<String> = notes.iter().map(|n| n.to_string()).collect();
        std::sync::Arc::new(move |_, note, _| {
            for n in &notes {
                note(n.clone());
            }
            entries.clone()
        })
    }

    #[test]
    fn a_recording_in_time_writes_the_state_file_and_says_what_it_read() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("recovery-os.json");
        let cfg = mirror_config(&[("A", "/r/A"), ("B", "/r/B")]);
        let mut heard = Vec::new();
        let rec = record_within(
            &cfg,
            Some(&state),
            4242,
            &host("7.2"),
            std::time::Duration::from_secs(60),
            reader(
                &["reading A at /r/A/@", "read A in 0.1 s"],
                vec![
                    drive("A", read_as(true, false)),
                    drive("B", DriveReport::NotMounted),
                ],
            ),
            &mut |n| heard.push(n),
        );
        assert_eq!(heard, ["reading A at /r/A/@", "read A in 0.1 s"]);
        assert_eq!(rec.status, RecordStatus::Warn);
        assert_eq!(
            rec.detail,
            "stale — see RECOVERY OS in the report; not mounted: B"
        );
        assert_eq!(rec.entries.len(), 2);
        assert_eq!(rec.section, format_section(&rec.entries, &host("7.2")));
        let stored = load_state(&state).unwrap().unwrap();
        assert_eq!(
            stored.drives.keys().collect::<Vec<_>>(),
            ["A"],
            "B was not mounted"
        );
        assert_eq!(stored.drives["A"].checked_epoch, 4242);
        // No state file named: nothing written, the verdict the same.
        let other = dir.path().join("none.json");
        let rec = record_within(
            &cfg,
            None,
            1,
            &host("7.2"),
            std::time::Duration::from_secs(60),
            reader(&[], vec![drive("A", read_as(false, false))]),
            &mut |_| {},
        );
        assert_eq!(rec.status, RecordStatus::Ok);
        assert!(!other.exists());
        // A state file that cannot be written is a FAIL that says so.
        let rec = record_within(
            &cfg,
            Some(&dir.path().join("missing-dir/recovery-os.json")),
            1,
            &host("7.2"),
            std::time::Duration::from_secs(60),
            reader(&[], vec![drive("A", read_as(false, false))]),
            &mut |_| {},
        );
        assert_eq!(rec.status, RecordStatus::Fail);
        assert!(
            rec.detail.starts_with("could not record the result: "),
            "{}",
            rec.detail
        );
    }

    /// A reader that sends `notes`, then reads on until it is told to stop,
    /// sets `finished` as its last act and answers a reading — one that, if
    /// it were written, the test would see.
    fn stalled_reader(
        notes: &[&str],
        finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::sync::Arc<ReadDrives> {
        let notes: Vec<String> = notes.iter().map(|n| n.to_string()).collect();
        std::sync::Arc::new(move |_, note, stop| {
            for n in &notes {
                note(n.clone());
            }
            let give_up = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !stop() && std::time::Instant::now() < give_up {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            finished.store(true, std::sync::atomic::Ordering::SeqCst);
            vec![drive("A", read_as(false, false))]
        })
    }

    #[test]
    fn a_recording_that_does_not_finish_in_time_fails_saying_where_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("recovery-os.json");
        let cfg = mirror_config(&[("A", "/r/A"), ("B", "/r/B")]);
        for (notes, place) in [
            (&[][..], "before reading any drive"),
            (
                &[
                    "reading A at /r/A/@",
                    "read A in 0.1 s",
                    "reading B at /r/B/@",
                ][..],
                "while reading B at /r/B/@",
            ),
            (
                &["reading A at /r/A/@", "read A in 0.1 s"][..],
                "after reading every mounted drive",
            ),
        ] {
            let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut heard = Vec::new();
            let started = std::time::Instant::now();
            let rec = record_within(
                &cfg,
                Some(&state),
                1,
                &host("7.2"),
                std::time::Duration::from_millis(300),
                stalled_reader(notes, finished.clone()),
                &mut |n| heard.push(n),
            );
            assert!(started.elapsed() >= std::time::Duration::from_millis(300));
            // bd DAS-Backup-Manager-ay0n: the reading has stopped before the
            // step returns, so nothing holds a file open under the drive
            // when its caller unmounts it and gives back the locks.
            assert!(
                finished.load(std::sync::atomic::Ordering::SeqCst),
                "the step returned while the reading still ran"
            );
            assert!(
                started.elapsed() < std::time::Duration::from_secs(4),
                "the reading was told to stop, not waited out"
            );
            assert_eq!(heard.len(), notes.len() + 1, "{heard:?}");
            assert_eq!(
                heard.last().map(String::as_str),
                Some("timed out: waiting for the reading to stop before the drive is unmounted")
            );
            let want = format!("reading the recovery OSes timed out after 0 s {place}");
            assert_eq!(rec.status, RecordStatus::Fail);
            assert_eq!(rec.detail, want);
            assert_eq!(
                rec.section,
                format!("RECOVERY OS\n  CHECK FAILED: {want}\n")
            );
            assert!(rec.entries.is_empty());
            // The reading finished after all: it is discarded, never written.
            assert!(!state.exists(), "a late reading wrote the record");
        }
    }

    #[test]
    fn a_reading_told_to_stop_reads_no_further_drive() {
        let cfg = mirror_config(&[("A", "/nonexistent/r/A"), ("B", "/nonexistent/r/B")]);
        let stopped = std::cell::Cell::new(false);
        let mut heard = Vec::new();
        let entries = status_noting_until(
            &cfg,
            &host("7.2"),
            "2026-11-08",
            &|_| true,
            &|_| None,
            &|_| None,
            &|_, _| None,
            &mut |n| {
                // Told to stop while A is read.
                stopped.set(true);
                heard.push(n);
            },
            &|| stopped.get(),
        );
        assert_eq!(entries.len(), 1, "only A was read");
        assert_eq!(entries[0].label, "A");
        assert!(heard.iter().all(|n| !n.contains(" B ")), "{heard:?}");
        // Never told to stop: both.
        let both = status_noting(
            &cfg,
            &host("7.2"),
            "2026-11-08",
            &|_| true,
            &|_| None,
            &|_| None,
            &mut |_| {},
        );
        assert_eq!(both.len(), 2);
    }

    #[test]
    fn a_reading_that_dies_fails_the_recording() {
        let cfg = mirror_config(&[("A", "/r/A")]);
        let read: std::sync::Arc<ReadDrives> = std::sync::Arc::new(|_, _, _| panic!("reader died"));
        let rec = record_within(
            &cfg,
            None,
            1,
            &host("7.2"),
            std::time::Duration::from_secs(60),
            read,
            &mut |_| {},
        );
        assert_eq!(rec.status, RecordStatus::Fail);
        assert_eq!(
            rec.detail,
            "reading the recovery OSes stopped without an answer"
        );
    }

    #[test]
    fn the_recording_reads_only_the_config_it_is_handed() {
        let cfg = mirror_config(&[("A", "/r/A")]);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let saw = seen.clone();
        let read: std::sync::Arc<ReadDrives> = std::sync::Arc::new(move |c, _, _| {
            saw.lock()
                .unwrap()
                .extend(c.targets.iter().map(|t| t.label.clone()));
            Vec::new()
        });
        record_within(
            &cfg,
            None,
            1,
            &host("7.2"),
            std::time::Duration::from_secs(60),
            read,
            &mut |_| {},
        );
        assert_eq!(*seen.lock().unwrap(), ["primary", "A"]);
    }

    #[test]
    fn the_manual_bound_is_the_nightly_one() {
        // One bound on both paths: backup-run.sh's, read from the script.
        let script = include_str!("../../scripts/backup-run.sh");
        assert!(
            script.contains(&format!(
                "\nRECOVERY_OS_TIMEOUT_SECS={}\n",
                RECORD_TIMEOUT.as_secs()
            )),
            "RECORD_TIMEOUT differs from backup-run.sh's RECOVERY_OS_TIMEOUT_SECS"
        );
    }
}

/// What the tests here and in [`boot`] share.
#[cfg(test)]
mod testutil {
    use std::path::Path;

    /// A test that cannot run here says so, and under CI (`CI` set, as
    /// GitHub Actions sets it) it fails instead: a skipped check there would
    /// report a success it has not earned.
    pub fn skip(why: &str) {
        let ci = std::env::var("CI").is_ok_and(|v| !matches!(v.as_str(), "" | "0" | "false"));
        assert!(!ci, "cannot run here, and CI is set: {why}");
        eprintln!("SKIPPED: {why}");
    }

    const NOBODY: libc::uid_t = 65534;

    /// This thread's filesystem uid, for the life of the guard.
    struct FsUid(libc::uid_t);

    impl FsUid {
        fn set(uid: libc::uid_t) -> Self {
            // SAFETY: setfsuid(2) changes only this thread's credentials;
            // given an invalid uid (-1) it changes nothing and returns the
            // current one, which checks that the change took.
            let before = unsafe { libc::setfsuid(uid) } as libc::uid_t;
            let now = unsafe { libc::setfsuid(libc::uid_t::MAX) } as libc::uid_t;
            assert_eq!(now, uid, "setfsuid({uid}) did not take");
            Self(before)
        }
    }

    impl Drop for FsUid {
        fn drop(&mut self) {
            // SAFETY: as above; restores this thread's filesystem uid.
            unsafe { libc::setfsuid(self.0) };
        }
    }

    fn chown_tree(path: &Path) {
        std::os::unix::fs::lchown(path, Some(NOBODY), Some(NOBODY)).unwrap();
        if std::fs::symlink_metadata(path).unwrap().is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                chown_tree(&entry.unwrap().path());
            }
        }
    }

    /// Run `f` with permissions checked as for an ordinary user. Run by root
    /// — CI's container — this thread's filesystem uid is `nobody`'s for the
    /// call: setfsuid(2) is per thread, and leaving uid 0 drops
    /// CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH and CAP_FOWNER from the thread's
    /// effective set, so mode 000 and `O_NOATIME`'s owner rule apply; they
    /// return with uid 0. `fixture`, when given, is given to `nobody` first
    /// so it stays reachable. Unprivileged, `f` just runs.
    pub fn as_unprivileged<T>(fixture: Option<&Path>, f: impl FnOnce() -> T) -> T {
        // SAFETY: geteuid() is always safe.
        if unsafe { libc::geteuid() } != 0 {
            return f();
        }
        if let Some(dir) = fixture {
            chown_tree(dir);
        }
        let _fsuid = FsUid::set(NOBODY);
        f()
    }
}
