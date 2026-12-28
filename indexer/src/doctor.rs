//! Subvolume drift detector (`btrdasd doctor --check-drift`, bd DAS-Backup-Manager-01u).
//!
//! Finds two classes of drift between `config.toml` and what actually exists on
//! each source filesystem:
//!
//! - **Missing** — a subvolume exists on disk but no live `[[source]].subvolume`
//!   entry references it (an entry marked `retired` does not count: it is not
//!   backed up, so a subvolume whose only entry is retired is missing). This is the dangerous case: the 2026-05-17 audit found ~30
//!   subvolumes (all of `Projects/*`, audiobook app state, `@docker`,
//!   `@hibp`, Steam libraries, ISOs) silently never backed up, because daily
//!   backups of the *configured* subvolumes kept succeeding and masked the gap.
//! - **Stale** — a `[[source]].subvolume` entry references a name that no longer
//!   exists on disk (renamed or deleted project, never cleaned out of config).
//!
//! The backup run adopts new subvolumes by itself (`btrdasd subvol sync`), so a
//! subvolume reported **missing** now means that step failed or has not run
//! since the subvolume was created. The check uses the same listing
//! ([`crate::adopt::list_volumes`]) and the same exclusion rules as sync, so
//! the two cannot disagree about what a volume holds or what is left out.
//!
//! # Design: pure core, thin orchestration shell
//!
//! Every decision that can be made from data alone — applying exclusions,
//! computing the missing/stale sets, turning volume listings into a report,
//! matching a glob pattern — is a pure function over `Vec<String>`/structs,
//! fixture-tested below with no root privileges and no real btrfs filesystem.
//! Only [`run_drift_check`] and its helpers touch locks, mounts, or spawn
//! `btrfs`.
//!
//! # Why a real mountpoint check gates every `btrfs subvolume list` call
//!
//! `btrfs subvolume list <path>` does not fail on a path that merely *isn't a
//! btrfs mountpoint* — the DAS source volumes (`/.btrfs-nvme`, `/.btrfs-hdd`,
//! `/.btrfs-ssd`) are plain empty directories on the host's root filesystem when
//! unmounted, so an unmounted-and-unguarded call silently lists the *root
//! filesystem's* subvolumes instead and returns a normal, successful-looking
//! result. That is the same "bare mountpoint falls through to the parent
//! filesystem" trap documented for backup targets in `.claude/rules/backup.md`
//! (bd DAS-Backup-Manager-9on), applied to sources instead of targets.
//! [`crate::adopt::list_volumes`] therefore requires a real mountpoint with the
//! expected UUID before it trusts a listing — a silent wrong-filesystem read
//! here would corrupt both the missing and stale sets.

use std::path::Path;

use crate::adopt::VolumeListing;
use crate::config::Config;
use crate::health;
use crate::maintenance::MaintenanceHeld;
use crate::mount;
use crate::progress::{LogLevel, ProgressCallback};
use crate::recovery_os::{self, RecordFinding, RecordOutcome};
use crate::scrub;

/// Non-blocking singleton lock — a second concurrent doctor run skips rather
/// than queues (this is a fast, cheap, read-mostly check; queuing behind
/// another instance would gain nothing).
pub const DOCTOR_LOCK_PATH: &str = "/run/das-doctor.lock";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors that abort a drift check outright — never per-volume mount/list
/// failures, which are recorded in the report instead (see
/// [`DriftReport::volumes_failed`]).
#[derive(Debug)]
pub enum DoctorError {
    /// A lock file could not be opened or locked (distinct from the lock
    /// simply being *held*, which is [`LockAttempt::SingletonBusy`] /
    /// [`LockAttempt::MaintenanceBusy`], not an error).
    Lock(scrub::ScrubError),
}

impl std::fmt::Display for DoctorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lock(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DoctorError {}

impl From<scrub::ScrubError> for DoctorError {
    fn from(e: scrub::ScrubError) -> Self {
        Self::Lock(e)
    }
}

// ---------------------------------------------------------------------------
// Locking
// ---------------------------------------------------------------------------

/// Both locks a drift check holds, for as long as the check runs.
///
/// Unlike the scrub engine's [`scrub::ScrubLocks`], neither lock here is ever
/// acquired *blocking*: a drift check that finds either lock held simply
/// defers (exit 0) rather than waiting, because it has nothing urgent to say
/// that is worth delaying a real backup or scrub for. Acquisition order
/// (singleton, then maintenance) matches the other two holders of
/// `/run/das-maintenance.lock` — the *scheduled* `scripts/backup-run.sh` path
/// and the scrub engine (`scrub::acquire_locks`) — so those three are
/// deadlock-free as a set even though this side never blocks.
///
/// **Manual backups take the same locks** through `backup::acquire_manual_locks`, so a
/// `btrdasd doctor` run and a manual `btrdasd backup` invocation cannot mount or
/// unmount the same source volumes at once (bd `pe6`).
///
/// **Kill-signal case (documented, not handled by a signal handler).** A
/// `SIGKILL` — e.g. `systemd` escalating past `das-backup-doctor.service`'s
/// `TimeoutStartSec` (600 s plus `[das].member_wait_secs` per RAID-1 target) — gives [`mount::MountGuard`]'s `Drop` impl no chance
/// to run, so any source volumes newly mounted by this invocation are *not*
/// unmounted. The two locks are unaffected: `flock(2)` is released by the
/// kernel the instant the holding process's file descriptors close, which a
/// `SIGKILL` guarantees, so neither `/run/das-doctor.lock` nor
/// `/run/das-maintenance.lock` can be left stuck locked by a killed doctor
/// run. The leaked *mount* is the only residue, and it is inert rather than
/// actively harmful: `mount::ensure_sources_mounted` already treats an
/// already-mounted source volume as a no-op (`health::is_mountpoint` check),
/// so the next backup, scrub, or doctor run simply finds the volume mounted
/// and proceeds — the leak persists until a reboot or a manual `umount`, but
/// nothing downstream breaks because of it.
struct DoctorLocks {
    #[allow(dead_code)] // held only for its Drop (lock release) side effect
    maintenance: MaintenanceHeld,
    #[allow(dead_code)]
    singleton: scrub::FileLock,
}

/// Outcome of trying to acquire both locks without blocking.
enum LockAttempt {
    Acquired(DoctorLocks),
    /// Another `btrdasd doctor` invocation holds the singleton lock.
    SingletonBusy,
    /// Another job holds the shared maintenance lock — `holder`, as it
    /// recorded itself ([`crate::maintenance::holder_of`]).
    MaintenanceBusy {
        holder: String,
    },
}

fn try_acquire_locks_at(
    singleton_path: &Path,
    maintenance_path: &Path,
) -> Result<LockAttempt, DoctorError> {
    let Some(singleton) = scrub::FileLock::try_acquire(singleton_path)? else {
        return Ok(LockAttempt::SingletonBusy);
    };
    let Some(maintenance) = MaintenanceHeld::try_acquire_at(maintenance_path, "btrdasd doctor")?
    else {
        return Ok(LockAttempt::MaintenanceBusy {
            holder: crate::maintenance::holder_of(maintenance_path),
        });
    };
    Ok(LockAttempt::Acquired(DoctorLocks {
        maintenance,
        singleton,
    }))
}

fn try_acquire_locks() -> Result<LockAttempt, DoctorError> {
    try_acquire_locks_at(
        Path::new(DOCTOR_LOCK_PATH),
        Path::new(scrub::MAINTENANCE_LOCK_PATH),
    )
}

// ---------------------------------------------------------------------------
// Pure core — glob matching, drift computation
// ---------------------------------------------------------------------------

/// Minimal shell-style glob match (`*` = any run of characters including none,
/// `?` = exactly one character). No character classes, no `**`. Deliberately
/// hand-rolled rather than pulling in a glob crate — `[doctor].exclude`
/// patterns are simple by design (`"*.cache"`, `"Downloads/*"`), and this is
/// the same "don't add a dependency for something ~20 lines can do" call the
/// project already makes for `LazyLock<Regex>` compile-once patterns elsewhere.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_inner(&p, &t)
}

fn glob_match_inner(p: &[char], t: &[char]) -> bool {
    match p.first() {
        None => t.is_empty(),
        Some('*') => {
            // Try consuming zero or more characters of `t` for this '*'.
            glob_match_inner(&p[1..], t) || (!t.is_empty() && glob_match_inner(p, &t[1..]))
        }
        Some('?') => !t.is_empty() && glob_match_inner(&p[1..], &t[1..]),
        Some(c) => !t.is_empty() && t[0] == *c && glob_match_inner(&p[1..], &t[1..]),
    }
}

/// On-disk subvolumes that sync should have adopted: not configured, not in
/// a snapshot tree, not excluded.
pub fn compute_missing(
    on_disk: &[String],
    configured: &[String],
    exclude: &[String],
) -> Vec<String> {
    let mut missing: Vec<String> = on_disk
        .iter()
        .filter(|p| !crate::adopt::in_snapshot_tree(p))
        .filter(|p| crate::adopt::excluding_pattern(p, exclude).is_none())
        .filter(|p| !configured.contains(p))
        .cloned()
        .collect();
    missing.sort();
    missing.dedup();
    missing
}

/// Compute stale config entries: names in `configured` with no exact match in
/// `on_disk`.
pub fn compute_stale(on_disk: &[String], configured: &[String]) -> Vec<String> {
    let mut stale: Vec<String> = configured
        .iter()
        // The top level exists while its volume does: never stale.
        .filter(|c| c.as_str() != crate::adopt::TOP_LEVEL && !on_disk.contains(c))
        .cloned()
        .collect();
    stale.sort();
    stale.dedup();
    stale
}

// ---------------------------------------------------------------------------
// Source/volume grouping (pure)
// ---------------------------------------------------------------------------

/// All sources sharing one physical volume (e.g. `hdd-projects`, `hdd-media`,
/// `hdd-system`, and `hdd-audiobooks` all point at `/.btrfs-hdd`), with the
/// union of their configured subvolume names — the set the "missing" check
/// compares against, since any of those sources backing up a name means it is
/// not a gap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeGroup {
    pub volume: String,
    /// Source labels sharing this volume, in config order.
    pub source_labels: Vec<String>,
    /// Union of every subvolume name configured across those sources, in
    /// first-seen order.
    pub configured: Vec<String>,
}

/// Group `config.sources` by physical volume path, preserving first-seen
/// order for both volumes and the labels/names within each group.
pub fn group_sources_by_volume(config: &Config) -> Vec<VolumeGroup> {
    let mut groups: Vec<VolumeGroup> = Vec::new();
    for source in &config.sources {
        let group = match groups.iter_mut().find(|g| g.volume == source.volume) {
            Some(g) => g,
            None => {
                groups.push(VolumeGroup {
                    volume: source.volume.clone(),
                    source_labels: Vec::new(),
                    configured: Vec::new(),
                });
                groups.last_mut().expect("just pushed")
            }
        };
        group.source_labels.push(source.label.clone());
        // A retired entry is not backed up. If its subvolume is back on disk it
        // must read as missing, because sync will revive it rather than ignore it.
        // A top level in a source that reaches a mirror target is not backed
        // up either: the btrbk.conf renderer refuses it (bd xtnq).
        let top_level_refused = !config.mirrors_reached(source).is_empty();
        for sv in source.subvolumes.iter().filter(|e| {
            e.retired.is_none() && !(e.name == crate::adopt::TOP_LEVEL && top_level_refused)
        }) {
            if !group.configured.contains(&sv.name) {
                group.configured.push(sv.name.clone());
            }
        }
    }
    groups
}

// ---------------------------------------------------------------------------
// Orchestration — locks, mount, list, compare, unmount
// ---------------------------------------------------------------------------

/// A missing (on-disk, not configured) subvolume, attributed to the volume it
/// was found on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingSubvolume {
    pub volume: String,
    /// Source labels sharing this volume — the diff snippet must be added
    /// under one of these `[[source]]` blocks in config.toml, but which one is
    /// an operator judgment call this tool does not attempt to make (see
    /// `format_report`'s doc comment).
    pub source_labels: Vec<String>,
    pub name: String,
}

/// A stale (configured, not on-disk) subvolume, attributed to the specific
/// source whose config entry no longer matches anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleSubvolume {
    pub volume: String,
    pub source_label: String,
    pub name: String,
}

/// Full result of a drift check that actually ran (as opposed to deferring).
#[derive(Debug, Clone, Default)]
pub struct DriftReport {
    /// Volumes successfully mounted and listed.
    pub volumes_checked: usize,
    /// Volumes that could not be examined — `(volume, reason)`. A non-empty
    /// list here does not by itself fail the check (see [`DriftReport::ran`])
    /// unless *every* configured volume failed.
    pub volumes_failed: Vec<(String, String)>,
    pub missing: Vec<MissingSubvolume>,
    pub stale: Vec<StaleSubvolume>,
    /// Volumes this check mounted and could not unmount again (bd
    /// DAS-Backup-Manager-5oc).
    pub left_mounted: Vec<String>,
    /// Targets the delivery check read (bd DAS-Backup-Manager-sp78.7).
    pub targets_checked: usize,
    /// Targets it could not read — `(label, reason)`: verified, mounted and
    /// listed, or none of its pairs is known to be delivered.
    pub targets_failed: Vec<(String, String)>,
    /// Targets whose drive is not attached (`mount::target_attached`): not
    /// checked, never fresh, and not a failure — an absent target is a valid
    /// state, as it is for the backup run.
    pub targets_absent: Vec<String>,
    /// Pairs `btrbk.conf` declares whose target holds no snapshot newer than
    /// `[doctor].max_snapshot_age_days`.
    pub undelivered: Vec<UndeliveredPair>,
    /// Recovery OSes the recorded reading judges stale, behind the host,
    /// never upgraded since install, or unknown (bd DAS-Backup-Manager-xd3).
    pub recovery_os_stale: Vec<StaleRecoveryOs>,
    /// Mirror targets whose recorded reading could not be judged — `(label,
    /// why)`: never counted current, and not a failure of the check.
    pub recovery_os_not_checked: Vec<(String, String)>,
    /// Recovery OSes the recorded reading judges current.
    pub recovery_os_current: usize,
    /// The installed `btrfs` no longer lists the `-c`/`-n` options every scrub
    /// argv carries, or could not be asked (bd DAS-Backup-Manager-su1b.3).
    pub scrub_tool: Option<ScrubToolFinding>,
    /// RAID-1 targets whose record shows a degraded period, a scrub owed
    /// after one, or a record that cannot be read (bd
    /// DAS-Backup-Manager-su1b.10). Each is drift until a completed scrub
    /// clears it.
    pub raid_records: Vec<RaidFinding>,
}

/// One RAID-1 target's record, as the doctor reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaidFinding {
    pub label: String,
    /// `DEGRADED`, `SCRUB OWED` or `UNREADABLE`.
    pub status: &'static str,
    pub detail: String,
}

/// The RAID-1 record of every guarded target (`raid_guard::is_guarded`), read
/// from its primary copy under `record_dir`. No record is no finding.
pub fn raid_findings(config: &Config, record_dir: &std::path::Path) -> Vec<RaidFinding> {
    use crate::raid_guard::{self, Copy, State};
    let mut out = Vec::new();
    for t in config.targets.iter().filter(|t| raid_guard::is_guarded(t)) {
        let fsid = t.mount_uuid.as_deref().unwrap_or_default();
        let path = raid_guard::primary_path(record_dir, fsid);
        let (status, detail) = match raid_guard::read_copy(&path, fsid) {
            Copy::Absent => continue,
            Copy::Bad(e) => (
                "UNREADABLE",
                format!("{e} — a degraded mount of this target is refused until it is fixed"),
            ),
            Copy::Read(r) => {
                let members = r
                    .members
                    .iter()
                    .map(|m| format!("devid {} {}", m.devid, m.dev_uuid))
                    .collect::<Vec<_>>()
                    .join(", ");
                match r.state {
                    State::Degraded => (
                        "DEGRADED",
                        format!(
                            "last mounted degraded on {members} (since {}, last {}): every write \
                             since has one copy; replace or reattach the absent drive, then let \
                             a scrub run",
                            r.since, r.last
                        ),
                    ),
                    State::ScrubOwed => (
                        "SCRUB OWED",
                        format!(
                            "degraded on {members} from {} to {}, every member present again \
                             since {}: the pair is not trusted until a scrub begun after that \
                             completes ('btrdasd scrub run', or the monthly scrub)",
                            r.since,
                            r.last,
                            r.rejoined.unwrap_or(r.last)
                        ),
                    ),
                    // Nothing owed; the members it refuses are the guard's.
                    State::Settled => continue,
                }
            }
        };
        out.push(RaidFinding {
            label: t.label.clone(),
            status,
            detail: format!("{detail} [{}]", path.display()),
        });
    }
    out
}

/// Why the scrub tool check is a finding: what was read, and the `btrfs-progs`
/// version it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrubToolFinding {
    /// `btrfs-progs vX.Y`, or `unknown` when `btrfs --version` could not be read.
    pub version: String,
    /// What the probe found.
    pub detail: String,
}

/// A recovery OS whose recorded reading is stale (bd DAS-Backup-Manager-xd3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleRecoveryOs {
    /// The mirror target's label.
    pub drive: String,
    /// When the reading was taken, `YYYY-MM-DD HH:MM UTC`.
    pub checked: String,
    /// Whole days since the last applied upgrade, else the install; `None`
    /// when neither is known.
    pub age_days: Option<i64>,
    /// Why it is stale, as the nightly report and `health` say it.
    pub reasons: Vec<String>,
}

impl DriftReport {
    /// Whether any drift (missing, stale, undelivered or a stale recovery
    /// OS) was found.
    pub fn has_drift(&self) -> bool {
        !self.missing.is_empty()
            || !self.stale.is_empty()
            || !self.undelivered.is_empty()
            || !self.recovery_os_stale.is_empty()
            || self.scrub_tool.is_some()
            || !self.raid_records.is_empty()
    }

    /// Record what [`crate::recovery_os::judge_records`] found. Only the
    /// presentation lives here; the judgement is `recovery_os::assess`.
    pub fn set_recovery_os(&mut self, findings: Vec<RecordFinding>) {
        self.recovery_os_stale.clear();
        self.recovery_os_not_checked.clear();
        self.recovery_os_current = 0;
        for f in findings {
            match f.outcome {
                RecordOutcome::NotChecked { why } => {
                    self.recovery_os_not_checked.push((f.label, why));
                }
                RecordOutcome::Judged {
                    checked,
                    assessment,
                } if assessment.stale => self.recovery_os_stale.push(StaleRecoveryOs {
                    drive: f.label,
                    checked,
                    age_days: assessment.age_days,
                    reasons: assessment.reasons,
                }),
                RecordOutcome::Judged { .. } => self.recovery_os_current += 1,
            }
        }
    }

    /// Whether any mirror target had an item at all.
    fn has_recovery_os_item(&self) -> bool {
        self.recovery_os_current > 0
            || !self.recovery_os_stale.is_empty()
            || !self.recovery_os_not_checked.is_empty()
    }

    /// Whether the check examined at least one volume. `false` means "could
    /// not run" — every configured volume failed to mount or list.
    pub fn ran(&self) -> bool {
        self.volumes_checked > 0
    }

    /// The single, canonical "this run needs attention" bit — `true` when
    /// there is drift, OR at least one volume could not be examined even
    /// though others were (a genuine finding: that volume's subvolumes went
    /// unchecked, which is exactly the kind of gap this tool exists to
    /// surface, not silently swallow).
    ///
    /// [`format_report`], the `--email` trigger in `main.rs`, and `main.rs`'s
    /// `exit_code_for_doctor()` all read from this one method rather than
    /// re-deriving "not clean" three separate times — a prior version computed the same
    /// condition inline in each of those three places and let the exit-code
    /// copy drift out of sync with the other two (a volume failure among
    /// otherwise-clean volumes reported `DRIFT DETECTED — FAILURE` and sent a
    /// failure email while still exiting 0). Any future third state must be
    /// added here, not at a call site.
    pub fn not_clean(&self) -> bool {
        self.has_drift() || self.could_not_examine()
    }

    /// Something went unexamined: a source volume or a target that could not
    /// be read, or one the check could not unmount. An operational fault, not
    /// a finding: it outranks drift in the exit code.
    pub fn could_not_examine(&self) -> bool {
        !self.volumes_failed.is_empty()
            || !self.left_mounted.is_empty()
            || !self.targets_failed.is_empty()
    }
}

/// A pair `btrbk.conf` declares that its target holds no recent snapshot of
/// (bd DAS-Backup-Manager-sp78.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndeliveredPair {
    pub target: String,
    pub source_label: String,
    pub subvolume: String,
    /// The name btrbk gives the subvolume's snapshots.
    pub snapshot_name: String,
    /// The newest snapshot of the pair the target holds, as `YYYY-MM-DD`;
    /// `None` when it holds none at all.
    pub newest: Option<String>,
    /// How many days old that is, `None` with it.
    pub age_days: Option<i64>,
    /// The limit it was held to (`[doctor].max_snapshot_age_days`).
    pub limit_days: u32,
}

/// What the delivery check found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DeliveryCheck {
    pub targets_checked: usize,
    pub targets_failed: Vec<(String, String)>,
    pub targets_absent: Vec<String>,
    pub undelivered: Vec<UndeliveredPair>,
}

/// The delivery check: every target holds a snapshot of every pair
/// `btrbk.conf` declares for it, newer than `[doctor].max_snapshot_age_days`
/// (bd DAS-Backup-Manager-sp78.7). Pure: `today` is a day number
/// ([`civil_days`]), `attached` says whether the target's drive is present
/// at all, `verify` proves a target is the real, mounted drive and `list_dir`
/// reads a directory on it.
///
/// A pair's snapshots on a target are the entries `<snapshot name>.<timestamp>`
/// of its directory; the newest of them is its delivery. A target is checked
/// only when a declared pair goes to it, and only once it is verified: a
/// target that cannot be verified, or whose directory cannot be listed
/// (anything but "no such directory", which is a pair never sent), is a
/// failure and none of its pairs is reported fresh or stale. A target whose
/// drive is not attached is neither checked nor a failure: it is listed as
/// absent, and none of its pairs is reported fresh either.
pub fn delivery_check(
    config: &Config,
    today: i64,
    attached: &dyn Fn(&crate::config::Target) -> bool,
    verify: &dyn Fn(&crate::config::Target) -> Result<(), String>,
    list_dir: &dyn Fn(&Path) -> std::io::Result<Vec<String>>,
) -> DeliveryCheck {
    let limit = i64::from(config.doctor.max_snapshot_age_days);
    let pairs = crate::btrbk_conf::declared_pairs(config);
    let mut targets: Vec<&crate::config::Target> = Vec::new();
    for p in &pairs {
        if !targets.iter().any(|t| t.label == p.target.label) {
            targets.push(p.target);
        }
    }
    let mut out = DeliveryCheck::default();
    for target in targets {
        if !attached(target) {
            out.targets_absent.push(target.label.clone());
            continue;
        }
        if let Err(why) = verify(target) {
            out.targets_failed.push((target.label.clone(), why));
            continue;
        }
        let mine: Vec<_> = pairs
            .iter()
            .filter(|p| p.target.label == target.label)
            .collect();
        let mut listed: Vec<(String, Vec<String>)> = Vec::new();
        let mut unreadable = None;
        for pair in &mine {
            let dir = pair.target_dir();
            if listed.iter().any(|(d, _)| *d == dir) {
                continue;
            }
            match list_dir(Path::new(&dir)) {
                Ok(names) => listed.push((dir, names)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    listed.push((dir, Vec::new()))
                }
                Err(e) => {
                    unreadable = Some(format!("{dir} could not be listed: {e}"));
                    break;
                }
            }
        }
        if let Some(why) = unreadable {
            out.targets_failed.push((target.label.clone(), why));
            continue;
        }
        out.targets_checked += 1;
        for pair in mine {
            let dir = pair.target_dir();
            let names = listed
                .iter()
                .find(|(d, _)| *d == dir)
                .map_or(&[][..], |(_, n)| n.as_slice());
            let newest = names
                .iter()
                .filter_map(|n| snapshot_day(n, &pair.snapshot_name))
                .max();
            let age = newest.map(|d| today - d);
            if age.is_some_and(|a| a <= limit) {
                continue;
            }
            out.undelivered.push(UndeliveredPair {
                target: target.label.clone(),
                source_label: pair.source.label.clone(),
                subvolume: pair.subvolume.name.clone(),
                snapshot_name: pair.snapshot_name.clone(),
                newest: newest.map(day_text),
                age_days: age,
                limit_days: config.doctor.max_snapshot_age_days,
            });
        }
    }
    out
}

/// The day a target directory entry `entry` dates `name`'s snapshot to, as a
/// day number: `<name>.<YYYYMMDD>`, then nothing or a time (`T…`) or a
/// counter (`_N`) — btrbk's `short`, `long` and `long-iso` timestamp formats.
/// Anything else, a date that does not exist included, is not a snapshot of
/// `name`.
fn snapshot_day(entry: &str, name: &str) -> Option<i64> {
    let stamp = entry.strip_prefix(name)?.strip_prefix('.')?;
    let (date, rest) = (stamp.get(..8)?, &stamp[8..]);
    if !date.bytes().all(|b| b.is_ascii_digit())
        || !(rest.is_empty() || rest.starts_with(['T', '_']))
    {
        return None;
    }
    civil_days(
        date[..4].parse().ok()?,
        date[4..6].parse().ok()?,
        date[6..].parse().ok()?,
    )
}

/// `YYYY-MM-DD` of a day number (the inverse of [`civil_days`]).
fn day_text(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Today's date on this host's clock, as a day number. Snapshot names carry
/// local dates, so the day is the local one.
fn local_today() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as libc::time_t);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `secs` is a valid time_t and `tm` a properly allocated libc::tm.
    unsafe { libc::localtime_r(&secs, &mut tm) };
    days_from_tm(tm.tm_year.into(), tm.tm_mon.into(), tm.tm_mday.into())
}

/// The day number of a `struct tm`'s date: `tm_year` counts from 1900 and
/// `tm_mon` from 0. A date `tm` cannot hold (never one `localtime_r` gives)
/// is day 0, which every snapshot reads as long past.
fn days_from_tm(tm_year: i64, tm_mon: i64, tm_mday: i64) -> i64 {
    civil_days(tm_year + 1900, tm_mon + 1, tm_mday).unwrap_or(0)
}

/// Days since 1970-01-01 of a proleptic Gregorian date, `None` for a date
/// that does not exist.
pub fn civil_days(y: i64, m: i64, d: i64) -> Option<i64> {
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let in_month = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if d < 1 || d > in_month {
        return None;
    }
    // Days from civil, after Howard Hinnant: years counted from 1 March, in
    // 400-year eras of 146097 days.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Whether `btrfs scrub start --help` lists the `-c` and `-n` option lines
/// (`-c CLASS`, `-n CDATA`) that `scrub::ScrubIoClass::args` puts on every scrub
/// argv; returns `(has_c, has_n)`. Matches option lines only (leading
/// whitespace, then the option and a space), never a mention in prose.
pub fn scrub_help_ioprio_options(help: &str) -> (bool, bool) {
    let lists = |opt: &str| {
        help.lines().any(|l| {
            l.trim_start()
                .strip_prefix(opt)
                .is_some_and(|rest| rest.starts_with(' '))
        })
    };
    (lists("-c"), lists("-n"))
}

/// Ask the installed `btrfs` whether it still accepts the ioprio options the
/// scrub argv carries (bd DAS-Backup-Manager-su1b.3). Runs `btrfs scrub start
/// --help` and `btrfs --version` only; no scrub starts. `None` = both options
/// are listed. A probe that fails is a finding, never "fine".
pub fn scrub_tool_check(runner: &dyn crate::fsutil::CommandRunner) -> Option<ScrubToolFinding> {
    use std::process::Command;
    let version = match runner.output(Command::new("btrfs").arg("--version")) {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .next()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| "unknown".to_string()),
        _ => "unknown".to_string(),
    };
    let help = match runner.output(Command::new("btrfs").args(["scrub", "start", "--help"])) {
        Ok(o) if o.status.success() => {
            let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&o.stderr));
            text
        }
        Ok(o) => {
            return Some(ScrubToolFinding {
                version,
                detail: format!(
                    "'btrfs scrub start --help' failed ({}); could not confirm that scrubs still accept -c and -n",
                    o.status
                ),
            });
        }
        Err(e) => {
            return Some(ScrubToolFinding {
                version,
                detail: format!(
                    "'btrfs scrub start --help' could not be run ({e}); could not confirm that scrubs still accept -c and -n"
                ),
            });
        }
    };
    let (has_c, has_n) = scrub_help_ioprio_options(&help);
    if has_c && has_n {
        return None;
    }
    let gone: Vec<&str> = [(!has_c).then_some("-c"), (!has_n).then_some("-n")]
        .into_iter()
        .flatten()
        .collect();
    Some(ScrubToolFinding {
        version,
        detail: format!(
            "'btrfs scrub start --help' no longer lists {}; every scrub argv carries -c and -n (-c 1 -n 0 or -c 2 -n 0), so scrubs will fail at the next pass",
            gone.join(" and ")
        ),
    })
}

/// Outcome of a full `run_drift_check` invocation. One value per process run,
/// so the size of the `Ran` report costs nothing worth boxing it for.
#[allow(clippy::large_enum_variant)]
pub enum DoctorOutcome {
    /// A lock was held by another process — this invocation deferred without
    /// examining anything. Always maps to exit code 0 (see `main.rs`).
    Deferred { reason: String },
    /// The check ran (successfully or not) — see [`DriftReport::ran`].
    Ran(DriftReport),
}

/// Turn volume listings into a report. A volume whose listing failed, or that
/// has no listing at all, is recorded in `volumes_failed` and nothing is
/// computed for it: "could not look" must never read as "nothing missing".
pub fn drift_from_listings(config: &Config, listings: &[VolumeListing]) -> DriftReport {
    let groups = group_sources_by_volume(config);
    let mut report = DriftReport::default();
    // volume -> on-disk list, so the per-source stale check below doesn't
    // need the listing again for volumes multiple sources share.
    let mut on_disk_by_volume: Vec<(&str, &Vec<String>)> = Vec::new();
    let exclude = config.exclude_patterns();

    for group in &groups {
        let listing = listings.iter().find(|l| l.volume == group.volume);
        match listing.map(|l| &l.subvolumes) {
            Some(Ok(on_disk)) => {
                report.volumes_checked += 1;
                for name in compute_missing(on_disk, &group.configured, &exclude) {
                    report.missing.push(MissingSubvolume {
                        volume: group.volume.clone(),
                        source_labels: group.source_labels.clone(),
                        name,
                    });
                }
                on_disk_by_volume.push((group.volume.as_str(), on_disk));
            }
            Some(Err(why)) => {
                report
                    .volumes_failed
                    .push((group.volume.clone(), why.clone()));
            }
            None => {
                report
                    .volumes_failed
                    .push((group.volume.clone(), "volume was not listed".to_string()));
            }
        }
    }

    // Stale check is per-source (each config entry belongs to exactly one
    // source), skipped entirely for a source whose volume failed above. A
    // retired entry is expected to be absent, so it is never stale.
    for source in &config.sources {
        let Some((_, on_disk)) = on_disk_by_volume.iter().find(|(v, _)| *v == source.volume) else {
            continue;
        };
        let configured: Vec<String> = source
            .subvolumes
            .iter()
            .filter(|sv| sv.retired.is_none())
            .map(|sv| sv.name.clone())
            .collect();
        for name in compute_stale(on_disk, &configured) {
            report.stale.push(StaleSubvolume {
                volume: source.volume.clone(),
                source_label: source.label.clone(),
                name,
            });
        }
    }
    report
}

/// Mount sources, list every configured volume, unmount, and build the
/// report. Never returns `Err` — per-volume failures are recorded in
/// [`DriftReport::volumes_failed`] instead, matching the scrub engine's
/// "some targets fail, the pass still ran" philosophy (`exit_code_for_pass`
/// in `main.rs`): a check that examined 3 of 4 volumes still ran.
fn perform_drift_check(
    config: &Config,
    progress: &dyn ProgressCallback,
    held: &MaintenanceHeld,
) -> DriftReport {
    let mut guard = mount::ensure_sources_mounted(config, progress);
    let listings =
        crate::adopt::list_volumes(config, &crate::fsutil::SystemRunner, &health::is_mountpoint);
    let mut report = drift_from_listings(config, &listings);
    report.left_mounted = guard.unmount(progress);
    perform_delivery_check(config, progress, held, &mut report);
    perform_recovery_os_check(config, &mut report);
    report.scrub_tool = scrub_tool_check(&crate::fsutil::SystemRunner);
    // After the delivery check: its mount is the guarded one, which turns a
    // degraded record into a scrub owed when every member is back.
    report.raid_records = raid_findings(config, &crate::raid_guard::record_dir());
    report
}

/// The recovery OS item: the recorded reading the nightly run keeps, judged
/// against today and the host as it is now. Reads one JSON file and runs
/// `uname` and `pacman -Q`; mounts nothing and reads no recovery drive.
fn perform_recovery_os_check(config: &Config, report: &mut DriftReport) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    report.set_recovery_os(recovery_os::judge_records(
        config,
        &recovery_os::load_state(&recovery_os::state_path()),
        &recovery_os::host_versions,
        &crate::caldate::local_today(),
        now,
    ));
}

/// Every target a declared pair goes to, once, when no target could be
/// mounted: one whose drive is attached is a failure whose reason is `why`;
/// one whose drive is not attached is absent, not a failure. Returns
/// `(failed, absent)`.
fn unmounted_targets(
    config: &Config,
    why: &str,
    attached: &dyn Fn(&crate::config::Target) -> bool,
) -> (Vec<(String, String)>, Vec<String>) {
    let mut failed: Vec<(String, String)> = Vec::new();
    let mut absent: Vec<String> = Vec::new();
    for pair in crate::btrbk_conf::declared_pairs(config) {
        let label = &pair.target.label;
        if failed.iter().any(|(l, _)| l == label) || absent.contains(label) {
            continue;
        }
        if attached(pair.target) {
            failed.push((label.clone(), format!("no target could be mounted: {why}")));
        } else {
            absent.push(label.clone());
        }
    }
    (failed, absent)
}

/// The delivery check against the real targets (bd DAS-Backup-Manager-sp78.7):
/// mount them under the maintenance lock the check holds, prove each is the
/// drive the configuration names (`mount::verify_write_targets`, the guard
/// that keeps a bare mount point from being read as an empty drive), list
/// what the declared pairs' directories hold, unmount. Nothing is written to
/// a target. With no declared pair there is nothing to check and no target is
/// mounted; when no target can be mounted, every target a pair goes to whose
/// drive is attached is a failure, and the rest are absent.
fn perform_delivery_check(
    config: &Config,
    progress: &dyn ProgressCallback,
    held: &MaintenanceHeld,
    report: &mut DriftReport,
) {
    let pairs = crate::btrbk_conf::declared_pairs(config);
    if pairs.is_empty() {
        return;
    }
    progress.on_stage(
        "Checking that every target holds a recent snapshot of each pair",
        1,
    );
    let mut guard =
        match mount::ensure_targets_mounted(config, crate::raid_guard::Job::Doctor, progress, held)
        {
            Ok(guard) => guard,
            Err(e) => {
                (report.targets_failed, report.targets_absent) =
                    unmounted_targets(config, &e.to_string(), &mount::target_attached);
                return;
            }
        };
    let check = delivery_check(
        config,
        local_today(),
        &mount::target_attached,
        &|t| {
            mount::verify_write_targets(
                std::slice::from_ref(t),
                std::slice::from_ref(&t.label),
                progress,
            )
        },
        &|dir| {
            std::fs::read_dir(dir)?
                .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect()
        },
    );
    report.left_mounted.extend(guard.unmount(progress));
    report.targets_checked = check.targets_checked;
    report.targets_failed.extend(check.targets_failed);
    report.targets_absent = check.targets_absent;
    report.undelivered = check.undelivered;
}

/// Run the drift check: acquire locks (non-blocking, deferring rather than
/// waiting if either is held), mount sources, compare, unmount, report.
pub fn run_drift_check(
    config: &Config,
    progress: &dyn ProgressCallback,
) -> Result<DoctorOutcome, DoctorError> {
    match try_acquire_locks()? {
        LockAttempt::SingletonBusy => {
            let reason =
                format!("Another doctor run holds {DOCTOR_LOCK_PATH} — skipping this invocation");
            progress.on_log(LogLevel::Info, &reason);
            Ok(DoctorOutcome::Deferred { reason })
        }
        LockAttempt::MaintenanceBusy { holder } => {
            let reason = format!("DAS maintenance lock held by {holder} — skipping drift check");
            progress.on_log(LogLevel::Info, &reason);
            Ok(DoctorOutcome::Deferred { reason })
        }
        LockAttempt::Acquired(locks) => {
            progress.on_stage("Checking for subvolume drift", 1);
            let report = perform_drift_check(config, progress, &locks.maintenance);
            progress.on_complete(
                !report.has_drift(),
                &format!(
                    "{} volume(s) checked, {} missing, {} stale, {} undelivered, {} stale recovery OS(es), scrub tool {}",
                    report.volumes_checked,
                    report.missing.len(),
                    report.stale.len(),
                    report.undelivered.len(),
                    report.recovery_os_stale.len(),
                    if report.scrub_tool.is_some() { "drift" } else { "ok" }
                ),
            );
            Ok(DoctorOutcome::Ran(report))
            // `locks` drops here, releasing both file locks.
        }
    }
}

// ---------------------------------------------------------------------------
// Reporting
// ---------------------------------------------------------------------------
/// Render a human-readable report, shared verbatim as both the console output
/// and the email body (mirrors `scrub::format_scrub_report`'s approach — the
/// mailer derives its subject status word from the literal string `FAILURE`
/// appearing in the body, so the header below always contains it whenever the
/// check found drift, a volume failure, or could not run at all).
///
/// A missing subvolume is reported as a failure of the backup run's own
/// adoption step, never as a to-do list: the fix is to find out why sync did
/// not adopt it, not to edit `config.toml` by hand.
pub fn format_report(report: &DriftReport) -> String {
    let sep = "═".repeat(63);
    let thin = "─".repeat(63);
    let mut r = String::with_capacity(2048);

    let overall = if !report.ran() {
        "COULD NOT RUN — FAILURE"
    } else if report.not_clean() {
        "DRIFT DETECTED — FAILURE"
    } else {
        "NO DRIFT — CLEAN"
    };

    r.push_str(&format!(
        "{sep}\n  DAS Subvolume Drift Report\n  Status: {overall}\n{sep}\n"
    ));

    // The deciding lines first (spec rule 2): each check that found
    // something, status word first, and the section below that says more.
    // The same rows close the report as its RESULT (rule 3).
    let checks = result_rows(report);
    if report.not_clean() {
        r.push_str("── NEEDS ATTENTION ──\n");
        for c in checks.iter().filter(|c| c.status != "OK") {
            r.push_str(&format!(
                "  {:<8}{}: {}  (see {} below)\n",
                c.status, c.name, c.text, c.section
            ));
        }
        r.push('\n');
    }
    // The first section a reader meets under the status is the first finding.
    r.push_str("\n".trim_end_matches('\n'));

    if !report.volumes_failed.is_empty() {
        r.push_str(&format!("\nVOLUMES NOT CHECKED\n{thin}\n"));
        for (volume, detail) in &report.volumes_failed {
            r.push_str(&format!("  {volume}: {detail}\n"));
        }
    }

    if !report.missing.is_empty() {
        r.push_str(&format!(
            "\nNOT BACKED UP — the backup run should have adopted these\n{thin}\n"
        ));
        for m in &report.missing {
            r.push_str(&format!(
                "  {}  (volume {}, source(s): {})\n",
                crate::adopt::display_name(&m.name),
                m.volume,
                m.source_labels.join(", ")
            ));
        }
        r.push_str(
            "\n  The backup run adopts new subvolumes by itself. One appearing here means\n  \
             that step failed or has not run since the subvolume was created. See what\n  \
             it would do with:  sudo btrdasd subvol sync --dry-run\n",
        );
    }

    if !report.stale.is_empty() {
        r.push_str(&format!(
            "\nSTALE CONFIG ENTRIES (configured, not retired, not found on disk)\n{thin}\n"
        ));
        for s in &report.stale {
            r.push_str(&format!(
                "  {}  (source: {}, volume: {})\n",
                s.name, s.source_label, s.volume
            ));
        }
    }

    if !report.targets_failed.is_empty() {
        r.push_str(&format!("\nTARGETS NOT CHECKED\n{thin}\n"));
        for (label, detail) in &report.targets_failed {
            r.push_str(&format!("  {label}: {detail}\n"));
        }
        r.push_str(
            "\n  A target that could not be read is never taken as up to date: none of its\n  \
             pairs was checked.\n",
        );
    }

    if !report.targets_absent.is_empty() {
        r.push_str(&format!("\nTARGETS NOT ATTACHED (not checked)\n{thin}\n"));
        for label in &report.targets_absent {
            r.push_str(&format!("  {label}\n"));
        }
        r.push_str(
            "\n  Their drives are not attached, so none of their pairs was checked. Attach\n  \
             one and run the check again to read it.\n",
        );
    }

    if !report.undelivered.is_empty() {
        r.push_str(&format!(
            "\nUNDELIVERED — a target holds no snapshot of a declared pair newer than its limit\n{thin}\n"
        ));
        for u in &report.undelivered {
            let name = crate::adopt::display_name(&u.subvolume);
            match (&u.newest, u.age_days) {
                (Some(newest), Some(age)) => r.push_str(&format!(
                    "  {name}  (source: {}, target: {}): newest snapshot {newest}, {age} days old (limit {})\n",
                    u.source_label, u.target, u.limit_days
                )),
                _ => r.push_str(&format!(
                    "  {name}  (source: {}, target: {}): no snapshot at all (limit {} days)\n",
                    u.source_label, u.target, u.limit_days
                )),
            }
        }
        r.push_str(
            "\n  The backup run sends every declared pair to its target; one listed here\n  \
             was skipped or failed without failing the run. Read the last backup report\n  \
             and the btrbk log for the pair.\n",
        );
    }

    if !report.recovery_os_stale.is_empty() {
        r.push_str(&format!(
            "\nSTALE RECOVERY OSES — judged from the reading the backup run recorded\n{thin}\n"
        ));
        for s in &report.recovery_os_stale {
            r.push_str(&format!("  {}  (reading of {}):\n", s.drive, s.checked));
            for reason in &s.reasons {
                r.push_str(&format!("    {}\n", crate::holders::safe(reason)));
            }
        }
        r.push_str(
            "\n  A recovery OS is the system to boot when the host cannot. Update it with it\n  \
             booted, never from the host (docs/DISASTER-RECOVERY-GUIDE.md, section Keeping the recovery OSes current).\n",
        );
    }

    if !report.recovery_os_not_checked.is_empty() {
        r.push_str(&format!(
            "\nRECOVERY OSES NOT CHECKED (no reading to judge; never taken as current)\n{thin}\n"
        ));
        for (label, why) in &report.recovery_os_not_checked {
            r.push_str(&format!("  {label}: {}\n", crate::holders::safe(why)));
        }
    }

    if let Some(f) = &report.scrub_tool {
        r.push_str(&format!(
            "\nSCRUB TOOL — the installed btrfs may reject the scrub options\n{thin}\n"
        ));
        r.push_str(&format!("  {}: {}\n", f.version, f.detail));
        r.push_str(
            "\n  The monthly scrub passes -c 1 -n 0 or -c 2 -n 0 (scrub.rs, ScrubIoClass) to\n  \
             every 'btrfs scrub start'. If btrfs rejects them each target's scrub fails\n  \
             while 'btrdasd scrub run' still exits 0. Before the next 1st-of-month scrub,\n  \
             find the replacement in 'man btrfs-scrub' and update ScrubIoClass, or hold\n  \
             btrfs-progs at the last version that lists them.\n",
        );
    }

    if !report.raid_records.is_empty() {
        r.push_str(&format!(
            "\nRAID-1 TARGETS — degraded periods and scrubs owed\n{thin}\n"
        ));
        for f in &report.raid_records {
            r.push_str(&format!("  {}: {}: {}\n", f.label, f.status, f.detail));
        }
    }

    if !report.left_mounted.is_empty() {
        r.push_str(&format!(
            "\nLEFT MOUNTED — the check mounted these and could not unmount them\n{thin}\n"
        ));
        for volume in &report.left_mounted {
            r.push_str(&format!("  {volume}\n"));
        }
    }

    r.push_str(&format!("\nRESULT\n{thin}\n"));
    for c in &checks {
        r.push_str(&format!("  {:<22}{:<7}{}\n", c.name, c.status, c.text));
    }
    r.push_str(&format!("\n{sep}\n"));
    r
}

/// The emailed body when the drift check could not run at all (`btrdasd
/// doctor --email`, bd DAS-Backup-Manager-3gzs.12): the header of
/// [`format_report`], the reason set apart status word first, one RESULT row.
/// The word `FAILURE` stays in the status line, where the mailer reads it.
pub fn format_could_not_run(why: &str) -> String {
    let sep = "═".repeat(63);
    let thin = "─".repeat(63);
    format!(
        "{sep}\n  DAS Subvolume Drift Report\n  Status: COULD NOT RUN — FAILURE\n{sep}\n\
         ── NEEDS ATTENTION ──\n  {:<8}The drift check could not run: {why}\n\n\
         RESULT\n{thin}\n  {:<22}{:<7}could not run\n\n{sep}\n",
        "FAILED", "Drift check", "FAIL"
    )
}

/// One check of the drift report as its RESULT row shows it: what was
/// checked, `OK`, `DRIFT` (a finding) or `FAIL` (something could not be
/// examined), the counts in words, and the section that lists the details.
struct ResultRow {
    name: &'static str,
    status: &'static str,
    text: String,
    section: &'static str,
}

/// The RESULT rows, in the order the old SUMMARY gave its counts; a check
/// the old SUMMARY did not count (scrub tool, RAID-1 records, volumes left
/// mounted) has a row only when it found something.
fn result_rows(report: &DriftReport) -> Vec<ResultRow> {
    let row = |name, bad: bool, fail: bool, text: String, section| ResultRow {
        name,
        status: if !bad {
            "OK"
        } else if fail {
            "FAIL"
        } else {
            "DRIFT"
        },
        text,
        section,
    };
    let mut rows = vec![
        row(
            "Volumes",
            !report.volumes_failed.is_empty(),
            true,
            format!(
                "{} checked, {} not checked",
                report.volumes_checked,
                report.volumes_failed.len()
            ),
            "VOLUMES NOT CHECKED",
        ),
        row(
            "Missing subvolumes",
            !report.missing.is_empty(),
            false,
            format!("{} not backed up", report.missing.len()),
            "NOT BACKED UP",
        ),
        row(
            "Stale config entries",
            !report.stale.is_empty(),
            false,
            format!("{} found", report.stale.len()),
            "STALE CONFIG ENTRIES",
        ),
        row(
            "Targets",
            !report.targets_failed.is_empty(),
            true,
            format!(
                "{} checked, {} not checked",
                report.targets_checked,
                report.targets_failed.len()
            ),
            "TARGETS NOT CHECKED",
        ),
        row(
            "Undelivered pairs",
            !report.undelivered.is_empty(),
            false,
            format!("{} found", report.undelivered.len()),
            "UNDELIVERED",
        ),
    ];
    if report.has_recovery_os_item() {
        rows.push(row(
            "Recovery OSes",
            !report.recovery_os_stale.is_empty(),
            false,
            format!("{} stale", report.recovery_os_stale.len()),
            "STALE RECOVERY OSES",
        ));
    }
    if let Some(f) = &report.scrub_tool {
        rows.push(row(
            "Scrub tool",
            true,
            false,
            format!("{} may reject the scrub options", f.version),
            "SCRUB TOOL",
        ));
    }
    if !report.raid_records.is_empty() {
        rows.push(row(
            "RAID-1 targets",
            true,
            false,
            format!("{} with a finding", report.raid_records.len()),
            "RAID-1 TARGETS",
        ));
    }
    if !report.left_mounted.is_empty() {
        rows.push(row(
            "Left mounted",
            true,
            true,
            format!("{} not unmounted", report.left_mounted.len()),
            "LEFT MOUNTED",
        ));
    }
    rows
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod raid_record_tests {
    use super::*;
    use crate::config::{Retention, Target, TargetRole};
    use crate::raid_guard::{self, PeriodMember, Record, State};

    const FS: &str = "5eed0016-0000-4000-8000-000000000016";

    fn config() -> Config {
        let t = Target {
            label: "primary".into(),
            serial: "SERIAL11".into(),
            serials: vec!["SERIAL11".into(), "SERIAL12".into()],
            mount_uuid: Some(FS.into()),
            mount: "/mnt/p".into(),
            role: TargetRole::Primary,
            retention: Retention {
                daily: 1,
                weekly: 0,
                monthly: 0,
                yearly: 0,
            },
            display_name: "p".into(),
            esp_partuuid: None,
        };
        let mut single = t.clone();
        single.label = "recovery".into();
        single.serials = vec!["SERIAL04".into()];
        Config {
            targets: vec![t, single],
            ..Config::default()
        }
    }

    #[test]
    fn a_scrub_owed_or_an_unreadable_record_is_drift_until_cleared() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(
            raid_findings(&config(), dir.path()).is_empty(),
            "no record, no finding"
        );
        let owed = Record {
            fsid: FS.into(),
            state: State::ScrubOwed,
            members: vec![PeriodMember {
                devid: 1,
                dev_uuid: "5eed00a1-0000-4000-8000-0000000000a1".into(),
                generation: 3,
            }],
            since: 1,
            last: 2,
            rejoined: Some(3),
            rejected: Vec::new(),
        };
        let path = raid_guard::primary_path(dir.path(), FS);
        raid_guard::write_copy(&path, &owed, true).unwrap();
        let found = raid_findings(&config(), dir.path());
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].label.as_str(), found[0].status),
            ("primary", "SCRUB OWED")
        );
        let report = DriftReport {
            volumes_checked: 1,
            raid_records: found,
            ..DriftReport::default()
        };
        assert!(report.has_drift() && report.not_clean());
        let text = format_report(&report);
        assert!(
            text.contains("RAID-1 TARGETS") && text.contains("SCRUB OWED"),
            "{text}"
        );
        std::fs::write(&path, "junk").unwrap();
        assert_eq!(raid_findings(&config(), dir.path())[0].status, "UNREADABLE");
        std::fs::remove_file(&path).unwrap();
        assert!(raid_findings(&config(), dir.path()).is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Source, SubvolConfig};

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    // -- glob_match --------------------------------------------------------

    #[test]
    fn glob_match_exact() {
        assert!(glob_match("foo", "foo"));
        assert!(!glob_match("foo", "bar"));
    }

    #[test]
    fn glob_match_star_suffix() {
        assert!(glob_match("*.cache", "build.cache"));
        assert!(glob_match("*.cache", ".cache"));
        assert!(!glob_match("*.cache", "cache.txt"));
    }

    #[test]
    fn glob_match_star_prefix() {
        assert!(glob_match("Downloads/*", "Downloads/movie.iso"));
        assert!(!glob_match("Downloads/*", "Uploads/movie.iso"));
        // '*' matches zero characters too
        assert!(glob_match("Downloads/*", "Downloads/"));
    }

    #[test]
    fn glob_match_question_mark() {
        assert!(glob_match("v?.0", "v1.0"));
        assert!(!glob_match("v?.0", "v10.0"));
    }

    #[test]
    fn glob_match_multiple_stars() {
        assert!(glob_match("*foo*bar*", "xxfooyybarzz"));
        assert!(!glob_match("*foo*bar*", "xxfooyy"));
    }

    // -- compute_missing / compute_stale -------------------------------------

    #[test]
    fn compute_missing_uses_the_same_rules_as_sync() {
        let on_disk = s(&[
            "@",
            "@home",
            "@cache/stremio",
            "@steam",
            ".snapshots/1/snapshot",
            "@tmp",
            "new",
        ]);
        let configured = s(&["@", "@home"]);
        let exclude = s(&["@tmp", "@var-tmp", "@cache"]);
        // "@steam" is reported: a name that looks rebuildable is no longer a
        // reason to leave a subvolume out.
        assert_eq!(
            compute_missing(&on_disk, &configured, &exclude),
            s(&["@steam", "new"])
        );
    }

    #[test]
    fn compute_missing_finds_new_subvolumes() {
        let on_disk = s(&["@", "@home", "Projects/new-project"]);
        let configured = s(&["@", "@home"]);
        assert_eq!(
            compute_missing(&on_disk, &configured, &[]),
            s(&["Projects/new-project"])
        );
    }

    #[test]
    fn compute_missing_never_reports_snapshot_trees() {
        let on_disk = s(&[
            "@",
            ".snapshots/1/snapshot",
            "Audiobooks/.btrbk-snapshots/foo.20260101",
            ".btrbk-snapshots",
        ]);
        assert!(compute_missing(&on_disk, &s(&["@"]), &[]).is_empty());
    }

    #[test]
    fn compute_missing_excludes_user_patterns_and_what_is_nested_under_them() {
        let on_disk = s(&["@", "scratch.cache", "scratch.cache/inner"]);
        let missing = compute_missing(&on_disk, &s(&["@"]), &s(&["*.cache"]));
        assert!(missing.is_empty(), "{missing:?}");
    }

    #[test]
    fn compute_missing_sorted_and_deduped() {
        let on_disk = s(&["zeta", "alpha", "alpha"]);
        assert_eq!(compute_missing(&on_disk, &[], &[]), s(&["alpha", "zeta"]));
    }

    #[test]
    fn compute_stale_finds_removed_subvolumes() {
        let on_disk = s(&["@", "@home"]);
        let configured = s(&["@", "@home", "@deleted-project"]);
        assert_eq!(
            compute_stale(&on_disk, &configured),
            s(&["@deleted-project"])
        );
    }

    #[test]
    fn compute_stale_empty_when_all_present() {
        let on_disk = s(&["@", "@home"]);
        let configured = s(&["@", "@home"]);
        assert!(compute_stale(&on_disk, &configured).is_empty());
    }

    // -- group_sources_by_volume ---------------------------------------------

    fn source(label: &str, volume: &str, subvols: &[&str]) -> Source {
        Source {
            label: label.into(),
            volume: volume.into(),
            subvolumes: subvols
                .iter()
                .map(|n| SubvolConfig {
                    name: (*n).into(),
                    snapshot_name: None,
                    ..Default::default()
                })
                .collect(),
            device: "/dev/fake".into(),
            snapshot_dir: ".btrbk-snapshots".into(),
            target_subdirs: vec![],
            target_labels: vec![],
            static_subvolumes: Vec::new(),
        }
    }

    /// One source on `/.btrfs-hdd` holding `@a` and `@b`.
    fn test_config() -> Config {
        let mut cfg = Config::default();
        cfg.sources
            .push(source("hdd", "/.btrfs-hdd", &["@a", "@b"]));
        cfg
    }

    fn listing(volume: &str, subvolumes: Result<Vec<String>, String>) -> VolumeListing {
        VolumeListing {
            volume: volume.into(),
            subvolumes,
            uuids: std::collections::BTreeMap::new(),
            fs_uuid: None,
        }
    }

    #[test]
    fn group_sources_by_volume_merges_shared_volume() {
        let mut cfg = Config::default();
        cfg.sources
            .push(source("hdd-projects", "/.btrfs-hdd", &["Projects"]));
        cfg.sources.push(source(
            "hdd-media",
            "/.btrfs-hdd",
            &["media", "SteamLibrary"],
        ));
        cfg.sources
            .push(source("nvme", "/.btrfs-nvme", &["@", "@home"]));

        let groups = group_sources_by_volume(&cfg);
        assert_eq!(groups.len(), 2);
        let hdd = groups.iter().find(|g| g.volume == "/.btrfs-hdd").unwrap();
        assert_eq!(hdd.source_labels, vec!["hdd-projects", "hdd-media"]);
        assert_eq!(hdd.configured, vec!["Projects", "media", "SteamLibrary"]);
        let nvme = groups.iter().find(|g| g.volume == "/.btrfs-nvme").unwrap();
        assert_eq!(nvme.source_labels, vec!["nvme"]);
        assert_eq!(nvme.configured, vec!["@", "@home"]);
    }

    #[test]
    fn group_sources_by_volume_empty_config() {
        let cfg = Config::default();
        assert!(group_sources_by_volume(&cfg).is_empty());
    }

    #[test]
    fn a_retired_entry_is_neither_configured_nor_stale() {
        let mut cfg = test_config();
        cfg.sources[0].subvolumes[0].retired = Some("2026-10-01".into());
        let gone = cfg.sources[0].subvolumes[0].name.clone();
        let groups = group_sources_by_volume(&cfg);
        assert!(!groups[0].configured.contains(&gone));
        assert!(groups[0].configured.contains(&"@b".to_string()));

        // Through the same grouped list the drift check uses: the retired,
        // absent entry is not stale; a live, absent one still is.
        let on_disk = s(&["@other"]);
        assert_eq!(compute_stale(&on_disk, &groups[0].configured), s(&["@b"]));
    }

    // -- drift_from_listings ---------------------------------------------------

    #[test]
    fn drift_from_listings_reports_missing_and_stale() {
        let cfg = test_config();
        let listings = [listing(
            "/.btrfs-hdd",
            Ok(s(&["@a", "@new", ".snapshots/1/snapshot"])),
        )];
        let report = drift_from_listings(&cfg, &listings);
        assert_eq!(report.volumes_checked, 1);
        assert!(report.volumes_failed.is_empty());
        assert_eq!(
            report.missing,
            vec![MissingSubvolume {
                volume: "/.btrfs-hdd".into(),
                source_labels: vec!["hdd".into()],
                name: "@new".into(),
            }]
        );
        assert_eq!(
            report.stale,
            vec![StaleSubvolume {
                volume: "/.btrfs-hdd".into(),
                source_label: "hdd".into(),
                name: "@b".into(),
            }]
        );
    }

    #[test]
    fn drift_from_listings_uses_the_configured_excludes() {
        let mut cfg = test_config();
        cfg.subvolumes.exclude = s(&["@cache"]);
        cfg.doctor.exclude = s(&["scratch*"]);
        let listings = [listing(
            "/.btrfs-hdd",
            Ok(s(&["@a", "@b", "@tmp", "@var-tmp", "@cache/x", "scratch1"])),
        )];
        let report = drift_from_listings(&cfg, &listings);
        assert!(report.missing.is_empty(), "{:?}", report.missing);
    }

    #[test]
    fn drift_from_listings_failed_listing_computes_nothing_for_that_volume() {
        let cfg = test_config();
        let listings = [listing(
            "/.btrfs-hdd",
            Err("source 'hdd' names device 'x': bad".into()),
        )];
        let report = drift_from_listings(&cfg, &listings);
        assert_eq!(report.volumes_checked, 0);
        assert_eq!(
            report.volumes_failed,
            vec![(
                "/.btrfs-hdd".to_string(),
                "source 'hdd' names device 'x': bad".to_string()
            )]
        );
        // Unlisted must not read as "everything configured is stale".
        assert!(report.missing.is_empty());
        assert!(report.stale.is_empty());
        assert!(report.not_clean());
        assert!(!report.ran());
    }

    #[test]
    fn drift_from_listings_a_volume_with_no_listing_is_failed() {
        let cfg = test_config();
        let report = drift_from_listings(&cfg, &[]);
        assert_eq!(
            report.volumes_failed,
            vec![(
                "/.btrfs-hdd".to_string(),
                "volume was not listed".to_string()
            )]
        );
        assert!(report.stale.is_empty());
        assert_eq!(report.volumes_checked, 0);
    }

    #[test]
    fn drift_from_listings_one_failed_volume_does_not_hide_another() {
        let mut cfg = test_config();
        cfg.sources.push(source("nvme", "/.btrfs-nvme", &["@"]));
        let listings = [
            listing("/.btrfs-hdd", Err("not mounted".into())),
            listing("/.btrfs-nvme", Ok(s(&["@", "@extra"]))),
        ];
        let report = drift_from_listings(&cfg, &listings);
        assert_eq!(report.volumes_checked, 1);
        assert_eq!(report.volumes_failed.len(), 1);
        assert_eq!(report.missing.len(), 1);
        assert_eq!(report.missing[0].name, "@extra");
    }

    #[test]
    fn a_retired_entry_whose_subvolume_is_back_is_missing_until_sync_revives_it() {
        let mut cfg = test_config();
        cfg.sources[0].subvolumes[0].retired = Some("2026-10-01".into());
        // "@a" is present again; only a retired entry names it.
        let listings = [listing("/.btrfs-hdd", Ok(s(&["@a", "@b"])))];
        let report = drift_from_listings(&cfg, &listings);
        assert_eq!(
            report
                .missing
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            vec!["@a"]
        );
        assert!(report.stale.is_empty());
    }

    #[test]
    fn a_retired_absent_entry_is_not_stale_but_a_live_absent_one_is() {
        let mut cfg = test_config();
        cfg.sources[0].subvolumes[0].retired = Some("2026-10-01".into());
        // Neither "@a" (retired) nor "@b" (live) is on disk.
        let listings = [listing("/.btrfs-hdd", Ok(s(&["@other"])))];
        let report = drift_from_listings(&cfg, &listings);
        let stale: Vec<&str> = report.stale.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(stale, vec!["@b"]);
    }

    // -- DriftReport ----------------------------------------------------------

    #[test]
    fn drift_report_ran_and_has_drift() {
        let mut report = DriftReport::default();
        assert!(!report.ran());
        assert!(!report.has_drift());

        report.volumes_checked = 1;
        assert!(report.ran());
        assert!(!report.has_drift());

        report.missing.push(MissingSubvolume {
            volume: "/.btrfs-hdd".into(),
            source_labels: vec!["hdd-projects".into()],
            name: "new-project".into(),
        });
        assert!(report.has_drift());
    }

    #[test]
    fn drift_report_not_ran_when_zero_volumes_checked() {
        let mut report = DriftReport::default();
        report
            .volumes_failed
            .push(("/.btrfs-hdd".into(), "not mounted".into()));
        assert!(!report.ran());
    }

    // -- format_report ---------------------------------------------------------

    #[test]
    fn format_report_clean_has_no_failure_word() {
        let report = DriftReport {
            volumes_checked: 2,
            ..Default::default()
        };
        let text = format_report(&report);
        assert!(text.contains("NO DRIFT — CLEAN"));
        assert!(!text.contains("FAILURE"));
        assert!(!text.contains("NOT BACKED UP"));
    }

    #[test]
    fn format_report_names_missing_as_a_sync_failure_and_suggests_no_hand_edit() {
        let report = DriftReport {
            volumes_checked: 1,
            volumes_failed: Vec::new(),
            missing: vec![MissingSubvolume {
                volume: "/.btrfs-hdd".into(),
                source_labels: vec!["hdd-media".into()],
                name: "media/video".into(),
            }],
            stale: Vec::new(),
            left_mounted: Vec::new(),
            ..Default::default()
        };
        let text = format_report(&report);
        assert!(
            text.contains("  Status: DRIFT DETECTED — FAILURE\n"),
            "{text}"
        );
        assert!(
            text.contains("NOT BACKED UP — the backup run should have adopted these\n"),
            "{text}"
        );
        assert!(
            text.contains("  media/video  (volume /.btrfs-hdd, source(s): hdd-media)\n"),
            "{text}"
        );
        assert!(
            text.contains("sudo btrdasd subvol sync --dry-run"),
            "{text}"
        );
        assert!(!text.contains("SUGGESTED config.toml ADDITIONS"), "{text}");
        assert!(!text.contains("REBUILDABLE"), "{text}");
        assert!(!text.contains("[[source.subvolumes]]"), "{text}");
    }

    #[test]
    fn format_report_lists_every_source_label_of_a_shared_volume() {
        let report = DriftReport {
            volumes_checked: 1,
            missing: vec![MissingSubvolume {
                volume: "/.btrfs-hdd".into(),
                source_labels: vec!["hdd-projects".into(), "hdd-media".into()],
                name: "Projects/new-project".into(),
            }],
            ..Default::default()
        };
        let text = format_report(&report);
        assert!(text.contains("hdd-projects, hdd-media"), "{text}");
    }

    /// bd 3gzs.12: the could-not-run mail sets its reason apart, status word
    /// first, and closes with one RESULT row; the header and its `Status:`
    /// line (where the mailer reads FAILURE) are the report's own.
    #[test]
    fn the_could_not_run_body_sets_the_reason_apart_and_closes_with_a_result_row() {
        let sep = "═".repeat(63);
        let thin = "─".repeat(63);
        let text = format_could_not_run("cannot read /etc/das-backup/config.toml");
        assert_eq!(
            text,
            format!(
                "{sep}\n  DAS Subvolume Drift Report\n  Status: COULD NOT RUN — FAILURE\n{sep}\n\
                 ── NEEDS ATTENTION ──\n  FAILED  The drift check could not run: cannot read /etc/das-backup/config.toml\n\n\
                 RESULT\n{thin}\n  Drift check           FAIL   could not run\n\n{sep}\n"
            )
        );
    }

    #[test]
    fn format_report_could_not_run_contains_failure_word() {
        let mut report = DriftReport::default();
        report
            .volumes_failed
            .push(("/.btrfs-hdd".into(), "not mounted".into()));
        let text = format_report(&report);
        assert!(text.contains("COULD NOT RUN — FAILURE"));
        assert!(text.contains("VOLUMES NOT CHECKED"));
        assert!(!report.ran());
    }

    #[test]
    fn format_report_lists_stale_entries() {
        let mut report = DriftReport {
            volumes_checked: 1,
            ..Default::default()
        };
        report.stale.push(StaleSubvolume {
            volume: "/.btrfs-hdd".into(),
            source_label: "hdd-projects".into(),
            name: "Projects/deleted-project".into(),
        });
        let text = format_report(&report);
        assert!(
            text.contains("STALE CONFIG ENTRIES (configured, not retired, not found on disk)"),
            "{text}"
        );
        assert!(text.contains("Projects/deleted-project"));
        assert!(text.contains("hdd-projects"));
    }

    // -- the delivery check (bd DAS-Backup-Manager-sp78.7) ------------------------

    use crate::config::{Retention, Target, TargetRole};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::io::ErrorKind;

    fn target(label: &str, role: TargetRole) -> Target {
        Target {
            label: label.into(),
            serial: "SERIAL01".into(),
            serials: vec!["SERIAL01".into()],
            mount_uuid: None,
            mount: format!("/mnt/{label}"),
            role,
            retention: Retention {
                daily: 7,
                ..Default::default()
            },
            display_name: String::new(),
            esp_partuuid: None,
        }
    }

    /// `ssd` (to `target_labels`, subdirectory `nvme`): `@srv` (snapshots
    /// `srv`) and `@data` (`data`); targets `big` and `small`.
    fn delivery_config(target_labels: &[&str]) -> Config {
        let mut ssd = source("ssd", "/ssd", &["@srv", "@data"]);
        ssd.target_subdirs = vec!["nvme".into()];
        ssd.target_labels = target_labels.iter().map(|l| l.to_string()).collect();
        Config {
            sources: vec![ssd],
            targets: vec![
                target("big", TargetRole::Primary),
                target("small", TargetRole::Mirror),
            ],
            ..Config::default()
        }
    }

    const TODAY: (i64, i64, i64) = (2026, 11, 10);

    fn today() -> i64 {
        civil_days(TODAY.0, TODAY.1, TODAY.2).unwrap()
    }

    /// What `list_dir` answers by directory: names, or the error kind.
    type Dirs = BTreeMap<&'static str, Result<Vec<&'static str>, ErrorKind>>;

    /// Run the check; also returns the directories read and targets verified.
    fn check_with(
        cfg: &Config,
        dirs: &Dirs,
        unverified: &[&str],
    ) -> (DeliveryCheck, Vec<String>, Vec<String>) {
        let read = RefCell::new(Vec::new());
        let verified = RefCell::new(Vec::new());
        let out = delivery_check(
            cfg,
            today(),
            &|_: &Target| true,
            &|t: &Target| {
                verified.borrow_mut().push(t.label.clone());
                if unverified.contains(&t.label.as_str()) {
                    Err(format!("{} is not mounted", t.mount))
                } else {
                    Ok(())
                }
            },
            &|p: &Path| {
                read.borrow_mut().push(p.display().to_string());
                match dirs.get(p.to_str().unwrap()) {
                    Some(Ok(names)) => Ok(names.iter().map(|n| n.to_string()).collect()),
                    Some(Err(kind)) => Err(std::io::Error::new(*kind, "scripted")),
                    None => panic!("unscripted directory {}", p.display()),
                }
            },
        );
        (out, read.into_inner(), verified.into_inner())
    }

    fn both_fresh() -> Dirs {
        let names = vec!["srv.20261110", "data.20261109"];
        [
            ("/mnt/big/nvme", Ok(names.clone())),
            ("/mnt/small/nvme", Ok(names)),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn civil_days_counts_days_since_the_epoch_and_refuses_a_date_that_is_not_one() {
        assert_eq!(civil_days(1970, 1, 1), Some(0));
        assert_eq!(civil_days(1969, 12, 31), Some(-1));
        assert_eq!(civil_days(2026, 11, 10), Some(20767));
        assert_eq!(civil_days(2000, 3, 1), Some(11017));
        assert_eq!(civil_days(2024, 2, 29), Some(19782));
        assert_eq!(civil_days(2026, 2, 29), None, "2026 is no leap year");
        assert_eq!(civil_days(1900, 2, 29), None, "1900 is no leap year");
        assert_eq!(civil_days(2026, 4, 31), None);
        assert_eq!(civil_days(2026, 13, 1), None);
        assert_eq!(civil_days(2026, 0, 1), None);
        assert_eq!(civil_days(2026, 1, 0), None);
    }

    #[test]
    fn when_no_target_mounts_every_attached_target_a_pair_goes_to_fails_once() {
        let attached = |_: &Target| true;
        let (failed, absent) = unmounted_targets(&delivery_config(&[]), "no drive", &attached);
        assert!(absent.is_empty());
        assert_eq!(
            failed,
            vec![
                (
                    "big".to_string(),
                    "no target could be mounted: no drive".to_string()
                ),
                (
                    "small".to_string(),
                    "no target could be mounted: no drive".to_string()
                ),
            ]
        );
        let (narrowed, _) = unmounted_targets(&delivery_config(&["small"]), "no drive", &attached);
        assert_eq!(narrowed.len(), 1, "{narrowed:?}");
        assert_eq!(narrowed[0].0, "small");
        let (none, none_absent) = unmounted_targets(&Config::default(), "x", &attached);
        assert!(none.is_empty() && none_absent.is_empty());
    }

    #[test]
    fn a_struct_tms_date_is_read_with_its_1900_and_0_based_month_offsets() {
        assert_eq!(days_from_tm(126, 10, 10), today());
        assert_eq!(days_from_tm(70, 0, 1), 0);
        assert_eq!(days_from_tm(124, 1, 29), 19_782);
    }

    #[test]
    fn a_target_holding_a_fresh_snapshot_of_every_pair_is_clean() {
        let (out, read, verified) = check_with(&delivery_config(&[]), &both_fresh(), &[]);
        assert_eq!(
            out,
            DeliveryCheck {
                targets_checked: 2,
                ..Default::default()
            }
        );
        assert_eq!(read, ["/mnt/big/nvme", "/mnt/small/nvme"]);
        assert_eq!(verified, ["big", "small"]);
    }

    #[test]
    fn a_pair_newer_than_the_limit_is_fresh_and_one_day_older_is_not() {
        // The limit is 3 days: 2026-11-07 is 3 days old, 2026-11-06 is 4.
        let mut dirs = both_fresh();
        dirs.insert("/mnt/big/nvme", Ok(vec!["srv.20261107", "data.20261106"]));
        let (out, ..) = check_with(&delivery_config(&["big"]), &dirs, &[]);
        assert_eq!(
            out.undelivered,
            vec![UndeliveredPair {
                target: "big".into(),
                source_label: "ssd".into(),
                subvolume: "@data".into(),
                snapshot_name: "data".into(),
                newest: Some("2026-11-06".into()),
                age_days: Some(4),
                limit_days: 3,
            }]
        );
        assert_eq!(out.targets_checked, 1);
    }

    #[test]
    fn the_limit_is_the_configured_one() {
        let mut cfg = delivery_config(&["big"]);
        cfg.doctor.max_snapshot_age_days = 10;
        let mut dirs = both_fresh();
        dirs.insert("/mnt/big/nvme", Ok(vec!["srv.20261101", "data.20261030"]));
        let (out, ..) = check_with(&cfg, &dirs, &[]);
        assert_eq!(out.undelivered.len(), 1, "{out:?}");
        assert_eq!(
            (
                out.undelivered[0].subvolume.as_str(),
                out.undelivered[0].limit_days
            ),
            ("@data", 10)
        );
    }

    #[test]
    fn a_pair_with_no_snapshot_at_all_is_undelivered_without_a_date() {
        let mut dirs = both_fresh();
        dirs.insert("/mnt/small/nvme", Ok(vec!["srv.20261110"]));
        let (out, ..) = check_with(&delivery_config(&[]), &dirs, &[]);
        assert_eq!(out.undelivered.len(), 1, "{out:?}");
        let u = &out.undelivered[0];
        assert_eq!(
            (
                u.target.as_str(),
                u.subvolume.as_str(),
                &u.newest,
                &u.age_days
            ),
            ("small", "@data", &None, &None)
        );
    }

    /// Only `<snapshot name>.<timestamp>` is a snapshot of the pair; the
    /// newest of several counts.
    #[test]
    fn only_a_name_dot_timestamp_entry_counts_and_the_newest_wins() {
        let mut dirs = both_fresh();
        dirs.insert(
            "/mnt/big/nvme",
            Ok(vec![
                "srv.20261001",
                "srv.20261109_2",
                "srv.20261108T0300",
                "srv.latest",
                "srv.20261345",
                "srv-old.20261110",
                "srv.bak.20261110",
                "mysrv.20261110",
                "srv",
                "data.20261110T031500+0200",
            ]),
        );
        let (out, ..) = check_with(&delivery_config(&["big"]), &dirs, &[]);
        assert_eq!(out.undelivered, Vec::new(), "{out:?}");
        // With the one that counts gone, `srv` is the 2026-10-01 one: stale.
        dirs.insert(
            "/mnt/big/nvme",
            Ok(vec![
                "srv.20261001",
                "srv.latest",
                "srv.20261345",
                "srv-old.20261110",
                "srv.bak.20261110",
                "mysrv.20261110",
                "srv",
                "data.20261110",
            ]),
        );
        let (out, ..) = check_with(&delivery_config(&["big"]), &dirs, &[]);
        assert_eq!(out.undelivered.len(), 1, "{out:?}");
        assert_eq!(out.undelivered[0].newest.as_deref(), Some("2026-10-01"));
        assert_eq!(out.undelivered[0].age_days, Some(40));
    }

    #[test]
    fn a_snapshot_dated_after_today_is_not_stale() {
        let mut dirs = both_fresh();
        dirs.insert("/mnt/big/nvme", Ok(vec!["srv.20261112", "data.20261110"]));
        let (out, ..) = check_with(&delivery_config(&["big"]), &dirs, &[]);
        assert_eq!(out.undelivered, Vec::new());
    }

    /// A target that is verified and has no directory for the source has
    /// been sent nothing: every pair is undelivered. It is not an unreadable
    /// target.
    #[test]
    fn a_missing_directory_on_a_verified_target_is_every_pair_undelivered() {
        let mut dirs = both_fresh();
        dirs.insert("/mnt/small/nvme", Err(ErrorKind::NotFound));
        let (out, ..) = check_with(&delivery_config(&[]), &dirs, &[]);
        assert_eq!(out.targets_checked, 2);
        assert!(out.targets_failed.is_empty(), "{out:?}");
        let names: Vec<_> = out
            .undelivered
            .iter()
            .map(|u| (u.target.as_str(), u.subvolume.as_str()))
            .collect();
        assert_eq!(names, [("small", "@srv"), ("small", "@data")]);
    }

    /// "Could not read" never reads as "fresh": no pair of that target is
    /// reported or counted, the target is a failure, and another target is
    /// still checked.
    #[test]
    fn a_target_that_cannot_be_listed_is_a_failure_and_never_fresh() {
        let mut dirs = both_fresh();
        dirs.insert("/mnt/big/nvme", Err(ErrorKind::PermissionDenied));
        let (out, ..) = check_with(&delivery_config(&[]), &dirs, &[]);
        assert_eq!(out.targets_checked, 1, "{out:?}");
        assert_eq!(out.targets_failed.len(), 1, "{out:?}");
        let (label, why) = &out.targets_failed[0];
        assert_eq!(label, "big");
        assert!(
            why.contains("/mnt/big/nvme") && why.contains("scripted"),
            "{why}"
        );
        assert!(out.undelivered.is_empty(), "{out:?}");
    }

    /// A drive that is not attached (an unplugged recovery drive, the
    /// enclosure off) is not checked and is never fresh, but it is not a
    /// failure: an absent target is a valid state, and exit 3 every week
    /// would leave das-backup-doctor.service failed for a supervisor to
    /// restart into the same absence (backup.md, Supervisor Interaction).
    #[test]
    fn a_target_that_is_not_attached_is_not_checked_and_not_a_failure() {
        let read = RefCell::new(Vec::new());
        let verified = RefCell::new(Vec::new());
        let dirs = both_fresh();
        let out = delivery_check(
            &delivery_config(&[]),
            today(),
            &|t: &Target| t.label != "small",
            &|t: &Target| {
                verified.borrow_mut().push(t.label.clone());
                Ok(())
            },
            &|p: &Path| {
                read.borrow_mut().push(p.display().to_string());
                match dirs.get(p.to_str().unwrap()) {
                    Some(Ok(names)) => Ok(names.iter().map(|n| n.to_string()).collect()),
                    Some(Err(kind)) => Err(std::io::Error::new(*kind, "scripted")),
                    None => panic!("unscripted directory {}", p.display()),
                }
            },
        );
        assert_eq!(out.targets_absent, ["small"]);
        assert!(out.targets_failed.is_empty(), "{out:?}");
        assert_eq!(out.targets_checked, 1);
        assert_eq!(
            *verified.borrow(),
            ["big"],
            "an absent drive is never verified"
        );
        assert_eq!(*read.borrow(), ["/mnt/big/nvme"], "nor read");
        assert!(out.undelivered.is_empty(), "{out:?}");
        let report = DriftReport {
            targets_absent: out.targets_absent.clone(),
            ..DriftReport::default()
        };
        assert!(!report.could_not_examine(), "absent is not exit 3");
        let text = format_report(&report);
        assert!(
            text.contains("TARGETS NOT ATTACHED (not checked)") && text.contains("small"),
            "{text}"
        );
    }

    /// No target could be mounted at all: each one whose drive is not
    /// attached is absent; one whose drive is attached failed to mount.
    #[test]
    fn with_nothing_mounted_an_attached_target_failed_and_the_rest_are_absent() {
        let (failed, absent) = unmounted_targets(&delivery_config(&[]), "boom", &|t: &Target| {
            t.label == "big"
        });
        assert_eq!(
            failed,
            vec![(
                "big".to_string(),
                "no target could be mounted: boom".to_string()
            )]
        );
        assert_eq!(absent, ["small"]);
    }

    #[test]
    fn a_target_that_is_not_the_verified_drive_is_never_read() {
        let (out, read, verified) = check_with(&delivery_config(&[]), &both_fresh(), &["small"]);
        assert_eq!(out.targets_checked, 1);
        assert_eq!(
            out.targets_failed,
            vec![("small".to_string(), "/mnt/small is not mounted".to_string())]
        );
        assert_eq!(verified, ["big", "small"]);
        assert_eq!(
            read,
            ["/mnt/big/nvme"],
            "a bare mount point is never listed"
        );
        assert!(out.undelivered.is_empty());
    }

    #[test]
    fn a_target_no_declared_pair_goes_to_is_not_verified_or_read() {
        let (out, read, verified) = check_with(&delivery_config(&["big"]), &both_fresh(), &[]);
        assert_eq!(
            (out.targets_checked, verified, read),
            (
                1,
                vec!["big".to_string()],
                vec!["/mnt/big/nvme".to_string()]
            )
        );
    }

    #[test]
    fn retired_and_after_index_entries_are_not_declared_so_not_required() {
        let mut cfg = delivery_config(&["big"]);
        cfg.sources[0].subvolumes[1].retired = Some("2026-10-01".into());
        cfg.sources[0].subvolumes.push(SubvolConfig {
            name: "@state".into(),
            after_index: true,
            ..Default::default()
        });
        let mut dirs = both_fresh();
        dirs.insert("/mnt/big/nvme", Ok(vec!["srv.20261110"]));
        let (out, ..) = check_with(&cfg, &dirs, &[]);
        assert_eq!(out.undelivered, Vec::new());
        assert_eq!(out.targets_checked, 1);
    }

    #[test]
    fn two_sources_sending_to_one_target_read_each_directory_once() {
        let mut cfg = delivery_config(&["big"]);
        let mut hdd = source("hdd", "/hdd", &["media"]);
        hdd.target_subdirs = vec!["hdd".into()];
        hdd.target_labels = vec!["big".into()];
        cfg.sources.push(hdd);
        let mut dirs = both_fresh();
        dirs.insert("/mnt/big/hdd", Ok(vec!["media.20261110"]));
        let (out, read, verified) = check_with(&cfg, &dirs, &[]);
        assert_eq!(out.targets_checked, 1);
        assert_eq!(verified, ["big"], "a target is verified once");
        assert_eq!(read, ["/mnt/big/nvme", "/mnt/big/hdd"]);
        assert_eq!(out.undelivered, Vec::new());
    }

    // -- the report ------------------------------------------------------------

    fn undelivered_pair(newest: Option<(&str, i64)>) -> UndeliveredPair {
        UndeliveredPair {
            target: "big".into(),
            source_label: "ssd".into(),
            subvolume: "@data".into(),
            snapshot_name: "data".into(),
            newest: newest.map(|(d, _)| d.into()),
            age_days: newest.map(|(_, a)| a),
            limit_days: 3,
        }
    }

    #[test]
    fn an_undelivered_pair_is_drift_and_an_unread_target_is_a_fault_that_is_not_drift() {
        let drift = DriftReport {
            volumes_checked: 1,
            undelivered: vec![undelivered_pair(None)],
            ..Default::default()
        };
        assert!(drift.has_drift() && drift.not_clean());
        assert!(!drift.could_not_examine());
        let fault = DriftReport {
            volumes_checked: 1,
            targets_failed: vec![("big".into(), "not mounted".into())],
            ..Default::default()
        };
        assert!(!fault.has_drift());
        assert!(fault.not_clean() && fault.could_not_examine());
        let clean = DriftReport {
            volumes_checked: 1,
            targets_checked: 2,
            ..Default::default()
        };
        assert!(!clean.not_clean() && !clean.could_not_examine());
    }

    #[test]
    fn the_report_names_each_undelivered_pair_and_each_target_not_read() {
        let report = DriftReport {
            volumes_checked: 1,
            targets_checked: 1,
            targets_failed: vec![("small".into(), "/mnt/small is not mounted".into())],
            undelivered: vec![
                undelivered_pair(Some(("2026-11-06", 4))),
                UndeliveredPair {
                    subvolume: "@x".into(),
                    ..undelivered_pair(None)
                },
            ],
            ..Default::default()
        };
        let text = format_report(&report);
        assert!(
            text.contains("  Status: DRIFT DETECTED — FAILURE\n"),
            "{text}"
        );
        for line in [
            "  Targets               FAIL   1 checked, 1 not checked\n",
            "  Undelivered pairs     DRIFT  2 found\n",
            "UNDELIVERED — a target holds no snapshot of a declared pair newer than its limit\n",
            "  @data  (source: ssd, target: big): newest snapshot 2026-11-06, 4 days old (limit 3)\n",
            "  @x  (source: ssd, target: big): no snapshot at all (limit 3 days)\n",
            "TARGETS NOT CHECKED\n",
            "  small: /mnt/small is not mounted\n",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
        // The deciding lines stand apart, status word first, ahead of the
        // detail sections; the same checks close the report as its RESULT.
        let attention = text.find("── NEEDS ATTENTION ──\n").expect("block");
        assert!(attention < text.find("UNDELIVERED —").unwrap(), "{text}");
        assert!(
            text.contains(
                "  FAIL    Targets: 1 checked, 1 not checked  (see TARGETS NOT CHECKED below)\n  DRIFT   Undelivered pairs: 2 found  (see UNDELIVERED below)\n"
            ),
            "{text}"
        );
        assert!(text.find("RESULT\n").unwrap() > text.find("TARGETS NOT CHECKED\n").unwrap());
        assert!(
            text.contains("  Volumes               OK     1 checked, 0 not checked\n"),
            "{text}"
        );
        let clean = format_report(&DriftReport {
            volumes_checked: 1,
            targets_checked: 2,
            ..Default::default()
        });
        assert!(!clean.contains("NEEDS ATTENTION"), "{clean}");
        assert!(
            clean.contains("  Targets               OK     2 checked, 0 not checked\n"),
            "{clean}"
        );
        assert!(clean.contains("NO DRIFT — CLEAN"), "{clean}");
        assert!(!clean.contains("UNDELIVERED") && !clean.contains("TARGETS NOT CHECKED"));
    }

    // -- lock plumbing (no root/btrfs needed — just file locking on tmpfiles) --

    #[test]
    fn try_acquire_locks_at_acquires_when_free() {
        let dir = tempfile::tempdir().unwrap();
        let singleton = dir.path().join("doctor.lock");
        let maintenance = dir.path().join("maintenance.lock");
        let result = try_acquire_locks_at(&singleton, &maintenance).unwrap();
        assert!(matches!(result, LockAttempt::Acquired(_)));
        assert_eq!(
            std::fs::read_to_string(&maintenance).unwrap(),
            format!("btrdasd doctor pid {}\n", std::process::id()),
            "the drift check is recorded as the maintenance lock's holder"
        );
    }

    #[test]
    fn try_acquire_locks_at_reports_singleton_busy() {
        let dir = tempfile::tempdir().unwrap();
        let singleton = dir.path().join("doctor.lock");
        let maintenance = dir.path().join("maintenance.lock");
        let held = scrub::FileLock::try_acquire(&singleton).unwrap().unwrap();
        let result = try_acquire_locks_at(&singleton, &maintenance).unwrap();
        assert!(matches!(result, LockAttempt::SingletonBusy));
        drop(held);
    }

    #[test]
    fn try_acquire_locks_at_reports_maintenance_busy() {
        let dir = tempfile::tempdir().unwrap();
        let singleton = dir.path().join("doctor.lock");
        let maintenance = dir.path().join("maintenance.lock");
        let held = MaintenanceHeld::try_acquire_at(&maintenance, "btrdasd restore browse")
            .unwrap()
            .unwrap();
        let result = try_acquire_locks_at(&singleton, &maintenance).unwrap();
        let LockAttempt::MaintenanceBusy { holder } = result else {
            panic!("the maintenance lock is held");
        };
        assert_eq!(
            holder,
            format!("btrdasd restore browse pid {}", std::process::id()),
            "the holder is named, never guessed"
        );
        drop(held);
    }

    #[test]
    fn a_volume_left_mounted_makes_the_check_not_clean_and_is_reported() {
        let clean = DriftReport {
            volumes_checked: 2,
            ..Default::default()
        };
        assert!(!clean.not_clean());
        assert!(!format_report(&clean).contains("LEFT MOUNTED"));

        let report = DriftReport {
            volumes_checked: 2,
            left_mounted: vec!["/.btrfs-nvme".into()],
            ..Default::default()
        };
        assert!(report.not_clean());
        let text = format_report(&report);
        assert!(text.contains("Status: DRIFT DETECTED — FAILURE"), "{text}");
        assert!(
            text.contains("LEFT MOUNTED — the check mounted these and could not unmount them"),
            "{text}"
        );
        assert!(text.contains("\n  /.btrfs-nvme\n"), "{text}");
    }

    // -- the volume's top level (bd DAS-Backup-Manager-xtnq) ------------------

    #[test]
    fn an_unconfigured_top_level_is_missing_and_says_what_it_is() {
        use crate::adopt::TOP_LEVEL;
        let cfg = test_config();
        let listings = [listing("/.btrfs-hdd", Ok(s(&[TOP_LEVEL, "@a", "@b"])))];
        let report = drift_from_listings(&cfg, &listings);
        assert_eq!(
            report.missing,
            vec![MissingSubvolume {
                volume: "/.btrfs-hdd".into(),
                source_labels: vec!["hdd".into()],
                name: TOP_LEVEL.into(),
            }]
        );
        assert!(report.not_clean());
        let text = format_report(&report);
        assert!(
            text.contains("  . (top level)  (volume /.btrfs-hdd, source(s): hdd)\n"),
            "{text}"
        );
    }

    #[test]
    fn a_configured_or_deliberately_excluded_top_level_is_clean() {
        use crate::adopt::{TOP_LEVEL, TOP_LEVEL_EXCLUDE};
        let listings = [listing("/.btrfs-hdd", Ok(s(&[TOP_LEVEL, "@a", "@b"])))];
        let mut cfg = test_config();
        cfg.subvolumes.exclude = s(&[TOP_LEVEL_EXCLUDE]);
        assert!(!drift_from_listings(&cfg, &listings).not_clean());

        // A wildcard does not exclude it.
        cfg.subvolumes.exclude = s(&["*"]);
        let report = drift_from_listings(&cfg, &listings);
        assert_eq!(report.missing.len(), 1, "{:?}", report.missing);

        let mut cfg = test_config();
        cfg.sources[0].subvolumes.push(SubvolConfig {
            name: TOP_LEVEL.into(),
            snapshot_name: Some("btrfs-hdd-toplevel".into()),
            ..Default::default()
        });
        assert!(!drift_from_listings(&cfg, &listings).not_clean());
        // Configured, and a listing that lacks it (one list_volume never
        // produces): the top level exists while its volume does, so it is
        // never reported stale.
        let without = [listing("/.btrfs-hdd", Ok(s(&["@a", "@b"])))];
        let report = drift_from_listings(&cfg, &without);
        assert!(report.stale.is_empty(), "{:?}", report.stale);
    }

    /// Review of bc2c8a4: a top-level entry in a source that reaches a mirror
    /// is not backed up — the renderer refuses it — so it is missing.
    #[test]
    fn a_top_level_in_a_mirror_reaching_source_is_missing() {
        use crate::adopt::TOP_LEVEL;
        use crate::config::{Target, TargetRole};
        let listings = [listing("/.btrfs-hdd", Ok(s(&[TOP_LEVEL, "@a", "@b"])))];
        let mut cfg = test_config();
        cfg.sources[0].subvolumes.push(SubvolConfig {
            name: TOP_LEVEL.into(),
            snapshot_name: Some("btrfs-hdd-toplevel".into()),
            ..Default::default()
        });
        let target = |label: &str, role| Target {
            label: label.into(),
            serial: "S".into(),
            serials: vec!["S".into()],
            mount_uuid: None,
            mount: format!("/mnt/{label}"),
            role,
            retention: Default::default(),
            display_name: String::new(),
            esp_partuuid: None,
        };
        cfg.targets = vec![target("big", TargetRole::Primary)];
        assert!(!drift_from_listings(&cfg, &listings).not_clean());
        cfg.targets.push(target("small", TargetRole::Mirror));
        let report = drift_from_listings(&cfg, &listings);
        assert_eq!(
            report
                .missing
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            [TOP_LEVEL]
        );
        // Scoped to the primary by name: backed up, clean again.
        cfg.sources[0].target_labels = vec!["big".into()];
        assert!(!drift_from_listings(&cfg, &listings).not_clean());
    }
}

// ---------------------------------------------------------------------------
// Tests: the recovery OS item (bd DAS-Backup-Manager-xd3)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod recovery_os_item_tests {
    use crate::caldate::{date_of, day_number};
    use crate::config::{Config, Target, TargetRole};
    use crate::recovery_os::{
        DOCTOR_RECORD_MAX_AGE_DAYS, HostVersions, RecordFinding, RecordOutcome, RecoveryOs,
        StoredDrive, StoredState, judge_records,
    };
    use std::cell::Cell;
    use std::collections::BTreeMap;

    const TODAY: &str = "2026-11-10";

    fn now() -> i64 {
        day_number(TODAY).unwrap() * 86_400 + 4 * 3600
    }

    fn ago(days: i64) -> String {
        date_of(day_number(TODAY).unwrap() - days)
    }

    fn mirror(label: &str, role: TargetRole) -> Target {
        Target {
            label: label.into(),
            serial: "SERIAL01".into(),
            serials: vec!["SERIAL01".into()],
            mount_uuid: None,
            mount: format!("/mnt/{label}"),
            role,
            retention: Default::default(),
            display_name: String::new(),
            esp_partuuid: None,
        }
    }

    fn cfg(labels: &[(&str, TargetRole)]) -> Config {
        Config {
            targets: labels.iter().map(|(l, r)| mirror(l, r.clone())).collect(),
            ..Config::default()
        }
    }

    fn host() -> HostVersions {
        HostVersions {
            kernel: Some("7.2.8-1-cachyos".into()),
            btrfs_progs: Some("7.1-1".into()),
        }
    }

    /// A recovery OS as the nightly run reads it, upgraded `upgraded_days_ago`.
    fn os(upgraded_days_ago: Option<i64>) -> RecoveryOs {
        let applied = upgraded_days_ago.map(ago);
        RecoveryOs {
            installed: Some("2026-01-02".into()),
            last_full_upgrade_applied: applied.clone(),
            last_full_upgrade_attempted: applied.clone(),
            last_attempt_completed: applied.is_some(),
            log_read: true,
            modules_read: true,
            kernels: vec!["7.2.8-1-cachyos".into()],
            packages: BTreeMap::from([("btrfs-progs".to_string(), "7.1-1".to_string())]),
            packages_read: true,
            ..Default::default()
        }
    }

    fn drive(os: Option<RecoveryOs>, checked_days_ago: i64) -> StoredDrive {
        StoredDrive {
            checked_epoch: now() - checked_days_ago * 86_400,
            mount_uuid: None,
            error: os.is_none().then(|| "OS root unreadable".to_string()),
            os,
        }
    }

    fn state(drives: Vec<(&str, StoredDrive)>) -> Result<Option<StoredState>, String> {
        Ok(Some(StoredState {
            schema_version: 4,
            drives: drives
                .into_iter()
                .map(|(l, d)| (l.to_string(), d))
                .collect(),
        }))
    }

    fn judge(c: &Config, s: &Result<Option<StoredState>, String>) -> Vec<RecordFinding> {
        judge_records(c, s, &host, TODAY, now())
    }

    fn one(c: &Config, s: &Result<Option<StoredState>, String>) -> RecordOutcome {
        let mut f = judge(c, s);
        assert_eq!(f.len(), 1, "{f:?}");
        f.remove(0).outcome
    }

    fn stale_reasons(o: &RecordOutcome) -> Option<&[String]> {
        match o {
            RecordOutcome::Judged { assessment, .. } if assessment.stale => {
                Some(&assessment.reasons)
            }
            _ => None,
        }
    }

    fn why(o: &RecordOutcome) -> &str {
        match o {
            RecordOutcome::NotChecked { why } => why,
            other => panic!("expected not checked, got {other:?}"),
        }
    }

    const A: (&str, TargetRole) = ("recov-a", TargetRole::Mirror);

    #[test]
    fn a_recently_upgraded_recovery_os_is_judged_current() {
        let c = cfg(&[A]);
        let o = one(&c, &state(vec![("recov-a", drive(Some(os(Some(10))), 1))]));
        match o {
            RecordOutcome::Judged { assessment, .. } => {
                assert!(!assessment.stale, "{:?}", assessment.reasons);
                assert_eq!(assessment.age_days, Some(10));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_old_upgrade_is_stale() {
        let c = cfg(&[A]);
        let o = one(&c, &state(vec![("recov-a", drive(Some(os(Some(61))), 3))]));
        let reasons = stale_reasons(&o).expect("stale");
        assert!(reasons[0].contains("61 days ago"), "{reasons:?}");
    }

    #[test]
    fn a_never_upgraded_install_reads_installed_never_upgraded_since() {
        let c = cfg(&[A]);
        let o = one(&c, &state(vec![("recov-a", drive(Some(os(None)), 1))]));
        let reasons = stale_reasons(&o).expect("stale");
        assert!(
            reasons
                .iter()
                .any(|r| r.contains("never upgraded since install on 2026-01-02")),
            "{reasons:?}"
        );
    }

    #[test]
    fn a_kernel_series_behind_the_host_is_stale() {
        let c = cfg(&[A]);
        let mut behind = os(Some(5));
        behind.kernels = vec!["6.19.12-1-cachyos".into()];
        let o = one(&c, &state(vec![("recov-a", drive(Some(behind), 1))]));
        let reasons = stale_reasons(&o).expect("stale");
        assert!(
            reasons.iter().any(|r| r.contains("behind the host")),
            "{reasons:?}"
        );
    }

    #[test]
    fn an_unreadable_log_is_unknown_and_never_current() {
        let c = cfg(&[A]);
        let mut unknown = os(Some(5));
        unknown.log_read = false;
        unknown.last_full_upgrade_applied = None;
        unknown.installed = None;
        let o = one(&c, &state(vec![("recov-a", drive(Some(unknown), 1))]));
        let reasons = stale_reasons(&o).expect("unknown is stale, never current");
        assert!(reasons[0].contains("unknown"), "{reasons:?}");
        match o {
            RecordOutcome::Judged { assessment, .. } => assert_eq!(assessment.age_days, None),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn no_record_at_all_is_not_checked_and_says_why() {
        let c = cfg(&[A]);
        assert!(why(&one(&c, &Ok(None))).contains("no reading has been recorded yet"));
    }

    #[test]
    fn a_drive_missing_from_the_record_is_not_checked() {
        let c = cfg(&[A, ("recov-b", TargetRole::Mirror)]);
        let s = state(vec![("recov-a", drive(Some(os(Some(1))), 1))]);
        let f = judge(&c, &s);
        assert_eq!(f.len(), 2);
        assert!(matches!(f[0].outcome, RecordOutcome::Judged { .. }));
        assert_eq!(f[1].label, "recov-b");
        assert!(why(&f[1].outcome).contains("no reading has been recorded for this drive"));
    }

    #[test]
    fn an_unreadable_record_is_not_checked_and_carries_the_error() {
        let c = cfg(&[A]);
        let o = one(&c, &Err("/x/recovery-os.json: corrupt".into()));
        assert!(why(&o).contains("unreadable"), "{}", why(&o));
        assert!(why(&o).contains("corrupt"));
    }

    #[test]
    fn a_failed_last_reading_is_not_checked_not_current() {
        let c = cfg(&[A]);
        let o = one(&c, &state(vec![("recov-a", drive(None, 1))]));
        assert!(
            why(&o).contains("failed: OS root unreadable"),
            "{}",
            why(&o)
        );
    }

    #[test]
    fn a_reading_older_than_the_doctor_vouches_for_is_not_checked() {
        let c = cfg(&[A]);
        let edge = DOCTOR_RECORD_MAX_AGE_DAYS;
        let at = one(
            &c,
            &state(vec![("recov-a", drive(Some(os(Some(5))), edge))]),
        );
        assert!(matches!(at, RecordOutcome::Judged { .. }), "{at:?}");
        let over = one(
            &c,
            &state(vec![("recov-a", drive(Some(os(Some(5))), edge + 1))]),
        );
        assert!(why(&over).contains("15 days old"), "{}", why(&over));
    }

    #[test]
    fn a_reading_dated_after_now_is_not_checked() {
        let c = cfg(&[A]);
        let o = one(&c, &state(vec![("recov-a", drive(Some(os(Some(5))), -2))]));
        assert!(why(&o).contains("after now"), "{}", why(&o));
    }

    #[test]
    fn a_reading_of_another_filesystem_is_not_checked() {
        let mut c = cfg(&[A]);
        c.targets[0].mount_uuid = Some("uuid-configured".into());
        let mut d = drive(Some(os(Some(5))), 1);
        d.mount_uuid = Some("uuid-other".into());
        assert!(why(&one(&c, &state(vec![("recov-a", d.clone())]))).contains("another filesystem"));
        d.mount_uuid = Some("uuid-configured".into());
        assert!(matches!(
            one(&c, &state(vec![("recov-a", d)])),
            RecordOutcome::Judged { .. }
        ));
    }

    #[test]
    fn only_mirror_targets_have_an_item_and_none_means_no_item_and_no_probe() {
        let c = cfg(&[("big", TargetRole::Primary)]);
        let probed = Cell::new(0);
        let f = judge_records(
            &c,
            &state(vec![("big", drive(Some(os(Some(1))), 1))]),
            &|| {
                probed.set(probed.get() + 1);
                host()
            },
            TODAY,
            now(),
        );
        assert!(f.is_empty(), "{f:?}");
        assert_eq!(probed.get(), 0);
    }

    #[test]
    fn the_host_is_probed_once_for_two_drives_and_not_without_a_reading() {
        let c = cfg(&[A, ("recov-b", TargetRole::Mirror)]);
        let probed = Cell::new(0);
        let probe = || {
            probed.set(probed.get() + 1);
            host()
        };
        let s = state(vec![
            ("recov-a", drive(Some(os(Some(1))), 1)),
            ("recov-b", drive(Some(os(Some(1))), 1)),
        ]);
        judge_records(&c, &s, &probe, TODAY, now());
        assert_eq!(probed.get(), 1);
        probed.set(0);
        judge_records(&c, &Ok(None), &probe, TODAY, now());
        assert_eq!(probed.get(), 0);
    }
}

#[cfg(test)]
mod recovery_os_report_tests {
    use super::*;
    use crate::recovery_os::{Assessment, RecordFinding, RecordOutcome};

    fn judged(label: &str, stale_reason: Option<&str>) -> RecordFinding {
        RecordFinding {
            label: label.into(),
            outcome: RecordOutcome::Judged {
                checked: "2026-11-09 03:40 UTC".into(),
                assessment: Assessment {
                    age_days: Some(174),
                    stale: stale_reason.is_some(),
                    reasons: stale_reason.map(String::from).into_iter().collect(),
                    ..Default::default()
                },
            },
        }
    }

    fn not_checked(label: &str, why: &str) -> RecordFinding {
        RecordFinding {
            label: label.into(),
            outcome: RecordOutcome::NotChecked { why: why.into() },
        }
    }

    fn ran() -> DriftReport {
        DriftReport {
            volumes_checked: 1,
            ..Default::default()
        }
    }

    #[test]
    fn a_stale_recovery_os_is_drift_named_per_drive() {
        let mut r = ran();
        r.set_recovery_os(vec![
            judged(
                "recov-a",
                Some("never upgraded since install on 2026-04-12 (174 days)"),
            ),
            judged("recov-b", None),
        ]);
        assert!(r.has_drift() && r.not_clean() && !r.could_not_examine());
        assert_eq!(r.recovery_os_stale.len(), 1);
        assert_eq!(r.recovery_os_stale[0].drive, "recov-a");
        assert_eq!(r.recovery_os_stale[0].age_days, Some(174));
        assert_eq!(r.recovery_os_current, 1);
    }

    #[test]
    fn current_and_not_checked_recovery_oses_are_not_drift() {
        let mut r = ran();
        r.set_recovery_os(vec![
            judged("recov-a", None),
            not_checked("recov-b", "no reading has been recorded yet"),
        ]);
        assert!(!r.has_drift() && !r.not_clean());
        assert_eq!(r.recovery_os_not_checked.len(), 1);
        assert_eq!(
            r.recovery_os_current, 1,
            "not checked is never counted current"
        );
    }

    /// A reason carries a kernel directory's name as the drive has it (bd
    /// DAS-Backup-Manager-7jk).
    #[test]
    fn a_name_read_from_the_drive_makes_no_line_of_its_own() {
        const EVIL: &str = "x\nNO DRIFT\u{1b}[2J";
        let mut r = ran();
        r.set_recovery_os(vec![
            judged("recov-a", Some(EVIL)),
            not_checked("recov-b", EVIL),
        ]);
        let text = format_report(&r);
        assert!(
            !text.contains("\nNO DRIFT") && !text.contains('\u{1b}'),
            "{text:?}"
        );
        assert_eq!(text.matches("x?NO DRIFT?[2J").count(), 2, "{text}");
    }

    #[test]
    fn any_one_kind_of_recovery_os_item_is_an_item() {
        assert!(!ran().has_recovery_os_item());
        for finding in [
            judged("recov-a", None),
            judged("recov-a", Some("old")),
            not_checked("recov-a", "why"),
        ] {
            let mut r = ran();
            r.set_recovery_os(vec![finding]);
            assert!(r.has_recovery_os_item(), "{r:?}");
        }
    }

    #[test]
    fn no_mirror_target_means_no_recovery_os_text_at_all() {
        let mut r = ran();
        r.set_recovery_os(Vec::new());
        let text = format_report(&r);
        assert!(!text.to_lowercase().contains("recovery"), "{text}");
    }

    #[test]
    fn the_report_names_a_stale_drive_with_its_reasons_and_says_current_ones_were_judged() {
        let mut r = ran();
        r.set_recovery_os(vec![
            judged(
                "recov-a",
                Some("never upgraded since install on 2026-04-12 (174 days)"),
            ),
            judged("recov-b", None),
        ]);
        let text = format_report(&r);
        assert!(text.contains("DRIFT DETECTED — FAILURE"), "{text}");
        assert!(text.contains("STALE RECOVERY OSES"), "{text}");
        assert!(
            text.contains("recov-a") && text.contains("never upgraded since install on 2026-04-12"),
            "{text}"
        );
        assert!(text.contains("2026-11-09 03:40 UTC"), "{text}");
        assert!(
            text.contains("  Recovery OSes         DRIFT  1 stale\n"),
            "{text}"
        );
    }

    #[test]
    fn the_report_lists_a_not_checked_drive_with_why_and_stays_clean() {
        let mut r = ran();
        r.set_recovery_os(vec![not_checked(
            "recov-b",
            "no reading has been recorded yet",
        )]);
        let text = format_report(&r);
        assert!(text.contains("NO DRIFT — CLEAN"), "{text}");
        assert!(text.contains("RECOVERY OSES NOT CHECKED"), "{text}");
        assert!(
            text.contains("recov-b: no reading has been recorded yet"),
            "{text}"
        );
        assert!(!text.contains("STALE RECOVERY OSES"), "{text}");
    }

    // -- scrub tool probe (bd DAS-Backup-Manager-su1b.3) ---------------------

    /// `btrfs scrub start --help` as btrfs-progs v7.3 prints it.
    const HELP_V73: &str = "usage: btrfs scrub start [options] <path>|<device>\n\n\
Start a new scrub on the filesystem or a device (can be started only once)\n\n\
-B                        do not background \n\
-d                        stats per device (-B only) \n\
-r                        read only mode (no repairs done) \n\
--limit SIZE              set the throughput limit for each device (0 for unlimited), restored afterwards \n\
-q                        deprecated, alias for global -q option \n\n\
Priority (requires IO scheduler support, not supported by mq-deadline):\n\
-c CLASS                  set ioprio class (see ionice(1) manpage),  \n\
-n CDATA                  set ioprio classdata (see ionice(1) manpage) \n\n\
Global options:\n\
-q, --quiet               print only errors\n";

    /// The same help after a release dropped both options, with a prose line
    /// that still mentions them.
    const HELP_DROPPED: &str = "usage: btrfs scrub start [options] <path>|<device>\n\n\
-B                        do not background \n\
-r                        read only mode (no repairs done) \n\
The old -c CLASS and -n CDATA options were removed, use ionice\n";

    const START_HELP: &str = "btrfs scrub start --help";

    #[test]
    fn help_listing_both_ioprio_options_is_read_as_both() {
        assert_eq!(scrub_help_ioprio_options(HELP_V73), (true, true));
    }

    #[test]
    fn help_without_the_options_is_read_as_neither_even_when_prose_names_them() {
        assert_eq!(scrub_help_ioprio_options(HELP_DROPPED), (false, false));
    }

    #[test]
    fn help_dropping_only_one_option_is_read_as_that_one() {
        let only_c = HELP_V73.replace("-n CDATA", "--nothing CDATA");
        assert_eq!(scrub_help_ioprio_options(&only_c), (true, false));
    }

    #[test]
    fn current_help_is_no_finding() {
        let r = crate::fsutil::testing::Scripted::new(&[
            (START_HELP, 0, HELP_V73),
            ("btrfs --version", 0, "btrfs-progs v7.3\n-EXPERIMENTAL\n"),
        ]);
        assert_eq!(scrub_tool_check(&r), None);
    }

    #[test]
    fn help_without_the_options_is_a_finding_naming_the_version() {
        let r = crate::fsutil::testing::Scripted::new(&[
            (START_HELP, 0, HELP_DROPPED),
            ("btrfs --version", 0, "btrfs-progs v9.0\n-EXPERIMENTAL\n"),
        ]);
        let f = scrub_tool_check(&r).expect("a finding");
        assert_eq!(f.version, "btrfs-progs v9.0");
        assert!(
            f.detail.contains("-c") && f.detail.contains("-n"),
            "{}",
            f.detail
        );
        assert!(f.detail.contains("fail"), "{}", f.detail);
    }

    #[test]
    fn help_dropping_one_option_is_a_finding_naming_only_that_one() {
        for (gone, kept) in [("-c CLASS", "-n"), ("-n CDATA", "-c")] {
            let help = HELP_V73.replace(gone, "--nothing");
            let r = crate::fsutil::testing::Scripted::new(&[
                (START_HELP, 0, &help),
                ("btrfs --version", 0, "btrfs-progs v9.0\n"),
            ]);
            let f = scrub_tool_check(&r).unwrap_or_else(|| panic!("{gone} gone, {kept} kept"));
            let named = format!("no longer lists {};", &gone[..2]);
            assert!(f.detail.contains(&named), "{}", f.detail);
        }
    }

    #[test]
    fn what_a_failed_version_probe_printed_is_not_the_version() {
        let r = crate::fsutil::testing::Scripted::new(&[
            (START_HELP, 0, HELP_DROPPED),
            ("btrfs --version", 1, "btrfs-progs v9.0\n"),
        ]);
        assert_eq!(scrub_tool_check(&r).expect("a finding").version, "unknown");
    }

    #[test]
    fn a_failed_help_probe_is_a_finding_not_fine() {
        let r = crate::fsutil::testing::Scripted::new(&[(START_HELP, 1, "")]);
        let f = scrub_tool_check(&r).expect("a finding");
        assert_eq!(f.version, "unknown");
        assert!(f.detail.contains("could not"), "{}", f.detail);
    }

    #[test]
    fn a_probe_that_cannot_start_btrfs_is_a_finding() {
        struct Missing;
        impl crate::fsutil::CommandRunner for Missing {
            fn output(
                &self,
                _: &mut std::process::Command,
            ) -> std::io::Result<std::process::Output> {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            }
            fn stream(
                &self,
                _: &mut std::process::Command,
                _: &mut dyn FnMut(&str),
            ) -> std::io::Result<std::process::Output> {
                unreachable!()
            }
        }
        assert!(scrub_tool_check(&Missing).is_some());
    }

    #[test]
    fn a_scrub_tool_finding_is_drift_with_its_own_section() {
        let mut r = ran();
        r.scrub_tool = Some(ScrubToolFinding {
            version: "btrfs-progs v9.0".into(),
            detail: "its help no longer lists -c, -n".into(),
        });
        assert!(r.has_drift() && r.not_clean() && !r.could_not_examine());
        let text = format_report(&r);
        assert!(text.contains("SCRUB TOOL"), "{text}");
        assert!(text.contains("btrfs-progs v9.0"), "{text}");
        assert!(text.contains("DRIFT DETECTED"), "{text}");
        assert!(!format_report(&ran()).contains("SCRUB TOOL"));
    }

    #[test]
    fn a_raid_record_or_a_left_mount_row_appears_only_with_that_finding() {
        let names = |r: &DriftReport| -> Vec<(&str, &str, String)> {
            result_rows(r)
                .into_iter()
                .filter(|c| c.name == "RAID-1 targets" || c.name == "Left mounted")
                .map(|c| (c.name, c.status, c.text))
                .collect()
        };
        assert_eq!(names(&ran()), vec![]);

        let mut r = ran();
        r.raid_records = vec![RaidFinding {
            label: "pair".into(),
            status: "DEGRADED",
            detail: "d".into(),
        }];
        assert_eq!(
            names(&r),
            vec![("RAID-1 targets", "DRIFT", "1 with a finding".to_string())]
        );

        let mut r = ran();
        r.left_mounted = vec!["/.vol".into()];
        assert_eq!(
            names(&r),
            vec![("Left mounted", "FAIL", "1 not unmounted".to_string())]
        );
    }

    /// The process [`the_doctor_reports_on_each_recovery_drive`] starts, with
    /// the state file moved to an empty directory.
    #[test]
    fn recovery_os_check_child() {
        if std::env::var_os("DAS_RECOVERY_OS_STATE").is_none() {
            return;
        }
        let mut config = Config::default();
        config.targets.push(
            toml::from_str(
                "label = \"recovery-a\"\nserial = \"SERIAL04\"\nmount = \"/mnt/r\"\n\
                 role = \"mirror\"\n[retention]\ndaily = 7\n",
            )
            .unwrap(),
        );
        let mut report = DriftReport::default();
        perform_recovery_os_check(&config, &mut report);
        let [(label, why)] = report.recovery_os_not_checked.as_slice() else {
            panic!("{:?}", report.recovery_os_not_checked);
        };
        assert_eq!(label, "recovery-a");
        assert!(why.contains("no reading has been recorded"), "{why}");
        println!("recovery-os-check-ran");
    }

    #[test]
    fn the_doctor_reports_on_each_recovery_drive() {
        let dir = tempfile::tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "doctor::recovery_os_report_tests::recovery_os_check_child",
            ])
            .args(["--nocapture", "--test-threads=1"])
            .env("DAS_RECOVERY_OS_STATE", dir.path().join("state.json"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(child.status.success(), "{stdout}");
        // A filter that matched nothing also exits 0.
        assert!(stdout.contains("recovery-os-check-ran"), "{stdout}");
    }
}
