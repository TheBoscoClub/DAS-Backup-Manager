use crate::btrbk_conf::{self, DeclaredPair};
use crate::config::{Config, Source, Target, TargetRole};
use crate::db::Database;
use crate::fsutil::{CommandRunner, SystemRunner};
use crate::health;
use crate::indexer;
use crate::maintenance::{HoldsMaintenance, MaintenanceHeld};
use crate::mount;
use crate::progress::{LogLevel, ProgressCallback, cut_short, stop_requested};
use crate::recovery_os::{self, RecordStatus};
use crate::run_steps::{self, ExpireRun, ExpiryStep, UsbLinkStep};
use crate::scrub;
use crate::static_send::{self, StaticStep};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::UNIX_EPOCH;

// ---------------------------------------------------------------------------
// Maintenance interlock for manual backups (bd DAS-Backup-Manager-pe6)
// ---------------------------------------------------------------------------

/// Singleton lock shared with the scheduled path.
///
/// Deliberately the SAME file `scripts/backup-run.sh` takes, so a manual
/// `btrdasd backup` and the 03:00 timer contend with each other rather than
/// running two backups over one set of targets.
pub const BACKUP_LOCK_PATH: &str = "/run/das-backup.lock";

/// The singleton a CLI config edit takes: [`BACKUP_LOCK_PATH`], unless a test
/// build (feature `test-overrides`) sets `DAS_BACKUP_LOCK` — the CLI's tests run
/// unprivileged. A shipped binary never reads the variable (bd
/// DAS-Backup-Manager-olyo).
pub fn config_edit_lock_path() -> PathBuf {
    if cfg!(feature = "test-overrides")
        && let Some(path) = std::env::var_os("DAS_BACKUP_LOCK")
    {
        return PathBuf::from(path);
    }
    PathBuf::from(BACKUP_LOCK_PATH)
}

/// The backup singleton, held, with this process recorded in the lock file as
/// its holder (`btrdasd setup --upgrade pid 4242`) — as the maintenance lock
/// does — and the record emptied again on drop, while the lock is still held.
/// A run that finds the lock held reads it: `backup-run.sh` waits for setup
/// or a configuration edit and skips for a backup, and every refusal can say
/// who it met (bd DAS-Backup-Manager-al9). Every holder of the file takes it
/// through here; a holder that did not record itself reads as unknown.
#[derive(Debug)]
pub struct SingletonHeld {
    path: PathBuf,
    how: SingletonHow,
}

#[derive(Debug)]
enum SingletonHow {
    /// This process took the lock. Its record is in the lock file; both go on
    /// drop.
    Owned(scrub::FileLock),
    /// The process that started this one holds the lock and handed it down
    /// ([`DELEGATED_SINGLETON_FD_ENV`]). Never unlocked here, and its record
    /// never touched: the open file description and the record are that
    /// process's, and it still relies on both.
    Delegated,
}

/// A process that holds the backup singleton hands it to a command it runs by
/// setting this to the number of its open descriptor on the lock file —
/// `backup-run.sh` does, `DAS_BACKUP_LOCK_FD=9`, for the `btrdasd subvol sync`
/// and `subvol expire` it runs (bd DAS-Backup-Manager-5237.9). Checked, never
/// believed: see [`SingletonHeld::delegated_at`].
pub const DELEGATED_SINGLETON_FD_ENV: &str = "DAS_BACKUP_LOCK_FD";

impl SingletonHeld {
    /// Take the singleton at `path` without waiting and record `job` (and this
    /// process's pid) as its holder; `Ok(None)` when another holds it, whose
    /// record is left as it is.
    pub fn try_acquire_at(path: &Path, job: &str) -> Result<Option<Self>, scrub::ScrubError> {
        let Some(lock) = scrub::FileLock::try_acquire(path)? else {
            return Ok(None);
        };
        // Display only: a record that cannot be written costs the name, never
        // the lock. Said, so the missing name has a reason.
        if let Err(e) = lock.write_note(&format!("{job} pid {}\n", std::process::id())) {
            eprintln!(
                "warning: could not record {job} as the holder of {}: {e}",
                path.display()
            );
        }
        Ok(Some(Self {
            path: path.to_path_buf(),
            how: SingletonHow::Owned(lock),
        }))
    }

    /// The singleton as the process that started this one holds it: `fd` is
    /// that process's open descriptor on the lock file at `path`, inherited
    /// and named in [`DELEGATED_SINGLETON_FD_ENV`]. Proven exactly as the
    /// maintenance lock's hand-down is
    /// ([`MaintenanceHeld::delegated_at`](crate::maintenance::MaintenanceHeld::delegated_at),
    /// with its caveat): `fd` is the lock file, the lock is held, and held
    /// through `fd`. Anything else is an error — never a fall-back to taking
    /// the lock, which would let a forged or stale number run unlocked.
    pub fn delegated_at(path: &Path, fd: std::os::fd::RawFd) -> Result<Self, String> {
        crate::maintenance::prove_handed_down(path, fd, DELEGATED_SINGLETON_FD_ENV)?;
        Ok(Self {
            path: path.to_path_buf(),
            how: SingletonHow::Delegated,
        })
    }

    /// The singleton for a command a backup may run as its child: the hold
    /// handed down, when `delegated` (the value of
    /// [`DELEGATED_SINGLETON_FD_ENV`]) is set, proven by
    /// [`delegated_at`](Self::delegated_at); otherwise taken as
    /// [`try_acquire_at`](Self::try_acquire_at) takes it, `Ok(None)` when
    /// another holds it. A value that is not a descriptor number, or does not
    /// prove the hold, is an error.
    pub fn handed_down_or_taken(
        path: &Path,
        delegated: Option<&std::ffi::OsStr>,
        job: &str,
    ) -> Result<Option<Self>, String> {
        let Some(raw) = delegated else {
            return Self::try_acquire_at(path, job).map_err(|e| e.to_string());
        };
        let fd = raw
            .to_str()
            .and_then(|s| s.trim().parse::<std::os::fd::RawFd>().ok())
            .ok_or_else(|| {
                format!("{DELEGATED_SINGLETON_FD_ENV}={raw:?} is not a descriptor number")
            })?;
        Self::delegated_at(path, fd).map(Some)
    }

    /// The lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SingletonHeld {
    fn drop(&mut self) {
        // Emptied while still held: once released, the next holder may
        // already have written its own. Display only. A delegated hold's
        // record belongs to the process that holds it.
        if let SingletonHow::Owned(lock) = &self.how
            && let Err(e) = lock.clear_note()
        {
            eprintln!(
                "warning: could not empty the holder record in {}: {e}",
                lock.path().display()
            );
        }
    }
}

/// Both locks a manual backup holds, released on drop — maintenance first
/// (fields drop in declaration order).
pub struct BackupLocks {
    maintenance: MaintenanceHeld,
    _singleton: SingletonHeld,
}

impl HoldsMaintenance for BackupLocks {
    fn maintenance(&self) -> &MaintenanceHeld {
        &self.maintenance
    }
}

/// How often a job that can be cancelled looks at a held maintenance lock —
/// and so how long a cancel can take to stop its wait.
pub const CANCELLABLE_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Why a cancelled job stopped waiting for its locks.
pub const CANCELLED_WAITING: &str =
    "cancelled while waiting for the DAS maintenance lock; nothing was mounted";

/// Outcome of trying to take the manual-backup locks.
pub enum BackupLockAttempt {
    Acquired(Box<BackupLocks>),
    /// Another backup already holds the singleton — decline rather than queue.
    AlreadyRunning,
}

/// Take the manual-backup locks, mirroring `backup-run.sh` exactly.
///
/// The manual `btrdasd backup` subcommands mounted and unmounted the DAS
/// filesystems with no lock at all, outside the mutual-exclusion scheme that
/// `backup-run.sh`, the scrub engine and `doctor` all participate in. The
/// concrete hazard: `doctor` mounts a source, a concurrent manual backup finds it
/// already mounted and uses it unregistered, then `doctor` finishes first and
/// unmounts it mid-use.
///
/// The two halves behave differently, matching the scheduled path rather than
/// inventing a third convention:
///
/// * **singleton, non-blocking** — a second backup is redundant, not merely
///   late, so it declines instead of queueing (`flock -n` in the bash path).
/// * **maintenance, blocking** — a scrub is a peer operation, so the backup
///   waits for it. Defer, never skip.
///
/// Acquisition order is singleton then maintenance, the same order used
/// everywhere else; that shared order is what keeps the set deadlock-free.
/// `job` (`btrdasd backup send`) is recorded in both lock files as the holder
/// (bd DAS-Backup-Manager-al9).
pub fn acquire_manual_locks_at(
    singleton_path: &Path,
    maintenance_path: &Path,
    job: &str,
    progress: &dyn ProgressCallback,
) -> Result<BackupLockAttempt, scrub::ScrubError> {
    let Some(singleton) = SingletonHeld::try_acquire_at(singleton_path, job)? else {
        return Ok(BackupLockAttempt::AlreadyRunning);
    };
    // A job that can be cancelled (the GUI's) stops waiting when it is; the
    // singleton is let go as `singleton` drops. One that cannot waits as it
    // always did (bd DAS-Backup-Manager-yq2).
    let maintenance = match progress.cancel_token() {
        None => MaintenanceHeld::acquire_blocking_at(maintenance_path, job, progress)?,
        Some(token) => MaintenanceHeld::acquire_until_at(
            maintenance_path,
            job,
            progress,
            &|| token.stop_here(),
            CANCELLABLE_LOCK_POLL,
        )?
        .ok_or_else(|| scrub::ScrubError::Lock {
            path: maintenance_path.display().to_string(),
            detail: CANCELLED_WAITING.into(),
        })?,
    };
    Ok(BackupLockAttempt::Acquired(Box::new(BackupLocks {
        maintenance,
        _singleton: singleton,
    })))
}

/// Where a backup claims the maintenance lock — asks a scrub pass that holds
/// it to let the backup go first (bd DAS-Backup-Manager-su1b.2) — and how long
/// it waits for that answer before it says nobody gave one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimSite {
    pub path: std::path::PathBuf,
    pub answer_within: std::time::Duration,
}

impl ClaimSite {
    /// `/run/das-maintenance-claim.lock`, answered within
    /// [`crate::maintenance::YIELD_ANSWER_SECS`].
    pub fn production() -> Self {
        Self {
            path: crate::maintenance::CLAIM_LOCK_PATH.into(),
            answer_within: std::time::Duration::from_secs(crate::maintenance::YIELD_ANSWER_SECS),
        }
    }
}

/// [`acquire_manual_locks_at`] for a job that may make a scrub pause: a
/// backup — `btrdasd backup run`, `snapshot` and `send`, and the helper's
/// `BackupRun`, dry runs included (operator 2026-11-22). Between the singleton
/// and the maintenance lock it holds the claim at `claim` shared
/// ([`crate::maintenance::Claim`]), for as long as it waits; once it holds the
/// maintenance lock it lets the claim go, so nothing it does afterwards keeps
/// a scrub paused. A cancelled wait lets it go with the singleton. A claim
/// nobody answers within `claim.answer_within` is said once, as a warning,
/// naming the holder; the backup keeps waiting (defer, never skip), and the
/// warning changes no exit status.
pub fn acquire_claiming_locks_at(
    singleton_path: &Path,
    maintenance_path: &Path,
    claim: &ClaimSite,
    job: &str,
    progress: &dyn ProgressCallback,
) -> Result<BackupLockAttempt, scrub::ScrubError> {
    let Some(singleton) = SingletonHeld::try_acquire_at(singleton_path, job)? else {
        return Ok(BackupLockAttempt::AlreadyRunning);
    };
    // Singleton, then the claim, then maintenance: the scrub never waits on
    // the claim (its probe does not block), so this adds no wait to the
    // singleton → maintenance order.
    // A claim that cannot be taken costs only the claim: the backup waits as
    // it always did (as `backup-run.sh`'s `acquire_claim`). The claim decides
    // how soon a scrub lets go, never whether this backup may run.
    let claimed = match crate::maintenance::Claim::take_at(&claim.path, job) {
        Ok(claimed) => Some(claimed),
        Err(e) => {
            progress.on_log(
                LogLevel::Warning,
                &format!(
                    "could not claim the DAS maintenance lock ({e}): a scrub pass will not give \
                     it up for this backup, which waits for it as before"
                ),
            );
            None
        }
    };
    let asked = std::time::Instant::now();
    let warned = std::cell::Cell::new(false);
    // Said once, when no scrub answered in time; the wait goes on.
    let answer = || {
        if claimed.is_some() && !warned.get() && asked.elapsed() >= claim.answer_within {
            warned.set(true);
            progress.on_log(
                LogLevel::Warning,
                &format!(
                    "the DAS maintenance lock {} is still held by {} {}s after this backup \
                     claimed it ({}): a scrub pass gives it up within about a minute, so its \
                     holder is not one that answers a claim (an older scrub, a recovery-OS VM \
                     session, doctor); this backup keeps waiting",
                    maintenance_path.display(),
                    crate::maintenance::holder_of(maintenance_path),
                    asked.elapsed().as_secs(),
                    claim.path.display()
                ),
            );
        }
    };
    let token = progress.cancel_token();
    let maintenance = MaintenanceHeld::acquire_until_at(
        maintenance_path,
        job,
        progress,
        &|| {
            answer();
            token.as_ref().is_some_and(|t| t.stop_here())
        },
        CANCELLABLE_LOCK_POLL,
    )?
    .ok_or_else(|| scrub::ScrubError::Lock {
        path: maintenance_path.display().to_string(),
        detail: CANCELLED_WAITING.into(),
    })?;
    // Held: the claim has done its work. Let it go before anything else
    // runs, so no step of this backup keeps a scrub paused.
    drop(claimed);
    Ok(BackupLockAttempt::Acquired(Box::new(BackupLocks {
        maintenance,
        _singleton: singleton,
    })))
}

/// What the CLI says when it declines because the singleton at `path` is held,
/// naming the holder as it recorded itself (bd DAS-Backup-Manager-al9): the
/// holder is not always a backup — `btrdasd setup` and a configuration edit
/// hold it too.
pub fn declined_line_at(path: &Path) -> String {
    format!(
        "A backup is already running — declining ({} is held by {}).",
        path.display(),
        crate::maintenance::holder_of(path)
    )
}

/// [`declined_line_at`] for the production singleton.
pub fn declined_line() -> String {
    declined_line_at(Path::new(BACKUP_LOCK_PATH))
}

/// Take the manual-backup locks at their production paths.
pub fn acquire_manual_locks(
    job: &str,
    progress: &dyn ProgressCallback,
) -> Result<BackupLockAttempt, scrub::ScrubError> {
    acquire_manual_locks_at(
        Path::new(BACKUP_LOCK_PATH),
        Path::new(scrub::MAINTENANCE_LOCK_PATH),
        job,
        progress,
    )
}

/// Whether to run an incremental or full backup.
///
/// **Incremental**: `btrbk snapshot` then `btrbk resume` — two steps, so a run
/// can take one of them alone ([`BtrbkSteps`]). Neither is given
/// `--preserve`: btrbk applies the retention policy after the send.
///
/// **Full**: `btrbk run` — snapshot, send and retention cleanup as one btrbk
/// run (deletes old snapshots/backups outside retention windows). The
/// complete backup lifecycle with housekeeping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BackupMode {
    Incremental,
    Full,
}

impl std::fmt::Display for BackupMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackupMode::Incremental => write!(f, "incremental"),
            BackupMode::Full => write!(f, "full"),
        }
    }
}

/// Which btrbk steps a run performs. Snapshot and Send are the GUI's two
/// ticks; neither is not a choice — it is refused (bd c4x, as 7tx refuses
/// an empty selection), so it has no variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BtrbkSteps {
    /// Full: one `btrbk run`. Incremental: `btrbk snapshot`, then `btrbk resume`.
    #[default]
    SnapshotAndSend,
    /// `btrbk snapshot` only, in either mode.
    SnapshotOnly,
    /// `btrbk resume` only, in either mode: send what exists.
    SendOnly,
}

impl BtrbkSteps {
    pub fn from_ticks(snapshot: bool, send: bool) -> Result<Self, String> {
        match (snapshot, send) {
            (true, true) => Ok(Self::SnapshotAndSend),
            (true, false) => Ok(Self::SnapshotOnly),
            (false, true) => Ok(Self::SendOnly),
            (false, false) => Err("Nothing to do: neither Snapshot nor Send is selected — \
                                   refused, never read as both"
                .to_string()),
        }
    }
    pub fn snapshots(self) -> bool {
        !matches!(self, Self::SendOnly)
    }
    pub fn sends(self) -> bool {
        !matches!(self, Self::SnapshotOnly)
    }
}

/// The keys of the steps dictionary the GUI sends with `BackupRun`. Every
/// one must be present: a missing key is refused, never defaulted, so a GUI
/// and a helper from different builds fail loudly.
pub const RUN_STEP_KEYS: [&str; 5] = ["snapshot", "send", "boot_archive", "index", "email"];

/// What a GUI run was asked to do, read from the steps dictionary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunSteps {
    pub btrbk: BtrbkSteps,
    pub boot_archive: bool,
    pub index: bool,
    pub email: bool,
}

impl RunSteps {
    /// `entries` are the dictionary's (key, value) pairs; a value that is not
    /// a boolean arrives as `None`.
    pub fn from_entries<I: IntoIterator<Item = (String, Option<bool>)>>(
        entries: I,
    ) -> Result<Self, String> {
        let mut seen = std::collections::HashMap::new();
        for (key, value) in entries {
            if !RUN_STEP_KEYS.contains(&key.as_str()) {
                return Err(format!("unknown step '{key}' — refused"));
            }
            let Some(value) = value else {
                return Err(format!("step '{key}' is not a boolean — refused"));
            };
            seen.insert(key, value);
        }
        let get = |key: &str| {
            seen.get(key)
                .copied()
                .ok_or_else(|| format!("step '{key}' not given — refused, never defaulted"))
        };
        Ok(Self {
            btrbk: BtrbkSteps::from_ticks(get("snapshot")?, get("send")?)?,
            boot_archive: get("boot_archive")?,
            index: get("index")?,
            email: get("email")?,
        })
    }

    /// Put these steps into `options`.
    pub fn apply(self, options: &mut BackupOptions) {
        options.steps = self.btrbk;
        options.boot_archive = self.boot_archive;
        options.index_after = self.index;
        options.email_report = self.email;
    }
}

/// Options controlling what a backup run does.
#[derive(Debug, Default)]
pub struct BackupOptions {
    /// Incremental or full. None = use schedule default.
    pub mode: Option<BackupMode>,
    /// Source labels to back up. `None` = not specified: every configured
    /// source. `Some(labels)` = exactly these, and btrbk is told to touch
    /// exactly their subvolumes and no others. **`Some` of an empty list is a
    /// selection of nothing, and the run is refused** ([`empty_selection`]) —
    /// never read as "all": a GUI with every box unticked asks for nothing.
    pub sources: Option<Vec<String>>,
    /// Target labels to send to. `None` = not specified: every target that is
    /// mounted. `Some(labels)` = exactly these, and btrbk is told to write to
    /// exactly these and is not told about the rest. `Some` of an empty list
    /// is refused, as for `sources`.
    pub targets: Option<Vec<String>>,
    /// Preview only — don't actually run btrbk.
    pub dry_run: bool,
    /// Which btrbk steps run (Snapshot, Send or both). Default: both.
    pub steps: BtrbkSteps,
    /// Archive boot subvolumes after backup.
    pub boot_archive: bool,
    /// Run the content indexer after backup completes.
    pub index_after: bool,
    /// Mail the report as well, when [email] is enabled. The report itself is
    /// always written to [general].last_report (backup-run.sh writes
    /// $LAST_REPORT before any send).
    pub email_report: bool,
    /// The subvolume sync that started this run (`sync_before_backup`). A
    /// failed one fails the run — in its result, its `backup_runs` row and
    /// its report — and its section is carried into the report.
    pub subvolume_sync: Option<SyncSection>,
}

impl BackupOptions {
    /// The options of a GUI backup (the helper's BackupRun): exactly the
    /// lists the GUI ticked and exactly its steps. D-Bus cannot say "not
    /// specified", and the GUI always sends its ticks, so both lists are
    /// `Some` — an empty one is a selection of nothing, refused by the job
    /// ([`empty_selection`]), never `None`, which would mean all (bd
    /// DAS-Backup-Manager-3npi). Here, not in the zbus method, so it is tested.
    pub fn from_gui(
        mode: BackupMode,
        sources: Vec<String>,
        targets: Vec<String>,
        dry_run: bool,
        steps: RunSteps,
    ) -> Self {
        let mut options = Self {
            mode: Some(mode),
            sources: Some(sources),
            targets: Some(targets),
            dry_run,
            ..Default::default()
        };
        steps.apply(&mut options);
        options
    }
}

/// What a boot-step failure is prefixed with in a run's `errors`.
pub const BOOT_ERROR_PREFIX: &str = "Boot subvolumes: ";

/// What the boot step did, counted the way `backup-run.sh` counts it: one
/// `updated` per boot subvolume created or replaced, one `skipped` per
/// subvolume left alone because it exists (incremental run) and per mirror
/// target. A warning is an absence (nothing to act on); a failure is something
/// that was meant to work and did not — it fails the run (bd woq, dtm).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootOutcome {
    pub updated: usize,
    pub skipped: usize,
    pub warnings: Vec<String>,
    pub failures: Vec<String>,
}

impl BootOutcome {
    /// `FAIL` beats `WARN` beats `OK`.
    pub fn status(&self) -> &'static str {
        if !self.failures.is_empty() {
            "FAIL"
        } else if !self.warnings.is_empty() {
            "WARN"
        } else {
            "OK"
        }
    }

    /// `backup-run.sh` records `boot_subvols` with these words.
    pub fn detail(&self) -> String {
        match self.status() {
            "FAIL" => format!("{} updated, {} failed", self.updated, self.failures.len()),
            "WARN" => format!(
                "{} updated, {} skipped, {} warnings",
                self.updated,
                self.skipped,
                self.warnings.len()
            ),
            _ => format!("{} updated, {} skipped", self.updated, self.skipped),
        }
    }

    fn warn(&mut self, progress: &dyn ProgressCallback, msg: String) {
        progress.on_log(LogLevel::Warning, &msg);
        self.warnings.push(msg);
    }

    fn fail(&mut self, progress: &dyn ProgressCallback, msg: String) {
        progress.on_log(LogLevel::Error, &msg);
        self.failures.push(msg);
    }
}

/// How many boot warning/failure messages the job-end text lists before
/// summarising the rest as `and K more`.
pub const BOOT_MESSAGE_LINES: usize = 5;

/// The boot step of a run: not asked for, switched off in `config.toml`, or
/// run with this outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootStep {
    NotSelected,
    DisabledInConfig,
    /// Selected, and not run: the job was cancelled before it (bd yq2).
    Cancelled,
    Ran(BootOutcome),
}

impl BootStep {
    /// Whether any boot subvolume was created or replaced.
    pub fn archived(&self) -> bool {
        matches!(self, Self::Ran(o) if o.updated > 0)
    }

    pub fn has_warnings(&self) -> bool {
        matches!(self, Self::Ran(o) if !o.warnings.is_empty())
    }

    /// Whether the step ran and anything that was meant to work did not.
    pub fn failed(&self) -> bool {
        matches!(self, Self::Ran(o) if !o.failures.is_empty())
    }

    /// The exit status of `backup boot-archive` when the targets will not mount
    /// after the locks are held: it began, and stopped on a target's state, so
    /// 3 as `backup run`'s `Aborted` is — never 1, "could not start" (nothing
    /// was mounted or sent, and no lock was taken).
    pub fn mount_failure_exit_code() -> i32 {
        3
    }

    /// The exit status of `backup boot-archive`, the doctor's rule: `None` clean, 3
    /// when it began and something failed — the step, or the unmount after it
    /// (`released` false) — and never 1, which is "could not start" and decided
    /// before the step runs.
    pub fn exit_code(&self, released: bool) -> Option<i32> {
        (self.failed() || !released).then_some(3)
    }

    /// Whether the step leaves nothing a summary must mention: it was not
    /// asked for, is off in the config, or ran clean and replaced nothing.
    pub fn has_nothing_to_report(&self) -> bool {
        match self {
            Self::NotSelected | Self::DisabledInConfig => true,
            Self::Cancelled => false,
            Self::Ran(o) => o.status() == "OK" && o.updated == 0,
        }
    }

    /// The warning and failure messages of a boot step that ran, as lines for
    /// the GUI's job-end text: failures first, so a cap can never hide one,
    /// at most [`BOOT_MESSAGE_LINES`] of them, then `and K more`. Empty when
    /// there is nothing to say.
    pub fn message_lines(&self) -> String {
        let Self::Ran(o) = self else {
            return String::new();
        };
        let all: Vec<String> = o
            .failures
            .iter()
            .map(|m| format!("boot FAIL: {m}"))
            .chain(o.warnings.iter().map(|m| format!("boot WARN: {m}")))
            .collect();
        let mut lines: Vec<String> = all.iter().take(BOOT_MESSAGE_LINES).cloned().collect();
        if all.len() > BOOT_MESSAGE_LINES {
            lines.push(format!("and {} more", all.len() - BOOT_MESSAGE_LINES));
        }
        lines.join("\n")
    }

    /// The report's `Boot subvolumes` cell.
    pub fn row(&self) -> String {
        match self {
            Self::NotSelected => "N/A  (not selected)".into(),
            Self::DisabledInConfig => "OK  (disabled in config)".into(),
            Self::Cancelled => "N/A  (cancelled — not run)".into(),
            Self::Ran(o) => format!("{}  ({})", o.status(), o.detail()),
        }
    }
}

/// What a recovery-OS failure is prefixed with in a run's `errors`.
pub const RECOVERY_OS_ERROR_PREFIX: &str = "Recovery OS: ";

/// The recovery-OS step of a run: each `role = "mirror"` target the run
/// selected is read and its record in the state file written again, after
/// btrbk and while the targets are mounted — what `backup-run.sh`'s
/// `check_recovery_os` does, so a manual backup (CLI or GUI) clears a record
/// a VM session made out of date as the nightly one does (bd
/// DAS-Backup-Manager-58c8). `FAIL` fails the run; `WARN` does not.
#[derive(Debug, Clone, PartialEq)]
pub enum RecoveryOsStep {
    /// No `role = "mirror"` target among the run's targets, or a dry run.
    NotSelected,
    /// A recovery drive was selected, and the job was cancelled before the
    /// step.
    Cancelled,
    Ran(Box<recovery_os::Recording>),
}

impl RecoveryOsStep {
    fn status(&self) -> Option<RecordStatus> {
        match self {
            Self::Ran(r) => Some(r.status),
            _ => None,
        }
    }

    /// Whether the step ran and found a drive that needs attention.
    pub fn has_warnings(&self) -> bool {
        self.status() == Some(RecordStatus::Warn)
    }

    /// Whether the step ran and could not be done.
    pub fn failed(&self) -> bool {
        self.status() == Some(RecordStatus::Fail)
    }

    /// The report's `Recovery OS` cell, as `backup-run.sh` fills it.
    pub fn row(&self) -> String {
        match self {
            Self::NotSelected => "N/A  (no recovery drive in this run)".into(),
            Self::Cancelled => "N/A  (cancelled — not run)".into(),
            Self::Ran(r) => format!("{}  ({})", r.status.word(), r.detail),
        }
    }

    /// The line the GUI's job-end text carries for the step: whether the
    /// recovery OSes were recorded, and what was found. Empty when it did
    /// not run.
    pub fn message_line(&self) -> String {
        match self {
            Self::Ran(r) => format!("recovery OS {}: {}", r.status.word(), r.detail),
            _ => String::new(),
        }
    }
}

/// `config` with only its `role = "mirror"` targets among `labels`: the
/// recovery drives a run selected. `None` when it selected none.
fn recovery_drives(config: &Config, labels: &[String]) -> Option<Config> {
    let mut drives = config.clone();
    drives
        .targets
        .retain(|t| t.role == TargetRole::Mirror && labels.contains(&t.label));
    (!drives.targets.is_empty()).then_some(drives)
}

/// Result of a completed backup run.
#[derive(Debug)]
pub struct BackupResult {
    pub success: bool,
    pub mode: BackupMode,
    /// Snapshots btrbk created. `None` = unknown: the step that counts them
    /// was asked for and failed, so nothing was measured — never `Some(0)`,
    /// which is a measurement ("there was nothing to do"). Recorded as NULL
    /// in `backup_runs` (schema 4) and shown as "unknown".
    pub snapshots_created: Option<usize>,
    /// Snapshots sent to a target. `None` = unknown, as `snapshots_created`.
    pub snapshots_sent: Option<usize>,
    pub snapshots_cleaned: usize,
    /// Bytes the targets grew by across the btrbk steps. `None` = unknown: a
    /// target read before them and not after, or unreadable — recorded as
    /// NULL (schema 6), shown as "unknown", never 0 (bd DAS-Backup-Manager-3lpr).
    pub bytes_sent: Option<u64>,
    pub boot: BootStep,
    pub recovery_os: RecoveryOsStep,
    /// The enclosure's negotiated USB link, read after btrbk as
    /// `backup-run.sh`'s `log_throughput` reads it (bd DAS-Backup-Manager-7qe).
    pub usb_link: UsbLinkStep,
    /// The expiry of retired subvolumes, after btrbk, on a run of everything.
    pub expiry: ExpiryStep,
    /// The static subvolumes sent to the primary targets, after expiry
    /// (bd DAS-Backup-Manager-5237.8).
    pub static_subvolumes: StaticStep,
    pub indexed: bool,
    pub report_sent: bool,
    pub errors: Vec<String>,
    pub duration_secs: u64,
    /// The subvolume coverage warning the finish text carries
    /// (`coverage::message_line`), set by `run_backup_job` from its sync;
    /// empty when the check is clean or the run had no sync. Never a failure.
    pub coverage_message: String,
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

/// Build a timestamp string in YYYYMMDDTHHMMSS format using SystemTime.
/// Uses libc localtime_r to convert to local time without extra dependencies.
fn format_timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time must be after Unix epoch");
    let secs = now.as_secs() as libc::time_t;

    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: secs is a valid time_t and tm is a properly allocated libc::tm.
    unsafe { libc::localtime_r(&secs, &mut tm) };

    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
    )
}

/// Parse btrbk snapshot output and count lines that indicate a snapshot was created.
/// Count btrbk snapshot lines.  btrbk marks created snapshots with `+++`.
/// Snapshot/send counts taken from `btrbk --format=raw list latest`.
///
/// The marker parsers below read btrbk's HUMAN output, which is presentation
/// rather than interface. btrbk 0.32.7 stopped emitting the `up-to-date` string
/// the bash counters grepped for and silently zeroed `snaps_created`/`snaps_sent`
/// on every run for five weeks (bd DAS-Backup-Manager-oi0). `scripts/backup-run.sh`
/// was migrated to `--format=raw` named fields then; the Rust path was not, and
/// carried the identical defect until 0.7.20.0 (bd DAS-Backup-Manager-06p).
///
/// Deliberately a SEPARATE query rather than a flag on the run itself: the run's
/// stdout is consumed line-by-line for progress reporting, and switching that
/// stream to raw would break the progress callback. This mirrors what
/// `backup-run.sh` does, so the two implementations agree by construction.
fn btrbk_raw_listing(
    config: &Config,
    filters: &[String],
    runner: &dyn CommandRunner,
) -> Option<String> {
    let output = runner
        .output(
            Command::new("btrbk")
                .args([
                    "-c",
                    &config.general.btrbk_conf,
                    "--format=raw",
                    "list",
                    "latest",
                ])
                .args(filters),
        )
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Distinct `snapshot_subvolume='…'` values in a raw listing.
///
/// One source subvolume yields one snapshot replicated to N targets, so this is
/// genuinely a different number from [`parse_raw_send_count`] — the pre-`oi0`
/// code used one as a proxy for the other, which was never right.
fn parse_raw_snapshot_count(raw: &str) -> usize {
    raw_field_values(raw, "snapshot_subvolume")
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

/// Rows carrying a non-empty `target_subvolume='…'` in a raw listing.
fn parse_raw_send_count(raw: &str) -> usize {
    raw_field_values(raw, "target_subvolume").count()
}

/// Non-empty values of a named `key='value'` field across a raw listing.
fn raw_field_values<'a>(raw: &'a str, key: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    let needle = format!("{key}='");
    raw.lines().filter_map(move |line| {
        let start = line.find(&needle)? + needle.len();
        let rest = &line[start..];
        let end = rest.find('\'')?;
        (end > 0).then(|| &rest[..end])
    })
}

/// How many snapshots a `btrbk --format=raw ... snapshot` run created, from
/// the TRANSACTION LOG it prints (btrbk 0.32.7 `print_formatted("transaction")`:
/// one `format="transaction"` row per action, values single-quoted, a `'` in a
/// value written `'\''`, so a value cannot carry a field of its own).
///
/// `Some(n)`: the log has its `startup` and `finished` rows, and `n` is the
/// rows `type='snapshot' status='success'`. Anything else is `None` - a log
/// cut or empty after exit 0 says nothing about what was created, and `0`
/// would be a measurement (fail-silent.md, always a defect 1). The human
/// markers are presentation and no second source (bd `oi0`).
fn parse_snapshot_transaction_log(raw: &str) -> Option<usize> {
    let (mut started, mut finished, mut created) = (false, false, 0usize);
    for line in raw
        .lines()
        .filter(|l| l.starts_with("format=\"transaction\" "))
    {
        let field = |key: &'static str| raw_field_values(line, key).next();
        match (field("type"), field("status")) {
            (Some("startup"), _) => started = true,
            (Some("finished"), _) => finished = true,
            (Some("snapshot"), Some("success")) => created += 1,
            _ => {}
        }
    }
    (started && finished).then_some(created)
}

/// Count btrbk's created-snapshot lines, `+++` at column 0: the summary's
/// legend lists the marker indented, and is not a snapshot.
fn parse_btrbk_snapshot_count(output: &str) -> usize {
    output
        .lines()
        .filter(|line| line.starts_with("+++ "))
        .count()
}

/// Count btrbk send lines.  btrbk marks sends with `>>>` (incremental) or
/// `***` (non-incremental/full), at column 0: the summary's legend lists the
/// same markers indented, and is not a send.
fn parse_btrbk_send_count(output: &str) -> usize {
    output
        .lines()
        .filter(|line| line.starts_with(">>> ") || line.starts_with("*** "))
        .count()
}

/// Every non-blank line of a btrbk command's stderr, as a warning.
fn log_btrbk_stderr(stderr: &[u8], progress: &dyn ProgressCallback) {
    for line in String::from_utf8_lossy(stderr).lines() {
        if !line.trim().is_empty() {
            progress.on_log(LogLevel::Warning, &format!("btrbk stderr: {line}"));
        }
    }
}

/// Run a command through `runner` and return (stdout, exit status).
/// Logs stderr lines at Warning level via progress.
fn run_command(
    cmd: &mut Command,
    runner: &dyn CommandRunner,
    progress: &dyn ProgressCallback,
) -> Result<(String, ExitStatus), Box<dyn std::error::Error>> {
    let output = runner.output(cmd)?;
    log_btrbk_stderr(&output.stderr, progress);
    Ok((
        String::from_utf8_lossy(&output.stdout).into_owned(),
        output.status,
    ))
}

/// Stream a command through `runner`, applying a callback to each stdout
/// line as it is written. Stderr is collected and logged at Warning level.
/// Returns the exit status.
fn stream_command<F>(
    cmd: &mut Command,
    runner: &dyn CommandRunner,
    progress: &dyn ProgressCallback,
    mut line_cb: F,
) -> Result<ExitStatus, Box<dyn std::error::Error>>
where
    F: FnMut(&str),
{
    // Log the command being executed for diagnostics.
    progress.on_log(LogLevel::Info, &format!("stream_command: {:?}", cmd));

    let mut line_count = 0usize;
    let output = runner.stream(cmd, &mut |line| {
        line_count += 1;
        line_cb(line);
    })?;
    progress.on_log(
        LogLevel::Info,
        &format!(
            "stream_command: exit={}, stdout_lines={}",
            output.status.code().unwrap_or(-1),
            line_count
        ),
    );
    log_btrbk_stderr(&output.stderr, progress);
    Ok(output.status)
}

/// How a command ended, for a message: its exit status, or the signal that
/// killed it.
fn describe_exit(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit status {code}"),
        (None, Some(signal)) => format!("killed by signal {signal}"),
        (None, None) => "no exit status".to_string(),
    }
}

/// What the steps of a backup need from the host besides their arguments.
///
/// Production only ever uses [`StepEnv::HOST`]. A test hands in a scripted
/// runner and a described verdict instead, so that no test can reach a real
/// `btrbk` or `btrfs`: a guard that is taken out leaves the scripted runner to
/// answer, not the machine.
struct StepEnv<'a> {
    /// Runs every `btrbk` and `btrfs`.
    runner: &'a dyn CommandRunner,
    /// Refuses (`Err`, with every reason) unless each target in the second
    /// argument is a real mount point with the filesystem it must have. Run
    /// before anything is written to a target (`mount::verify_write_targets`:
    /// writing to a bare mount point falls through to the root filesystem,
    /// bd DAS-Backup-Manager-9on).
    verify: &'a VerifyTargets<'a>,
    /// Whether a path is a mount point now (`health::is_mountpoint`).
    is_mountpoint: &'a dyn Fn(&Path) -> bool,
    /// Bytes in use on each mounted target, read after a sync
    /// ([`synced_target_usage`]): what `bytes_sent` is the difference of.
    usage: &'a UsageOf<'a>,
    /// Each mounted target's capacity in bytes, by label
    /// ([`measure_target_capacity`]): the 4th field of its `growth.log` line.
    /// `None`, or a target left out, when it could not be read.
    capacity: &'a dyn Fn(&Config) -> TargetUsage,
    /// Index the snapshots now on the mounted targets; whether any target was
    /// indexed ([`index_mounted_targets`]).
    index: &'a IndexTargets<'a>,
    /// Read the recovery OSes on the mirror targets of the config it is
    /// handed and record them in the state file
    /// ([`record_recovery_os`]).
    recovery_os: &'a RecordRecoveryOs<'a>,
    /// Read the enclosure's USB link ([`usb_link_on_host`]).
    usb_link: &'a dyn Fn(&Config) -> UsbLinkStep,
    /// Expire the retired subvolumes of the config it is handed, as a dry run
    /// when the bool is set ([`StepEnv::HOST`]: unavailable, the job's host
    /// supplies the config file's path).
    expire: &'a dyn Fn(&Config, bool) -> ExpireRun,
    /// Append one line to a file, making its directory
    /// ([`append_line_to`]): `growth.log`, `throughput.jsonl`.
    append_line: &'a dyn Fn(&Path, &str) -> std::io::Result<()>,
    /// Seconds since the epoch.
    now: &'a dyn Fn() -> i64,
}

/// [`StepEnv::usb_link`] on this machine: the kernel's USB device list, the
/// config's `[das]` pattern and expected speed.
fn usb_link_on_host(config: &Config) -> UsbLinkStep {
    run_steps::check_usb_link(
        Path::new(run_steps::USB_DEVICES_DIR),
        &config.das.model_pattern,
        config.das.expected_link_mbit_s,
    )
}

/// [`StepEnv::append_line`] on this machine.
fn append_line_to(path: &Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{line}")
}

/// [`StepEnv::now`] on this machine.
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The step behind [`StepEnv::recovery_os`].
type RecordRecoveryOs<'a> = dyn Fn(&Config, &dyn ProgressCallback) -> recovery_os::Recording + 'a;

/// [`recovery_os::record`] into the production state file, each per-drive
/// note logged. What [`StepEnv::HOST`] runs.
fn record_recovery_os(config: &Config, progress: &dyn ProgressCallback) -> recovery_os::Recording {
    recovery_os::record(config, &recovery_os::state_path(), &mut |n| {
        progress.on_log(LogLevel::Info, &format!("recovery-os: {n}"));
    })
}

/// The step behind [`StepEnv::index`].
type IndexTargets<'a> = dyn Fn(&Config, &dyn ProgressCallback) -> bool + 'a;

/// The reading behind [`StepEnv::usage`].
type UsageOf<'a> = dyn Fn(&Config, &dyn ProgressCallback) -> TargetUsage + 'a;

/// One usage reading of the targets: each mounted target's label and the
/// bytes in use on it, `None` when it is mounted and could not be read. A
/// target that is not mounted is absent.
pub(crate) type TargetUsage = std::collections::BTreeMap<String, Option<u64>>;

/// What the targets grew by between two readings: the sum, per target, of
/// what it grew by (a target that shrank grew by 0, never a wrapped number).
/// `None` — unknown — when any target is unreadable in either reading or is in
/// one and not the other: its growth was never measured, and a 0 or its whole
/// used space would both be wrong (bd DAS-Backup-Manager-3lpr). A target in
/// neither was not mounted and sent nothing.
fn bytes_grown(before: &TargetUsage, after: &TargetUsage) -> Option<u64> {
    let labels: std::collections::BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    labels.into_iter().try_fold(0u64, |sum, label| {
        let (b, a) = (
            before.get(label).copied().flatten()?,
            after.get(label).copied().flatten()?,
        );
        Some(sum.saturating_add(a.saturating_sub(b)))
    })
}

/// A usage reading as the log says it: the total of what was read, and how
/// many targets could not be.
fn usage_text(usage: &TargetUsage) -> String {
    let read: u64 = usage.values().flatten().sum();
    let unread = usage.values().filter(|v| v.is_none()).count();
    if unread == 0 {
        format!("{read} bytes")
    } else {
        format!("{read} bytes ({unread} target(s) unreadable)")
    }
}

/// The check behind [`StepEnv::verify`]: the targets (all configured ones),
/// the labels about to be written, and where to say what it found.
type VerifyTargets<'a> =
    dyn Fn(&[Target], &[String], &dyn ProgressCallback) -> Result<(), String> + 'a;

impl StepEnv<'static> {
    const HOST: StepEnv<'static> = StepEnv {
        runner: &SystemRunner,
        verify: &mount::verify_write_targets,
        is_mountpoint: &health::is_mountpoint,
        usage: &synced_target_usage,
        capacity: &measure_target_capacity,
        index: &index_mounted_targets,
        recovery_os: &record_recovery_os,
        usb_link: &usb_link_on_host,
        expire: &|_, _| {
            ExpireRun::Unavailable("the run was not given its configuration file".into())
        },
        append_line: &append_line_to,
        now: &unix_now,
    };
}

/// Why a backup that was handed no target cannot run.
const NO_TARGETS_MOUNTED: &str =
    "No backup targets are mounted. Connect the DAS enclosure and mount targets before running.";

/// The labels of the configured targets that are mounted now.
fn mounted_target_labels(config: &Config) -> Vec<String> {
    config
        .targets
        .iter()
        .filter(|tgt| health::find_any_mount(&tgt.mount, &tgt.serial, &tgt.role).is_some())
        .map(|tgt| tgt.label.clone())
        .collect()
}

/// The targets a step writes to: `requested`, or — when none are named, as
/// `btrdasd backup send` without `--targets` — every configured target that
/// is mounted. Never "every configured target": an absent one is not part of
/// a run that was not told to use it.
fn step_targets(config: &Config, requested: &[String]) -> Result<Vec<String>, String> {
    if !requested.is_empty() {
        return Ok(requested.to_vec());
    }
    let mounted = mounted_target_labels(config);
    if mounted.is_empty() {
        return Err(NO_TARGETS_MOUNTED.to_string());
    }
    Ok(mounted)
}

/// Say which configured targets a step sends to and which it leaves alone.
fn log_target_scope(config: &Config, targets: &[String], progress: &dyn ProgressCallback) {
    for target in &config.targets {
        let line = if targets.contains(&target.label) {
            format!(
                "Target '{}' at {}: will receive",
                target.label, target.mount
            )
        } else {
            format!(
                "Target '{}' at {}: not part of this run — btrbk is told to leave it alone",
                target.label, target.mount
            )
        };
        progress.on_log(LogLevel::Info, &line);
    }
}

/// btrbk's command-line filter arguments for one step: the sources and targets
/// it may touch, and nothing else.
///
/// `sources` are source labels (empty: every source). `targets` are target
/// labels, or `None` for a step that involves none (`btrdasd backup
/// snapshot`). An empty result means "no filter": the selection is everything
/// `btrbk.conf` declares, so btrbk runs as it always did. A label that is not
/// in the configuration, or a selection that leaves nothing to do, is an `Err`
/// — never an empty filter list, which btrbk reads as everything.
///
/// Why these filters (btrbk 0.32.7, `/usr/bin/btrbk`; the line numbers are its
/// own):
///
/// * Filters are a UNION, applied once to the declarations (6245-6293). One
///   that matches a volume keeps all of it (6249-6251); one that matches a
///   subvolume, or its snapshot path, keeps it with EVERY target (6256-6261,
///   the `next` skips the target loop). So a source filter next to a target
///   filter would re-admit the unticked targets, and a volume path, the old
///   filter, cannot tell two sources on one volume apart.
/// * The one filter that selects a subvolume AND a target is
///   `<target directory>/<snapshot_name>` (6263-6268): the target is kept
///   when a filter matches it or that child, the other targets are aborted
///   `skip_cmdline_filter` (6270), and a subvolume left with no target is
///   aborted too (6274-6277). So there is one filter per (subvolume, target)
///   pair ([`btrbk_conf::declared_pairs`]). An absolute filter must equal the
///   whole path; `*` is its only wildcard (3304-3339, 3342-3387), so one with
///   a `*` is refused rather than widened.
/// * An aborted section is skipped, not failed: only keys starting `abort_`
///   count towards exit 10 (5257-5266), and the 3-argument `ABORTED` the
///   filter uses sets `skip_cmdline_filter` (520-541). The target tree is
///   read through `vinfo_subsection` without its include-aborted flag
///   (3277-3298, 6557-6585), so a filtered-out target is never probed: an
///   unticked ABSENT target cannot abort, where an absent target that is
///   not filtered out aborts there (6564-6566) and ends btrbk with 10.
/// * The snapshot and send loops walk the same non-aborted sections (6871-6872,
///   6966-6967): a subvolume the filter leaves without a target gets NO
///   snapshot either, in `run` and in `snapshot`.
/// * A filter that matches nothing is exit 2 before anything runs (6285-6291),
///   so a filter naming something `btrbk.conf` lacks fails loudly.
///
/// A per-run `btrbk.conf` was the alternative. `render_btrbk_conf` takes its
/// retention baseline from the first primary target and writes the other
/// targets' differences from it (btrbk_conf.rs `primary`), so a config without
/// the primary target renders every other target's retention differently — and
/// `btrbk run` enforces retention. The filters leave the one generated file
/// as it is.
fn btrbk_filters(
    config: &Config,
    sources: Option<&[String]>,
    targets: Option<&[String]>,
    progress: &dyn ProgressCallback,
) -> Result<Vec<String>, String> {
    // `None` is "every source"; a list that was given and is empty is "no
    // source" — refused here so that no caller can turn an empty list into
    // "everything" (bd DAS-Backup-Manager-7tx).
    if sources.is_some_and(<[String]>::is_empty) {
        return Err(nothing_selected("source", "target"));
    }
    if let Some(label) = sources
        .unwrap_or_default()
        .iter()
        .find(|l| !config.sources.iter().any(|s| &s.label == *l))
    {
        return Err(format!("source '{label}' is not in the configuration"));
    }
    if let Some(label) = targets
        .unwrap_or_default()
        .iter()
        .find(|l| !config.targets.iter().any(|t| &t.label == *l))
    {
        return Err(format!("target '{label}' is not in the configuration"));
    }
    let wants_source = |label: &String| sources.is_none_or(|s| s.contains(label));
    let declared = btrbk_conf::declared_pairs(config);
    let selected: Vec<&DeclaredPair<'_>> = declared
        .iter()
        .filter(|p| {
            wants_source(&p.source.label) && targets.is_none_or(|t| t.contains(&p.target.label))
        })
        .collect();
    for source in config.sources.iter().filter(|s| wants_source(&s.label)) {
        let declared_here = declared.iter().any(|p| p.source.label == source.label);
        if declared_here && !selected.iter().any(|p| p.source.label == source.label) {
            progress.on_log(
                LogLevel::Warning,
                &format!(
                    "Source '{}' sends to none of the selected targets — nothing is done for it",
                    source.label
                ),
            );
        }
    }
    if selected.len() == declared.len() {
        return Ok(Vec::new());
    }
    if selected.is_empty() {
        return Err(if targets.is_some() {
            "none of the selected sources sends to a selected target — there is nothing to run"
        } else {
            "none of the selected sources has a subvolume to snapshot"
        }
        .to_string());
    }
    let mut filters: Vec<String> = Vec::new();
    for pair in selected {
        let filter = match targets {
            Some(_) => format!("{}/{}", pair.target_dir(), pair.snapshot_name),
            // btrbk gives `subvolume .` the volume's own path, and a filter
            // matching a volume selects all of it; the path of its snapshots
            // names this one subvolume (bd xtnq).
            None if pair.subvolume.name == crate::adopt::TOP_LEVEL => format!(
                "{}/{}/{}",
                pair.source.volume,
                pair.source.snapshot_dir.trim_end_matches('/'),
                pair.snapshot_name
            ),
            None => format!("{}/{}", pair.source.volume, pair.subvolume.name),
        };
        if !filter.starts_with('/') || filter.contains(['*', '\n']) {
            return Err(format!(
                "'{filter}' cannot be given to btrbk as a filter: it must be an absolute path \
                 without '*'"
            ));
        }
        if !filters.contains(&filter) {
            filters.push(filter);
        }
    }
    Ok(filters)
}

/// The sources a step names: the ones given, or — `None`, "not specified" —
/// every configured source. Never read an empty list as "all": that is what
/// `Some(&[])` is refused for in [`btrbk_filters`].
fn named_sources<'a>(config: &'a Config, sources: Option<&'a [String]>) -> Vec<&'a Source> {
    match sources {
        None => config.sources.iter().collect(),
        Some(labels) => labels
            .iter()
            .filter_map(|label| config.sources.iter().find(|s| &s.label == label))
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Create btrbk snapshots for specified sources.
///
/// Only the subvolumes of the sources named are snapshotted (`None`: every
/// source; `Some` of an empty list: refused) — by subvolume, so two sources on
/// one volume are told apart. No target is selected here, so btrbk still reads
/// every one the file declares.
pub fn create_snapshots(
    config: &Config,
    sources: Option<&[String]>,
    progress: &dyn ProgressCallback,
) -> Result<Option<usize>, Box<dyn std::error::Error>> {
    create_snapshots_with(config, sources, None, progress, &SystemRunner)
}

/// [`create_snapshots`] with every `btrbk` run by `runner`, and — when the run
/// has chosen its targets (`targets`) — confined to the subvolumes that go to
/// them, so an unselected target is not read, let alone written.
fn create_snapshots_with(
    config: &Config,
    sources: Option<&[String]>,
    targets: Option<&[String]>,
    progress: &dyn ProgressCallback,
    runner: &dyn CommandRunner,
) -> Result<Option<usize>, Box<dyn std::error::Error>> {
    let named = named_sources(config, sources);
    progress.on_stage("Creating snapshots", named.len() as u64);

    let filters = btrbk_filters(config, sources, targets, progress)?;
    for src in &named {
        progress.on_log(
            LogLevel::Info,
            &format!("Snapshotting source '{}' at {}", src.label, src.volume),
        );
    }

    let mut cmd = Command::new("btrbk");
    cmd.arg("-c").arg(&config.general.btrbk_conf);

    // btrbk syntax: `btrbk -c <conf> snapshot [<filter>...]`
    // The "snapshot" subcommand must appear exactly once, followed by the
    // filters (see `btrbk_filters`) that limit it to the selection.
    // `--preserve-snapshots`: with it (and the `--preserve-backups` that
    // `snapshot` implies) btrbk reads no target and deletes no snapshot.
    // Without it, a target that is not mounted made btrbk exit 10 after
    // creating every snapshot (bd DAS-Backup-Manager-2ab3). Retention is the
    // `resume` or `run` that sends.
    // `--format=raw`: the transaction log on stdout is machine-readable.
    cmd.arg("--format=raw")
        .arg("--preserve-snapshots")
        .arg("snapshot")
        .args(&filters);

    let (stdout, status) = run_command(&mut cmd, runner, progress)?;

    if !status.success() {
        // Must be an Err, not a Warning. Every caller turns Err into an entry
        // in `errors`, and run_backup derives `success = errors.is_empty()`,
        // so a Warning here left the run reporting SUCCESS to the CLI exit
        // code, the GUI JobFinished flag, the DB history row and the email
        // subject alike. bd DAS-Backup-Manager-nsp (finding #1/#2) — the same
        // shape as bd oi0, where the outcome was decided by whether anything
        // pushed an error and nothing ever did.
        let msg = format!(
            "btrbk snapshot command failed ({}). No snapshots can be assumed created.",
            describe_exit(status)
        );
        progress.on_log(LogLevel::Error, &msg);
        return Err(msg.into());
    }

    // What THIS step created, from btrbk's own transaction log (bd
    // DAS-Backup-Manager-s5jv.6). `list latest` reads every target, so a target
    // that is not mounted made it fail on every standalone run; the log reads
    // none. No finished row is an unknown count, never 0.
    let count = parse_snapshot_transaction_log(&stdout);
    if count.is_none() {
        progress.on_log(
            LogLevel::Warning,
            "btrbk's transaction log has no finished row (btrbk exited 0): \
             the number of snapshots created is unknown",
        );
    }

    for (i, src) in named.iter().enumerate() {
        progress.on_progress(i as u64 + 1, named.len() as u64, &src.label);
    }

    progress.on_log(
        LogLevel::Info,
        &match count {
            Some(n) => format!("Snapshots created: {n}"),
            None => "Snapshots created: unknown".to_string(),
        },
    );
    Ok(count)
}

/// Send snapshots to specified targets via btrbk.
///
/// btrbk is told to send exactly the subvolumes of the sources named (`None`:
/// every source) to exactly the targets named (empty: every one that is
/// mounted) — a target that is not named is not read, so one that is absent
/// does not fail the step; one that IS named and cannot be read still does.
///
/// When `preserve` is true, passes `--preserve` to btrbk so retention cleanup
/// is skipped (no run mode asks for it: `run_pipeline` and the CLI/helper pass
/// false).  When false, btrbk enforces retention policy
/// after sending (deletes old snapshots/backups outside the retention window).
///
/// Returns (snapshots_sent, bytes_sent).
pub fn send_snapshots(
    config: &Config,
    sources: Option<&[String]>,
    targets: &[String],
    preserve: bool,
    progress: &dyn ProgressCallback,
) -> Result<(usize, u64), Box<dyn std::error::Error>> {
    send_snapshots_with(config, sources, targets, preserve, progress, &StepEnv::HOST)
}

/// [`send_snapshots`] in `env`: the targets it will write to are verified
/// first, and it refuses — before any btrbk runs — on one that is not a mount
/// point or not the filesystem it must be (bd DAS-Backup-Manager-7tx).
fn send_snapshots_with(
    config: &Config,
    sources: Option<&[String]>,
    targets: &[String],
    preserve: bool,
    progress: &dyn ProgressCallback,
    env: &StepEnv,
) -> Result<(usize, u64), Box<dyn std::error::Error>> {
    progress.on_stage("Sending snapshots", 1);

    let targets = step_targets(config, targets)?;
    (env.verify)(&config.targets, &targets, progress)?;
    let filters = btrbk_filters(config, sources, Some(&targets), progress)?;
    log_target_scope(config, &targets, progress);

    let mut cmd = Command::new("btrbk");
    if preserve {
        cmd.arg("--preserve");
    }
    cmd.arg("-c").arg(&config.general.btrbk_conf);

    // Use `resume` to handle interrupted transfers gracefully, limited by the
    // filters to the sources and targets selected. btrbk does NOT skip a
    // target it cannot read: it aborts it and exits 10 (btrbk 0.32.7,
    // `exit_status` 5257-5266, target abort 6564-6566), which is why a target
    // that was not selected must not be handed to it at all.
    cmd.arg("resume").args(&filters);

    let mut bytes_sent: u64 = 0;
    let mut stdout_lines = Vec::new();

    let status = stream_command(&mut cmd, env.runner, progress, |line| {
        stdout_lines.push(line.to_string());
        // btrbk marks sends with >>> (incremental) or *** (full), at column 0
        // (its legend lists them indented). The count comes from the listing
        // below; only a size btrbk prints is read here.
        if line.starts_with(">>> ") || line.starts_with("*** ") {
            bytes_sent += parse_btrbk_size_field(line);
        }
        // Parse throughput hints from btrbk progress lines.
        let lower = line.to_lowercase();
        if lower.contains("mib/s") || lower.contains("kib/s") || lower.contains("gib/s") {
            let bytes_per_sec = parse_throughput_line(line);
            if bytes_per_sec > 0 {
                progress.on_throughput(bytes_per_sec);
            }
        }
    })?;

    if !status.success() {
        // Must be an Err, not a Warning. Every caller turns Err into an entry
        // in `errors`, and run_backup derives `success = errors.is_empty()`,
        // so a Warning here left the run reporting SUCCESS to the CLI exit
        // code, the GUI JobFinished flag, the DB history row and the email
        // subject alike. bd DAS-Backup-Manager-nsp (finding #1/#2) — the same
        // shape as bd oi0, where the outcome was decided by whether anything
        // pushed an error and nothing ever did.
        let msg = format!(
            "btrbk resume command failed ({}). The send may be incomplete.",
            describe_exit(status)
        );
        progress.on_log(LogLevel::Error, &msg);
        return Err(msg.into());
    }

    // Count from the machine-readable listing, not the human output.
    let full_output = stdout_lines.join("\n");
    let snapshots_sent = match btrbk_raw_listing(config, &filters, env.runner) {
        Some(raw) => parse_raw_send_count(&raw),
        None => {
            progress.on_log(
                LogLevel::Warning,
                "btrbk --format=raw list latest failed — counts fall back to output markers",
            );
            parse_btrbk_send_count(&full_output)
        }
    };

    progress.on_log(LogLevel::Info, &format!("Snapshots sent: {snapshots_sent}"));
    Ok((snapshots_sent, bytes_sent))
}

/// Count lines matching btrbk's `---` (deleted) marker in output.
fn parse_btrbk_clean_count(output: &str) -> usize {
    output
        .lines()
        .filter(|line| line.trim_start().starts_with("---"))
        .count()
}

/// Run the full btrbk lifecycle: snapshot + send + retention cleanup.
///
/// Uses `btrbk run` which atomically handles all three steps.  This is the
/// Full backup mode — equivalent to what the nightly bash script does. Like
/// [`send_snapshots`], it is limited to the sources and targets named.
///
/// Returns (snapshots_created, snapshots_sent, snapshots_cleaned, bytes_sent).
pub fn run_full_pipeline(
    config: &Config,
    sources: Option<&[String]>,
    targets: &[String],
    progress: &dyn ProgressCallback,
) -> Result<(usize, usize, usize, u64), Box<dyn std::error::Error>> {
    run_full_pipeline_with(config, sources, targets, progress, &StepEnv::HOST)
}

/// [`run_full_pipeline`] in `env`: like [`send_snapshots_with`], it verifies
/// the targets before btrbk runs and refuses on one that fails.
fn run_full_pipeline_with(
    config: &Config,
    sources: Option<&[String]>,
    targets: &[String],
    progress: &dyn ProgressCallback,
    env: &StepEnv,
) -> Result<(usize, usize, usize, u64), Box<dyn std::error::Error>> {
    progress.on_stage("Full backup (snapshot + send + cleanup)", 1);

    let targets = step_targets(config, targets)?;
    (env.verify)(&config.targets, &targets, progress)?;
    let filters = btrbk_filters(config, sources, Some(&targets), progress)?;
    for src in named_sources(config, sources) {
        progress.on_log(
            LogLevel::Info,
            &format!("Source '{}' at {}", src.label, src.volume),
        );
    }
    log_target_scope(config, &targets, progress);

    let mut cmd = Command::new("btrbk");
    cmd.arg("-c").arg(&config.general.btrbk_conf);
    cmd.arg("run").args(&filters);

    let mut bytes_sent: u64 = 0;
    let mut stdout_lines = Vec::new();

    let status = stream_command(&mut cmd, env.runner, progress, |line| {
        stdout_lines.push(line.to_string());
        // The counts come from the listing below; only a size btrbk prints on
        // a send line is read here, at column 0 (its legend is indented).
        if line.starts_with(">>> ") || line.starts_with("*** ") {
            bytes_sent += parse_btrbk_size_field(line);
        }
        let lower = line.to_lowercase();
        if lower.contains("mib/s") || lower.contains("kib/s") || lower.contains("gib/s") {
            let bytes_per_sec = parse_throughput_line(line);
            if bytes_per_sec > 0 {
                progress.on_throughput(bytes_per_sec);
            }
        }
    })?;

    if !status.success() {
        // Must be an Err, not a Warning. Every caller turns Err into an entry
        // in `errors`, and run_backup derives `success = errors.is_empty()`,
        // so a Warning here left the run reporting SUCCESS to the CLI exit
        // code, the GUI JobFinished flag, the DB history row and the email
        // subject alike. bd DAS-Backup-Manager-nsp (finding #1/#2) — the same
        // shape as bd oi0, where the outcome was decided by whether anything
        // pushed an error and nothing ever did.
        let msg = format!(
            "btrbk run command failed ({}). The backup may be incomplete.",
            describe_exit(status)
        );
        progress.on_log(LogLevel::Error, &msg);
        return Err(msg.into());
    }

    // Re-count from accumulated output for accuracy.
    let full_output = stdout_lines.join("\n");

    progress.on_log(
        LogLevel::Debug,
        &format!(
            "run_full_pipeline: captured {} stdout lines",
            stdout_lines.len()
        ),
    );

    let (snapshots_created, snapshots_sent) = match btrbk_raw_listing(config, &filters, env.runner)
    {
        Some(raw) => (parse_raw_snapshot_count(&raw), parse_raw_send_count(&raw)),
        None => {
            progress.on_log(
                LogLevel::Warning,
                "btrbk --format=raw list latest failed — counts fall back to output markers",
            );
            (
                parse_btrbk_snapshot_count(&full_output),
                parse_btrbk_send_count(&full_output),
            )
        }
    };
    // No raw equivalent exists for deletions, so this one still reads markers.
    // Same caveat as above: if btrbk restyles its `---` lines this silently
    // returns 0. Tracked with the rest of 06p.
    let snapshots_cleaned = parse_btrbk_clean_count(&full_output);

    progress.on_log(
        LogLevel::Info,
        &format!(
            "Full backup: {} created, {} sent, {} cleaned up",
            snapshots_created, snapshots_sent, snapshots_cleaned,
        ),
    );

    Ok((
        snapshots_created,
        snapshots_sent,
        snapshots_cleaned,
        bytes_sent,
    ))
}

/// Parse a throughput value (e.g. "22.3 MiB/s") from a btrbk output line.
/// Returns bytes per second, or 0 if not parseable.
fn parse_throughput_line(line: &str) -> u64 {
    // Walk tokens looking for a number followed by a unit.
    let tokens: Vec<&str> = line.split_whitespace().collect();
    for (i, token) in tokens.iter().enumerate() {
        let unit = match tokens.get(i + 1).copied() {
            Some(u) => u,
            None => {
                // Unit might be glued: "22.3MiB/s"
                if let Some(v) = parse_glued_throughput(token) {
                    return v;
                }
                continue;
            }
        };
        if let Ok(val) = token.parse::<f64>() {
            let multiplier: u64 = match unit.to_uppercase().as_str() {
                "GIB/S" | "GB/S" => 1_073_741_824,
                "MIB/S" | "MB/S" => 1_048_576,
                "KIB/S" | "KB/S" => 1_024,
                "B/S" => 1,
                _ => continue,
            };
            return (val * multiplier as f64) as u64;
        }
    }
    0
}

/// Parse a glued token like "22.3MiB/s" into bytes/sec.
fn parse_glued_throughput(token: &str) -> Option<u64> {
    let upper = token.to_uppercase();
    let (val_str, mult) = if let Some(s) = upper.strip_suffix("GIB/S") {
        (s, 1_073_741_824u64)
    } else if let Some(s) = upper.strip_suffix("GB/S") {
        (s, 1_000_000_000u64)
    } else if let Some(s) = upper.strip_suffix("MIB/S") {
        (s, 1_048_576u64)
    } else if let Some(s) = upper.strip_suffix("MB/S") {
        (s, 1_000_000u64)
    } else if let Some(s) = upper.strip_suffix("KIB/S") {
        (s, 1_024u64)
    } else if let Some(s) = upper.strip_suffix("KB/S") {
        (s, 1_000u64)
    } else {
        let s = upper.strip_suffix("B/S")?;
        (s, 1u64)
    };
    val_str
        .parse::<f64>()
        .ok()
        .map(|v| (v * mult as f64) as u64)
}

// sync_esp() removed 2026-04-12 — see .claude/rules/esp-safety.md.

/// Best-effort parse of a size from a btrbk `>>>` or `***` output line.
///
/// btrbk v0.32 does NOT include size info in these lines (just paths).
/// This parser is kept as a secondary source in case future btrbk versions
/// add parenthetical sizes like `(incremental, 45.3 MiB)`.  The primary
/// bytes_sent measurement uses target disk usage delta instead.
///
/// Returns the size in bytes, or 0 if not parseable.
fn parse_btrbk_size_field(line: &str) -> u64 {
    // Look for a parenthetical at the end containing a size.
    // `get` is None for a `)` before the last `(`: no parenthetical, no size.
    let paren_content = match (line.rfind('('), line.rfind(')')) {
        (Some(open), Some(close)) => match line.get(open + 1..close) {
            Some(inside) => inside,
            None => return 0,
        },
        _ => return 0,
    };
    // Split on comma — size is usually the last segment: "incremental, 45.3 MiB"
    for segment in paren_content.rsplit(',') {
        let seg = segment.trim();
        let tokens: Vec<&str> = seg.split_whitespace().collect();
        if tokens.len() == 2
            && let Ok(val) = tokens[0].parse::<f64>()
        {
            let multiplier: u64 = match tokens[1].to_uppercase().as_str() {
                "TIB" | "TB" => 1_099_511_627_776,
                "GIB" | "GB" => 1_073_741_824,
                "MIB" | "MB" => 1_048_576,
                "KIB" | "KB" => 1_024,
                "B" => 1,
                _ => continue,
            };
            return (val * multiplier as f64) as u64;
        }
    }
    0
}

/// Force filesystem sync on all mounted backup targets so `statvfs` returns
/// up-to-date space accounting. BTRFS defers transaction commits, so without
/// an explicit sync after `btrfs receive`, the available-blocks counter can
/// remain stale for several seconds.
fn sync_targets(config: &Config) {
    for tgt in &config.targets {
        if let Some(path) = health::find_any_mount(&tgt.mount, &tgt.serial, &tgt.role) {
            // syncfs(2) syncs the filesystem containing the given fd.
            if let Ok(file) = std::fs::File::open(&path) {
                use std::os::unix::io::AsRawFd;
                unsafe {
                    libc::syncfs(file.as_raw_fd());
                }
            }
        }
    }
}

/// Bytes in use on each mounted target, after forcing their pending
/// transactions out ([`sync_targets`]) so the reading is not stale.
fn synced_target_usage(config: &Config, progress: &dyn ProgressCallback) -> TargetUsage {
    sync_targets(config);
    measure_target_usage(config, progress)
}

/// Bytes in use on a filesystem from its `statvfs` block counts: the blocks it
/// has less the blocks left for unprivileged users, times the block size.
fn used_bytes(blocks: u64, available_blocks: u64, block_size: u64) -> u64 {
    (blocks * block_size).saturating_sub(available_blocks * block_size)
}

/// Measure the used bytes on each mounted backup target.
///
/// Uses `statvfs(2)` to read filesystem usage directly (no child process).
/// Used to calculate bytes_sent as the growth between before/after a backup,
/// since btrbk doesn't report transfer sizes in its output. A target that is
/// not mounted is left out; one that is and cannot be read is `None`.
fn measure_target_usage(config: &Config, progress: &dyn ProgressCallback) -> TargetUsage {
    config
        .targets
        .iter()
        .filter_map(|tgt| {
            let path = health::find_any_mount(&tgt.mount, &tgt.serial, &tgt.role);
            let path = match path {
                Some(p) => p,
                None => {
                    progress.on_log(
                        LogLevel::Warning,
                        &format!(
                            "measure_target_usage: target '{}' not mounted (configured: {})",
                            tgt.label, tgt.mount
                        ),
                    );
                    return None;
                }
            };
            let label = tgt.label.clone();
            let Ok(c_path) = std::ffi::CString::new(path.clone()) else {
                return Some((label, None));
            };
            let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
            if rc != 0 {
                progress.on_log(
                    LogLevel::Warning,
                    &format!(
                        "measure_target_usage: statvfs failed for '{}' at {path}",
                        tgt.label
                    ),
                );
                return Some((label, None));
            }
            let used = used_bytes(stat.f_blocks, stat.f_bavail, stat.f_frsize);
            progress.on_log(
                LogLevel::Debug,
                &format!(
                    "measure_target_usage: '{}' at {path}: used={used}",
                    tgt.label
                ),
            );
            Some((label, Some(used)))
        })
        .collect()
}

/// Each mounted target's capacity, `statvfs(2)`'s blocks times the block
/// size (the same reading [`measure_target_usage`] takes its used bytes
/// from, so the two fields of a `growth.log` line agree). A target not
/// mounted is left out; one that cannot be read, or reads 0, is `None`.
fn measure_target_capacity(config: &Config) -> TargetUsage {
    config
        .targets
        .iter()
        .filter_map(|tgt| {
            let path = health::find_any_mount(&tgt.mount, &tgt.serial, &tgt.role)?;
            let total = std::ffi::CString::new(path).ok().and_then(|c_path| {
                let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
                // SAFETY: `c_path` is NUL-terminated and `stat` is a properly
                // allocated libc::statvfs.
                let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
                (rc == 0)
                    .then(|| stat.f_blocks.saturating_mul(stat.f_frsize))
                    .filter(|&t| t > 0)
            });
            Some((tgt.label.clone(), total))
        })
        .collect()
}

/// One boot subvolume of the boot step: what `[boot].subvolumes` names, the
/// snapshot name `btrbk.conf` gives it (`None` = absent there, never guessed)
/// and the target subdirectories its snapshots land in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootPlanItem {
    pub subvol: String,
    pub snapshot_name: Option<String>,
    pub subdirs: Vec<String>,
}

/// Whether `ts` is btrbk's `timestamp_format long` suffix: 8 digits, `T`,
/// 4 digits, optionally `_` and a collision number. ASCII only.
fn is_btrbk_timestamp(ts: &str) -> bool {
    let (stamp, collision) = match ts.split_once('_') {
        Some((s, n)) => (s, Some(n)),
        None => (ts, None),
    };
    let b = stamp.as_bytes();
    b.len() == 13
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..].iter().all(u8::is_ascii_digit)
        && collision.is_none_or(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

/// `btrfs subvolume list <mount>`. Could not run, or a nonzero exit, is an
/// error carrying stderr: an unreadable target is never an empty listing
/// (fail-silent rule 6).
fn subvolume_listing(runner: &dyn CommandRunner, mount: &str) -> Result<String, String> {
    let output = runner
        .output(Command::new("btrfs").args(["subvolume", "list", mount]))
        .map_err(|e| format!("btrfs could not be run: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "btrfs subvolume list {mount}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The path of a `btrfs subvolume list` line: its last whitespace-delimited
/// field, trailing whitespace (a CR included) ignored. ASCII whitespace only —
/// space, tab, LF, VT, FF, CR — as the script's `[[:space:]]` under `LC_ALL=C`
/// reads it (bd azvo).
fn listing_path(line: &str) -> Option<&str> {
    line.rsplit([' ', '\t', '\n', '\x0B', '\x0C', '\r'])
        .find(|field| !field.is_empty())
}

/// The snapshot-match rule, pinned by `tests/fixtures/boot-subvol-listing.txt`
/// (which the bash suite reads too). A path matches when it is
/// `<subdir>/<snap_name>.<TS>` with `TS` a btrbk timestamp, so `root-root.*`,
/// `root-.latest`, `root-.<TS>.new` and `nvmeX/…` do not. The newest match has
/// the greatest `TS` (bytewise), ties broken by the greater full path: the
/// path alone would pick by subdirectory name.
fn latest_matching_snapshot<'a>(
    listing: &'a str,
    subdirs: &[String],
    snap_name: &str,
) -> Option<&'a str> {
    let prefixes: Vec<String> = subdirs
        .iter()
        .map(|d| format!("{}/{snap_name}.", d.trim_matches('/')))
        .collect();
    listing
        .lines()
        .filter_map(listing_path)
        .filter_map(|path| {
            prefixes
                .iter()
                .find_map(|p| path.strip_prefix(p.as_str()))
                .filter(|ts| is_btrbk_timestamp(ts))
                .map(|ts| (ts, path))
        })
        .max()
        .map(|(_, path)| path)
}

/// The boot subvolumes `[boot].subvolumes` names, each with the snapshot name
/// `btrbk.conf` gives it and the target subdirectories its snapshots land in.
/// What both `archive_boot` and `backup-run.sh` (through `backup boot-plan`)
/// act on, so the names are derived in one place (bd dtm).
pub fn boot_plan(config: &Config) -> Result<Vec<BootPlanItem>, String> {
    // The boot step's input is checked where it is read: `Config::load` does
    // not run `validate`, and this is reached by `backup boot-plan` (so by the
    // script) and by `archive_boot_with`, before any btrfs call.
    let bad = config.boot_input_errors();
    if !bad.is_empty() {
        return Err(format!(
            "Boot step refused, nothing touched: {}",
            bad.join("; ")
        ));
    }
    let conf = Path::new(&config.general.btrbk_conf);
    let names = crate::forget::live_subvol_snapshot_names(conf).map_err(|e| {
        format!(
            "Cannot read {} ({e}) — no boot subvolume is touched rather than a snapshot name guessed",
            conf.display()
        )
    })?;
    Ok(config
        .boot
        .subvolumes
        .iter()
        .map(|subvol| BootPlanItem {
            subvol: subvol.clone(),
            snapshot_name: names.get(subvol.as_str()).cloned(),
            subdirs: subdirs_for_subvol(config, subvol)
                .into_iter()
                .map(|d| d.trim_matches('/').to_string())
                .collect(),
        })
        .collect())
}

/// The one `subvol<TAB>snapshot_name<TAB>subdirs` line `backup boot-plan` prints
/// for `item` (`-` for an absent name or no subdirectories), or the reason
/// `backup-run.sh` could not parse it back (bd aiqp). The producer refuses
/// rather than print a line the consumer would misread: every refusal names
/// the subvolume and the field.
pub fn boot_plan_line(item: &BootPlanItem) -> Result<String, String> {
    let refuse = |field: &str, why: &str| -> Result<String, String> {
        Err(format!(
            "boot subvolume {:?}: {field} {why}, which cannot be passed to backup-run.sh",
            item.subvol
        ))
    };
    let has_ws = |f: &str| f.chars().any(char::is_whitespace);
    if item.subvol.is_empty() {
        return refuse("subvolume name", "is empty");
    }
    if item.subvol.contains('/') {
        return refuse("subvolume name", "contains a slash");
    }
    if has_ws(&item.subvol) {
        return refuse(
            "subvolume name",
            "contains a tab, newline or other whitespace",
        );
    }
    let name = match item.snapshot_name.as_deref() {
        None => "-",
        Some("") => return refuse("snapshot_name", "is empty"),
        Some("-") => return refuse("snapshot_name", "is '-', ambiguous with an absent name"),
        Some(n) if has_ws(n) => {
            return refuse(
                "snapshot_name",
                "contains a tab, newline or other whitespace",
            );
        }
        Some(n) => n,
    };
    for d in &item.subdirs {
        if d.is_empty() {
            return refuse(
                "target subdirectory",
                "is empty (a bare '/' trims to nothing)",
            );
        }
        if d == "-" {
            return refuse("target subdirectory", "is '-', ambiguous with none");
        }
        if d.contains(',') {
            return refuse("target subdirectory", "contains a comma");
        }
        if has_ws(d) {
            return refuse(
                "target subdirectory",
                "contains a tab, newline or other whitespace",
            );
        }
    }
    let dirs = if item.subdirs.is_empty() {
        "-".to_string()
    } else {
        item.subdirs.join(",")
    };
    Ok(format!("{}\t{name}\t{dirs}", item.subvol))
}

/// The target directory a given boot subvolume's snapshots live under: the
/// directory btrbk writes for the source listing it
/// ([`btrbk_conf::source_subdir`] — the first `target_subdirs` entry, else the
/// source label). It is searched on every non-mirror target, whatever the
/// source's `target_labels` (a target it does not send to holds no series). A
/// later entry is never searched: btrbk does not write there, so a snapshot
/// found there is an old series, never the one to rebuild `@` from
/// (bd DAS-Backup-Manager-5237.11). One source lists a boot subvolume:
/// [`Config::boot_input_errors`] refuses a second, so this never joins two
/// volumes' series (bd DAS-Backup-Manager-5237.12). Empty only when no source
/// lists the subvolume.
fn subdirs_for_subvol(config: &Config, subvol: &str) -> Vec<String> {
    let mut dirs: Vec<String> = config
        .sources
        .iter()
        .filter(|s| s.subvolumes.iter().any(|sv| sv.name == subvol))
        .map(|s| btrbk_conf::source_subdir(s).to_string())
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Run a `btrfs` subcommand through `runner`, returning whether it succeeded.
fn btrfs_ok(runner: &dyn CommandRunner, args: &[&str]) -> std::io::Result<bool> {
    Ok(runner
        .output(Command::new("btrfs").args(args))?
        .status
        .success())
}

/// [`btrfs_ok`] for the boot step: a `btrfs` that cannot be run at all is a
/// recorded failure (`None`), never a quiet "no".
fn btrfs_step(
    runner: &dyn CommandRunner,
    args: &[&str],
    out: &mut BootOutcome,
    progress: &dyn ProgressCallback,
) -> Option<bool> {
    match btrfs_ok(runner, args) {
        Ok(ok) => Some(ok),
        Err(e) => {
            out.fail(progress, format!("btrfs could not be run: {e}"));
            None
        }
    }
}

/// What is at a path, for a decision to create, archive, delete or build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathState {
    Absent,
    /// Something is there that is not a symbolic link.
    Present,
    /// A symbolic link, dangling or not. Never followed: a link at a live
    /// path is not a subvolume, and `try_exists` read a dangling one as
    /// absent (bd DAS-Backup-Manager-azvo).
    Symlink,
}

/// What `path` is, by `symlink_metadata` (the link itself, never its target).
/// A stat that fails is not "absent": that reading sends a delete path down
/// the wrong branch (a snapshot nested in a stale `.new`, then live replaced
/// by it). Only "no such file or directory" is [`PathState::Absent`]; anything
/// else is a recorded failure (`None`) and the caller stops.
fn path_state_or_fail(
    path: &str,
    out: &mut BootOutcome,
    progress: &dyn ProgressCallback,
) -> Option<PathState> {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() => Some(PathState::Symlink),
        Ok(_) => Some(PathState::Present),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(PathState::Absent),
        Err(e) => {
            out.fail(
                progress,
                format!("Cannot tell whether {path} exists ({e}) — leaving it untouched"),
            );
            None
        }
    }
}

/// Create or replace the boot subvolumes on backup targets from the newest
/// received snapshot, as `update_boot_subvolumes()` in `scripts/backup-run.sh`
/// does, and with the same classification (`.claude/rules/backup.md`
/// §Boot Subvolume Archival). This entry point (`backup boot-archive`, the
/// GUI's Boot Archive) replaces: archive the live one, then swap in the new.
///
/// **The ordering is the safety property**: locate the replacement and build
/// it alongside the live subvolume BEFORE removing the live one, so no failure
/// path can leave `@` absent. Until 0.7.20.0 the order was archive -> delete ->
/// look up -> recreate, which destroyed the live subvolume whenever the lookup
/// failed — and for `@` the lookup could never succeed, so every Rust-path run
/// on a primary target left the mount without a bootable `@` (bd
/// DAS-Backup-Manager-5ig).
///
/// Every target it will write under is verified first, and it refuses — nothing
/// written — on one whose mount point is a bare directory or holds another
/// filesystem (bd DAS-Backup-Manager-7tx, 9on): [`mount::verify_write_targets`]
/// reads each `target.mount` as the root filesystem's own directory if nothing
/// is mounted there, and the snapshots, deletions and renames below would land
/// on it. A target whose mount point does not exist is not written and is left
/// alone, as `backup-run.sh` leaves an absent target.
pub fn archive_boot(config: &Config, progress: &dyn ProgressCallback) -> BootStep {
    archive_boot_with(config, None, true, progress, &StepEnv::HOST)
}

/// [`archive_boot`] in `env`, for the targets `selected` (`None`: every one).
/// `replace` is a full run: an existing boot subvolume is archived and
/// replaced; without it an existing one is skipped and only a missing one is
/// created. Never returns [`BootStep::NotSelected`].
fn archive_boot_with(
    config: &Config,
    selected: Option<&[String]>,
    replace: bool,
    progress: &dyn ProgressCallback,
    env: &StepEnv,
) -> BootStep {
    if !config.boot.enabled {
        progress.on_log(
            LogLevel::Info,
            "Boot subvolumes: disabled in config ([boot] enabled = false)",
        );
        return BootStep::DisabledInConfig;
    }
    let mut out = BootOutcome::default();
    if config.targets.is_empty() {
        out.warn(
            progress,
            "No backup targets configured — no boot subvolume updated".into(),
        );
        return BootStep::Ran(out);
    }

    // Whether each selected target's mount point exists, mirrors included. A
    // stat that fails is not "absent" (`.claude/rules/backup.md` §Boot Subvolume
    // Archival: mount state that cannot be told fails the whole step): it is a
    // recorded failure and no btrfs call is made.
    let is_selected = |t: &Target| selected.is_none_or(|labels| labels.contains(&t.label));
    let mut mount_exists: std::collections::HashMap<&str, bool> = std::collections::HashMap::new();
    for t in config.targets.iter().filter(|t| is_selected(t)) {
        match Path::new(&t.mount).try_exists() {
            Ok(present) => {
                mount_exists.insert(t.label.as_str(), present);
            }
            Err(e) => {
                out.fail(
                    progress,
                    format!(
                        "Boot subvolumes not updated: cannot tell whether {} is mounted ({e})",
                        t.mount
                    ),
                );
                return BootStep::Ran(out);
            }
        }
    }
    // The targets written under: selected, not a mirror (those carry their own
    // OS and are skipped below), and with a mount point that exists. One that
    // exists must be the filesystem it should be.
    let writes: Vec<String> = config
        .targets
        .iter()
        .filter(|t| {
            t.role != TargetRole::Mirror && mount_exists.get(t.label.as_str()) == Some(&true)
        })
        .map(|t| t.label.clone())
        .collect();
    if let Err(e) = (env.verify)(&config.targets, &writes, progress) {
        out.fail(progress, format!("Boot subvolumes not updated: {e}"));
        return BootStep::Ran(out);
    }

    // Snapshot names come from the file btrbk itself reads. If it cannot be
    // read we do nothing at all rather than fall back to a guess: a wrong name
    // here is what used to cost the live subvolume.
    let plan = match boot_plan(config) {
        Ok(plan) => plan,
        Err(e) => {
            out.fail(progress, e);
            return BootStep::Ran(out);
        }
    };

    let ts = format_timestamp();
    let targets: Vec<&Target> = config.targets.iter().filter(|t| is_selected(t)).collect();
    progress.on_stage("Boot subvolumes", targets.len() as u64);
    for (i, target) in targets.iter().enumerate() {
        progress.on_progress(
            i as u64,
            targets.len() as u64,
            &format!("Boot subvolumes on {}", target.label),
        );
        // Mirror targets carry a genuinely independent OS install in their own
        // @/@home — never archive-then-replace it with a host snapshot. Mirrors
        // still receive ordinary btrbk send/receive; only this step skips
        // them. Wording matches update_boot_subvolumes() in
        // scripts/backup-run.sh (bd DAS-Backup-Manager-am1).
        if target.role == TargetRole::Mirror {
            // Counted as skipped only when mounted, as the script counts it.
            if mount_exists.get(target.label.as_str()) == Some(&true) {
                progress.on_log(
                    LogLevel::Info,
                    &format!("[{}] Skipping mirror target (independent OS)", target.mount),
                );
                out.skipped += 1;
            } else {
                progress.on_log(
                    LogLevel::Info,
                    &format!(
                        "[{}] Not mounted — mirror target left alone (independent OS)",
                        target.mount
                    ),
                );
            }
            continue;
        }
        // Only a target verified above is written: one that is selected but
        // has no mount point was not verified, and is left alone rather than
        // trusted to fail later on a `btrfs` call (review M6).
        if !writes.contains(&target.label) {
            progress.on_log(
                LogLevel::Info,
                &format!(
                    "[{}] Not mounted — boot subvolumes not updated on '{}'",
                    target.mount, target.label
                ),
            );
            continue;
        }
        // An unreadable target is never "no snapshots" (fail-silent rule 6).
        let listing = match subvolume_listing(env.runner, &target.mount) {
            Ok(listing) => listing,
            Err(e) => {
                out.fail(
                    progress,
                    format!(
                        "[{}] Could not list subvolumes ({e}) — refusing to read an unreadable \
                         target as 'no snapshots'",
                        target.label
                    ),
                );
                continue;
            }
        };
        for item in &plan {
            let run = BootRun {
                runner: env.runner,
                btrbk_conf: &config.general.btrbk_conf,
                replace,
                ts: &ts,
            };
            update_boot_subvol(&run, target, item, &listing, &mut out, progress);
        }
    }
    progress.on_progress(
        targets.len() as u64,
        targets.len() as u64,
        "Boot subvolumes done",
    );
    BootStep::Ran(out)
}

/// What one boot-step pass shares across its targets and subvolumes.
struct BootRun<'a> {
    runner: &'a dyn CommandRunner,
    btrbk_conf: &'a str,
    /// A full run: archive and replace an existing boot subvolume.
    replace: bool,
    ts: &'a str,
}

/// One boot subvolume on one (mounted, verified, listed) target. Classifies
/// as `.claude/rules/backup.md` §Boot Subvolume Archival says (table in
/// `.claude/docs/rules-reference/backup.md`, same heading); every failure
/// stops this subvolume and leaves the live one as it was (until the delete,
/// which is only reached once its replacement exists beside it).
fn update_boot_subvol(
    run: &BootRun,
    target: &Target,
    item: &BootPlanItem,
    listing: &str,
    out: &mut BootOutcome,
    progress: &dyn ProgressCallback,
) {
    let (label, tgt_mount, subvol) = (&target.label, &target.mount, &item.subvol);
    let Some(snap_name) = &item.snapshot_name else {
        out.warn(
            progress,
            format!(
                "[{label}] {subvol} has no snapshot_name in {} — leaving it untouched",
                run.btrbk_conf
            ),
        );
        return;
    };
    if item.subdirs.is_empty() {
        out.warn(
            progress,
            format!("[{label}] No source lists {subvol} — leaving it untouched"),
        );
        return;
    }
    let Some(latest) = latest_matching_snapshot(listing, &item.subdirs, snap_name) else {
        out.warn(
            progress,
            format!("[{label}] No btrbk snapshot named '{snap_name}' — leaving {subvol} untouched"),
        );
        return;
    };
    let latest_path = format!("{tgt_mount}/{latest}");
    let live = format!("{tgt_mount}/{subvol}");
    let Some(live_state) = path_state_or_fail(&live, out, progress) else {
        return;
    };
    // A symbolic link at the live path is neither a subvolume to archive nor
    // an absence to create into (a snapshot written there would go through
    // it): a failure for this subvolume, in either mode (bd azvo).
    if live_state == PathState::Symlink {
        out.fail(
            progress,
            format!(
                "[{label}] {live} is a symbolic link, not a subvolume — leaving {subvol} untouched"
            ),
        );
        return;
    }
    let live_exists = live_state == PathState::Present;

    if live_exists && !run.replace {
        progress.on_log(
            LogLevel::Info,
            &format!("[{label}] {subvol} exists, skipping (a full run replaces it)"),
        );
        out.skipped += 1;
        return;
    }

    // Absent, in either mode: create it from the newest snapshot. Nothing is
    // there to lose.
    if !live_exists {
        match btrfs_step(
            run.runner,
            &["subvolume", "snapshot", &latest_path, &live],
            out,
            progress,
        ) {
            None => {}
            Some(true) => {
                progress.on_log(LogLevel::Info, &format!("Created {live} from {latest}"));
                out.updated += 1;
            }
            Some(false) => out.fail(progress, format!("Failed to create {live} from {latest}")),
        }
        return;
    }

    // Full run, live subvolume present: archive -> clear stale staging ->
    // build staging -> delete live -> rename.
    let staging = format!("{live}.new");
    let archive_name = format!("{subvol}.archive.{}", run.ts);
    let archive_path = format!("{tgt_mount}/{archive_name}");

    // Every existence check comes before the first mutation.
    let Some(staging_state) = path_state_or_fail(&staging, out, progress) else {
        return;
    };
    // `btrfs subvolume delete` resolves a link, so a symbolic link at the
    // staging path would have step 2 delete whatever it points at: a FAIL
    // before the first write, as at the live path.
    if staging_state == PathState::Symlink {
        out.fail(
            progress,
            format!(
                "[{label}] {staging} is a symbolic link, not a staging subvolume — leaving {subvol} untouched"
            ),
        );
        return;
    }
    let staging_exists = staging_state != PathState::Absent;
    // `btrfs subvolume snapshot -r <live> <existing directory>` does not
    // refuse: it nests the snapshot inside that directory and reports
    // success. So the archive destination must be absent (bd tens).
    match path_state_or_fail(&archive_path, out, progress) {
        None => return,
        Some(PathState::Absent) => {}
        Some(_) => {
            out.fail(
                progress,
                format!(
                    "[{label}] archive destination {archive_path} already exists — leaving {subvol} untouched"
                ),
            );
            return;
        }
    }

    // Step 1: archive the outgoing subvolume read-only.
    match btrfs_step(
        run.runner,
        &["subvolume", "snapshot", "-r", &live, &archive_path],
        out,
        progress,
    ) {
        None => return,
        Some(false) => {
            out.fail(
                progress,
                format!("Failed to archive {live} -> {archive_path}"),
            );
            return;
        }
        Some(true) => progress.on_log(
            LogLevel::Info,
            &format!("Archived {live} -> {archive_path}"),
        ),
    }

    // Step 2: clear any staging subvolume left by an interrupted run.
    if staging_exists {
        match btrfs_step(
            run.runner,
            &["subvolume", "delete", &staging],
            out,
            progress,
        ) {
            None => return,
            Some(false) => {
                out.fail(
                    progress,
                    format!("Stale {staging} could not be removed — leaving {subvol} untouched"),
                );
                return;
            }
            Some(true) => {}
        }
    }

    // Step 3: build the replacement ALONGSIDE the live subvolume.
    match btrfs_step(
        run.runner,
        &["subvolume", "snapshot", &latest_path, &staging],
        out,
        progress,
    ) {
        None => return,
        Some(false) => {
            out.fail(
                progress,
                format!("Failed to create {staging} from {latest} — leaving {subvol} untouched"),
            );
            return;
        }
        Some(true) => {}
    }

    // Step 4: only now remove the live subvolume.
    match btrfs_step(run.runner, &["subvolume", "delete", &live], out, progress) {
        None => return,
        Some(false) => {
            out.fail(
                progress,
                format!("Failed to delete {live} — discarding {staging}"),
            );
            if !matches!(
                btrfs_ok(run.runner, &["subvolume", "delete", &staging]),
                Ok(true)
            ) {
                progress.on_log(
                    LogLevel::Warning,
                    &format!("[{label}] {staging} could not be discarded — remove it by hand"),
                );
            }
            return;
        }
        Some(true) => {}
    }

    // Step 5: swap the replacement into place.
    if let Err(e) = std::fs::rename(&staging, &live) {
        out.fail(
            progress,
            format!(
                "Renamed nothing: {staging} -> {live} failed ({e}). \
                 The archive {archive_name} on {tgt_mount} holds the previous contents."
            ),
        );
        return;
    }
    progress.on_log(
        LogLevel::Info,
        &format!("Recreated {live} from {latest} (archived old {subvol} -> {archive_name})"),
    );
    out.updated += 1;
}

/// What the subvolume sync at the start of a backup run found, as the run
/// report shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSection {
    /// The "SUBVOLUME SYNC" section of the run report.
    pub report: String,
    /// Whether the run must end as failed on its account.
    pub failed: bool,
    /// The subvolume coverage check the sync made; `None` when the sync
    /// could not run, which reports as not checked (a WARN). It never fails
    /// the run (bd DAS-Backup-Manager-sp78.1).
    pub coverage: Option<crate::coverage::CoverageOutcome>,
}

/// The first step of every backup, whoever starts it: bring `config.toml` and
/// `btrbk.conf` into line with the subvolumes on the (already mounted)
/// sources, then reload the config sync may have rewritten. Every backup job
/// (`run_backup_job`, behind `btrdasd backup run` and the GUI) calls this, so
/// no route into a backup skips sync (spec §5.2). A failed sync does not stop
/// the run — the subvolumes already configured must still be backed up — but
/// it is logged at error level and the run ends failed.
///
/// Nor does a config that cannot be reloaded after sync: the run goes on
/// with `before`, the config it loaded before sync, and the section says so
/// and is failed — as `backup-run.sh` continues with its existing config
/// and records the sync as FAIL. It used to abort the Rust/GUI run before
/// anything was recorded (bd DAS-Backup-Manager-h4t).
///
/// The sync makes the subvolume coverage check (`coverage`: a backup run
/// records it, a manual step only compares). A coverage warning is logged at
/// warning level and never fails the run; the section carries it to the
/// report. A config that cannot be reloaded leaves the coverage as the sync
/// found it: it compared against `config.toml` as written on disk, which is
/// what `btrbk.conf` runs.
#[allow(clippy::too_many_arguments)]
pub fn sync_before_backup(
    config_path: &Path,
    before: &Config,
    dry_run: bool,
    today: &str,
    runner: &dyn crate::fsutil::CommandRunner,
    is_mountpoint: &dyn Fn(&Path) -> bool,
    coverage: crate::adopt::CoverageMode<'_>,
    progress: &dyn ProgressCallback,
) -> (Config, SyncSection) {
    let mut section = match crate::adopt::sync_subvolumes(
        config_path,
        dry_run,
        today,
        runner,
        is_mountpoint,
        coverage,
    ) {
        Ok(outcome) => SyncSection {
            report: crate::adopt::format_sync_report(&outcome, dry_run),
            failed: outcome.failed(),
            coverage: outcome.coverage,
        },
        Err(e) => SyncSection {
            report: format!("SUBVOLUME SYNC\n  SYNC COULD NOT RUN: {e}\n"),
            failed: true,
            coverage: None,
        },
    };
    let config = match Config::load(config_path) {
        Ok(config) => config,
        Err(e) => {
            section.report.push_str(&format!(
                "  CONFIG NOT RELOADED after sync ({}: {e}) — this run uses the config \
                 loaded before sync\n",
                config_path.display()
            ));
            section.failed = true;
            before.clone()
        }
    };
    let level = if section.failed {
        LogLevel::Error
    } else if crate::coverage::has_warnings_or_missing(section.coverage.as_ref()) {
        LogLevel::Warning
    } else {
        LogLevel::Info
    };
    for line in section.report.lines() {
        progress.on_log(level, line);
    }
    (config, section)
}

/// The first step of `btrdasd backup snapshot` and `send` (CLI and helper), as
/// [`sync_before_backup`] is of `run`: `btrbk.conf` is brought into line with
/// `config.toml` and the sources, and the config sync wrote is returned. A step
/// that selects everything passes btrbk no filter at all, so it trusts
/// `btrbk.conf` — a target removed from `config.toml` but still in a stale
/// `btrbk.conf` would otherwise be written without ever being verified (review
/// M5). Unlike `run`, a failed sync stops the step: a `run` goes on because the
/// subvolumes already configured must still be backed up, but a step that
/// cannot tell whether `btrbk.conf` is current has no such obligation.
pub fn sync_for_manual_step(
    config_path: &Path,
    before: &Config,
    progress: &dyn ProgressCallback,
) -> Result<Config, String> {
    sync_for_manual_step_with(
        config_path,
        before,
        &crate::caldate::today(),
        &SystemRunner,
        &health::is_mountpoint,
        Path::new(&before.general.db_path),
        progress,
    )
}

/// [`sync_for_manual_step`] with the runner, the mount-point test, the date
/// and the index database given. The step compares subvolume coverage and
/// records nothing: only a backup run records. A coverage warning is logged,
/// never a refusal.
fn sync_for_manual_step_with(
    config_path: &Path,
    before: &Config,
    today: &str,
    runner: &dyn CommandRunner,
    is_mountpoint: &dyn Fn(&Path) -> bool,
    db: &Path,
    progress: &dyn ProgressCallback,
) -> Result<Config, String> {
    let (config, section) = sync_before_backup(
        config_path,
        before,
        false,
        today,
        runner,
        is_mountpoint,
        crate::adopt::CoverageMode::Compare { db },
        progress,
    );
    if section.failed {
        return Err(
            "The subvolume sync failed (its report is in the log above), so btrbk.conf may not \
             match config.toml — nothing was run"
                .to_string(),
        );
    }
    Ok(config)
}

/// Whether the run emails its report: the caller ticked Email and `[email]`
/// is enabled. The report is written either way.
fn emails_report(options: &BackupOptions, config: &Config) -> bool {
    options.email_report && config.email.enabled
}

/// The volumes of the `sources` selected that are not mounted, as `<volume>
/// (source '<label>')`, one per volume. Read-only: it mounts nothing.
fn unmounted_source_volumes(
    config: &Config,
    sources: &[String],
    is_mountpoint: &dyn Fn(&Path) -> bool,
) -> Vec<String> {
    let mut volumes: Vec<&str> = Vec::new();
    let mut unmounted = Vec::new();
    for source in config.sources.iter().filter(|s| sources.contains(&s.label)) {
        if volumes.contains(&source.volume.as_str()) {
            continue;
        }
        volumes.push(&source.volume);
        if !is_mountpoint(Path::new(&source.volume)) {
            unmounted.push(format!("{} (source '{}')", source.volume, source.label));
        }
    }
    unmounted
}

/// Why a selection that was made and is empty cannot be run, or `None` when
/// nothing is wrong with it. `None` for a list that was never given
/// (`BackupOptions` with no `sources`): that one means "all", an empty one
/// that was given means "nothing" — an operator who unticked every box asked
/// for no backup, not for every backup. Callers whose input cannot say "not
/// specified" (the D-Bus helper's `as` arguments) hand over `Some(list)`, so
/// an empty list is refused there.
pub fn empty_selection(options: &BackupOptions) -> Option<String> {
    options
        .sources
        .as_deref()
        .and_then(refuse_empty_sources)
        .or_else(|| options.targets.as_deref().and_then(refuse_empty_targets))
}

/// Why a selection naming a label the configuration does not have cannot be
/// run, or `None` when every label named is configured. Checked against the
/// configuration the job was handed, before the first lock and mount, so a
/// stale label list (a GUI that has not reloaded, a typo) is refused with
/// nothing started — the same class as [`empty_selection`], and the same
/// outcome (`CouldNotStart`: exit 1, nothing recorded). An unknown *source*
/// was already refused by `btrbk_filters`, but only after the locks, the
/// sync and the mounts; an unknown *target* in a list with some known ones
/// was dropped without a word.
pub fn unknown_label(config: &Config, options: &BackupOptions) -> Option<String> {
    let refuse = |what: &str, label: &str, known: Vec<&str>| {
        format!(
            "The {what} '{label}' is not in the configuration ({}) — nothing was started",
            known.join(", ")
        )
    };
    if let Some(label) = options
        .sources
        .iter()
        .flatten()
        .find(|l| !config.sources.iter().any(|s| &s.label == *l))
    {
        return Some(refuse(
            "source",
            label,
            config.sources.iter().map(|s| s.label.as_str()).collect(),
        ));
    }
    let label = options
        .targets
        .iter()
        .flatten()
        .find(|l| !config.targets.iter().any(|t| &t.label == *l))?;
    Some(refuse(
        "target",
        label,
        config.targets.iter().map(|t| t.label.as_str()).collect(),
    ))
}

/// [`empty_selection`] for one list of source labels that was given: the
/// refusal if it is empty. [`empty_selection`] calls it for the lists the
/// helper's `BackupRun` passes (`Some(list)`: the GUI cannot say "not specified").
fn refuse_empty_sources(sources: &[String]) -> Option<String> {
    sources
        .is_empty()
        .then(|| nothing_selected("source", "target"))
}

/// [`refuse_empty_sources`] for target labels (the D-Bus `BackupRun` `targets` argument).
fn refuse_empty_targets(targets: &[String]) -> Option<String> {
    targets
        .is_empty()
        .then(|| nothing_selected("target", "source"))
}

fn nothing_selected(what: &str, other: &str) -> String {
    format!(
        "No {what} selected — nothing was started. An empty selection is not \"every {what}\"; \
         tick at least one {what} (and one {other}) and run again."
    )
}

/// The source labels a run backs up: the ones named or — when none were
/// specified — every source. A selection made and empty is refused, never
/// widened.
fn effective_sources(config: &Config, options: &BackupOptions) -> Result<Vec<String>, String> {
    if let Some(why) = empty_selection(options).or_else(|| unknown_label(config, options)) {
        return Err(why);
    }
    match &options.sources {
        None => {
            let all: Vec<String> = config.sources.iter().map(|s| s.label.clone()).collect();
            if all.is_empty() {
                // "Not specified" resolving to nothing is not "everything":
                // an empty list would reach btrbk as no filter at all.
                return Err(
                    "No source to back up: the configuration has none — nothing was started".into(),
                );
            }
            Ok(all)
        }
        Some(named) => Ok(named.clone()),
    }
}

/// The target labels a run writes to.
///
/// When targets are explicitly specified (D-Bus helper pre-mounts them),
/// trust the caller — don't re-check mount status.  Only auto-detect
/// mounted targets when the caller never specified any (standalone CLI).
/// A selection made and empty, or one naming a target the configuration does
/// not have (even beside known ones), is refused: neither is "every mounted
/// target", and no label is dropped silently.
fn effective_targets(config: &Config, options: &BackupOptions) -> Result<Vec<String>, String> {
    if let Some(why) = empty_selection(options).or_else(|| unknown_label(config, options)) {
        return Err(why);
    }
    // Caller specified targets — every one is in the configuration (checked
    // above, so none is dropped) but its mount status is not re-checked: the
    // caller already ensured mount via MountGuard.
    Ok(match &options.targets {
        Some(named) => named.clone(),
        None => mounted_target_labels(config),
    })
}

/// How the error of a failed btrbk step begins (see [`Pipeline::failed`]). The
/// report reads them back to say whether btrbk failed: the text after them is
/// btrbk's, or this module's own refusal ("none of the selected sources sends
/// to a selected target"), which need not mention btrbk at all.
const BTRBK_STEP_FAILURES: [&str; 3] = [
    "Snapshot step failed",
    "Send step failed",
    "Full backup pipeline failed",
];

/// Whether `error` is the error of a failed btrbk step.
pub fn is_btrbk_step_failure(error: &str) -> bool {
    BTRBK_STEP_FAILURES.iter().any(|p| error.starts_with(p))
}

/// What the btrbk steps counted, and which of them failed.
#[derive(Debug, PartialEq, Eq)]
struct Pipeline {
    /// `None` once a step that counts them was run and failed; a step that was
    /// not asked for leaves `Some(0)`.
    created: Option<usize>,
    sent: Option<usize>,
    cleaned: usize,
    bytes: u64,
    /// One per failed step. A failed step does not stop the next one.
    errors: Vec<String>,
}

impl Default for Pipeline {
    /// Nothing run yet: no step has failed, so nothing is unknown.
    fn default() -> Self {
        Self {
            created: Some(0),
            sent: Some(0),
            cleaned: 0,
            bytes: 0,
            errors: Vec::new(),
        }
    }
}

impl Pipeline {
    /// A step failed: log it and keep it.
    fn failed(&mut self, progress: &dyn ProgressCallback, msg: String) {
        progress.on_log(LogLevel::Error, &msg);
        self.errors.push(msg);
    }
}

/// Run the btrbk steps `mode` and `options` call for, over exactly `sources`
/// and `targets`: every step is handed that selection, so btrbk is never told
/// about a source or a target the run was not asked to touch.
///
/// Incremental: `btrbk snapshot` + `btrbk resume` — creates snapshots and
/// sends deltas. Full: `btrbk run` (atomic snapshot + send + retention
/// cleanup). Both enforce the retention policy, so targets cannot fill up.
fn run_pipeline(
    config: &Config,
    options: &BackupOptions,
    mode: BackupMode,
    sources: &[String],
    targets: &[String],
    progress: &dyn ProgressCallback,
    env: &StepEnv,
) -> Pipeline {
    let mut done = Pipeline::default();
    let sources = Some(sources);
    let snapshots = |done: &mut Pipeline| match create_snapshots_with(
        config,
        sources,
        Some(targets),
        progress,
        env.runner,
    ) {
        Ok(n) => done.created = n,
        Err(e) => {
            done.created = None;
            done.failed(progress, format!("{}: {e}", BTRBK_STEP_FAILURES[0]));
        }
    };
    let send = |done: &mut Pipeline| {
        // No --preserve: btrbk enforces retention, in both modes.
        match send_snapshots_with(config, sources, targets, false, progress, env) {
            Ok((sent, bytes)) => {
                done.sent = Some(sent);
                done.bytes = bytes;
            }
            Err(e) => {
                done.sent = None;
                done.failed(progress, format!("{}: {e}", BTRBK_STEP_FAILURES[1]));
            }
        }
    };
    match (mode, options.steps) {
        (_, BtrbkSteps::SnapshotOnly) => snapshots(&mut done),
        (_, BtrbkSteps::SendOnly) => send(&mut done),
        (BackupMode::Full, BtrbkSteps::SnapshotAndSend) => {
            match run_full_pipeline_with(config, sources, targets, progress, env) {
                Ok((created, sent, cleaned, bytes)) => {
                    done.created = Some(created);
                    done.sent = Some(sent);
                    done.cleaned = cleaned;
                    done.bytes = bytes;
                }
                Err(e) => {
                    // One btrbk run did all of it: what it created and sent is not known.
                    (done.created, done.sent) = (None, None);
                    done.failed(progress, format!("{}: {e}", BTRBK_STEP_FAILURES[2]));
                }
            }
        }
        (BackupMode::Incremental, BtrbkSteps::SnapshotAndSend) => {
            snapshots(&mut done);
            // A boundary: the snapshot step is done, the send not begun.
            if stop_requested(progress) {
                done.sent = None;
                done.failed(
                    progress,
                    cancelled_line(
                        "the snapshot step",
                        &not_done_after_btrbk(
                            options,
                            true,
                            recovery_drives(config, targets).is_some(),
                        ),
                    ),
                );
            } else {
                send(&mut done);
            }
        }
    }
    done
}

/// Indexes one mounted tree into a database: [`indexer::walk`].
type WalkTree<'a> =
    dyn Fn(&Path, &Database) -> Result<indexer::WalkResult, Box<dyn std::error::Error>> + 'a;

/// Walk every mounted target and index the snapshots that are new, so the
/// content index follows the backup. Whether at least one target was indexed.
/// Failures are non-fatal and logged (a target whose walk fails, a database
/// that cannot be opened): the backup itself is safe.
///
/// `mount_of` finds where a target is mounted, `walk` indexes one tree;
/// [`index_mounted_targets`] hands them the real ones.
fn index_targets_with(
    config: &Config,
    progress: &dyn ProgressCallback,
    mount_of: &dyn Fn(&Target) -> Option<String>,
    walk: &WalkTree<'_>,
) -> bool {
    let db = match Database::open(&config.general.db_path) {
        Ok(db) => db,
        Err(e) => {
            progress.on_log(
                LogLevel::Warning,
                &format!("Cannot open index DB for post-backup indexing (non-fatal): {e}"),
            );
            return false;
        }
    };
    let mut targets_indexed = 0usize;
    for target in &config.targets {
        let Some(path) = mount_of(target) else {
            continue;
        };
        progress.on_log(
            LogLevel::Info,
            &format!("Indexing target '{}' at {path}", target.label),
        );
        match walk(Path::new(&path), &db) {
            Ok(result) => {
                progress.on_log(
                    LogLevel::Info,
                    &format!(
                        "Indexed '{}': {} new snapshots ({} files)",
                        target.label,
                        result.snapshots_indexed,
                        result.results.iter().map(|r| r.files_total).sum::<usize>(),
                    ),
                );
                targets_indexed += 1;
            }
            Err(e) => {
                progress.on_log(
                    LogLevel::Warning,
                    &format!("Indexing target '{}' failed (non-fatal): {e}", target.label),
                );
            }
        }
    }
    targets_indexed > 0
}

/// [`index_targets_with`] on this machine: the targets' real mounts, the real
/// walk. What [`StepEnv::HOST`] runs.
fn index_mounted_targets(config: &Config, progress: &dyn ProgressCallback) -> bool {
    index_targets_with(
        config,
        progress,
        &|target| health::find_any_mount(&target.mount, &target.serial, &target.role),
        &indexer::walk,
    )
}

/// Run a backup with the given options. Calls btrbk under the hood.
/// The caller must ensure this runs with appropriate privileges (root).
pub fn run_backup(
    config: &Config,
    options: &BackupOptions,
    progress: &dyn ProgressCallback,
) -> Result<BackupResult, Box<dyn std::error::Error>> {
    run_backup_with(config, options, progress, &StepEnv::HOST)
}

/// [`run_backup`] in `env`.
fn run_backup_with(
    config: &Config,
    options: &BackupOptions,
    progress: &dyn ProgressCallback,
    env: &StepEnv,
) -> Result<BackupResult, Box<dyn std::error::Error>> {
    let start = std::time::Instant::now();

    let mut errors: Vec<String> = Vec::new();
    if options.subvolume_sync.as_ref().is_some_and(|s| s.failed) {
        errors.push("Subvolume sync failed — see SUBVOLUME SYNC in the report".into());
    }
    let mut indexed = false;

    // ---------- Resolve effective sources and targets ----------

    let effective_sources = effective_sources(config, options)?;
    let effective_targets = effective_targets(config, options)?;

    // Require at least one target (unless dry-run).
    if effective_targets.is_empty() && !options.dry_run {
        return Err(NO_TARGETS_MOUNTED.into());
    }

    // Verify every target btrbk will write to is backed by the filesystem we
    // expect, BEFORE btrbk is invoked.
    //
    // The explicit-targets branch above deliberately trusts the caller's list
    // rather than re-checking mount status, and the Plasma GUI always supplies
    // that list — so without this, a target whose mount silently failed still
    // reached btrbk, which then wrote to a bare mount point and filled the
    // underlying filesystem (bd DAS-Backup-Manager-9on, made reachable from
    // the GUI by the trust-the-caller shortcut, bd DAS-Backup-Manager-aea).
    //
    // Runs on dry-run too: a dry-run that would have written to the root
    // filesystem is exactly the thing worth being told about.
    //
    // Every step that writes checks again, just before it does (a step can be
    // called on its own, and `send` and `boot-archive` are), so a run does not
    // trust a mount to have stayed as it was through a long snapshot step.
    (env.verify)(&config.targets, &effective_targets, progress)?;

    // Only now — targets mounted and verified, config reloaded after sync —
    // create the directories btrbk receives into, so a source sync just
    // adopted gets its target directory this run (bd DAS-Backup-Manager-arx).
    // On a dry run too, as backup-run.sh's create_target_dirs does. A
    // directory that cannot be made fails the run: btrbk would skip it.
    if let Err(e) = mount::create_target_dirs(config, &effective_targets, progress) {
        progress.on_log(LogLevel::Error, &e);
        errors.push(e);
    }

    // Count enabled pipeline steps for the top-level stage announcement.
    let total_steps = options.steps.snapshots() as u64
        + options.steps.sends() as u64
        + options.boot_archive as u64
        + options.index_after as u64
        + 1; // the report is always written
    progress.on_stage("Backup", total_steps);

    let mode = options.mode.unwrap_or(BackupMode::Incremental);

    // ---------- Dry-run path ----------

    if options.dry_run {
        if options.steps.snapshots() {
            progress.on_log(
                LogLevel::Info,
                &format!(
                    "DRY RUN ({mode}): would create snapshots for {:?}",
                    effective_sources
                ),
            );
        }
        if options.steps.sends() {
            progress.on_log(
                LogLevel::Info,
                &format!(
                    "DRY RUN ({mode}): would send to targets {:?}",
                    effective_targets
                ),
            );
        }
        if options.boot_archive {
            let what = if !config.boot.enabled {
                "boot subvolumes: disabled in config"
            } else if mode == BackupMode::Full {
                "would archive and replace boot subvolumes"
            } else {
                "would create any missing boot subvolume (never replace one)"
            };
            progress.on_log(LogLevel::Info, &format!("DRY RUN ({mode}): {what}"));
        }
        if let Some(drives) = recovery_drives(config, &effective_targets) {
            let labels: Vec<&str> = drives.targets.iter().map(|t| t.label.as_str()).collect();
            progress.on_log(
                LogLevel::Info,
                &format!(
                    "DRY RUN ({mode}): would record the recovery OSes of {}",
                    labels.join(", ")
                ),
            );
        }
        if options.index_after {
            progress.on_log(
                LogLevel::Info,
                &format!("DRY RUN ({mode}): would index the targets afterwards"),
            );
        }
        progress.on_log(
            LogLevel::Info,
            &format!(
                "DRY RUN ({mode}): {}",
                if options.email_report {
                    "would email the report"
                } else {
                    "would save the report without emailing it"
                }
            ),
        );

        let expiry = expiry_step(config, options, progress, env);
        if let ExpiryStep::Ran { detail, .. } = &expiry
            && expiry.failed()
        {
            errors.push(format!("{}{detail}", run_steps::EXPIRY_ERROR_PREFIX));
        }
        let static_subvolumes = static_step(
            config,
            (&effective_sources, &effective_targets),
            options,
            progress,
            env,
            &mut errors,
        );

        let success = errors.is_empty();
        let result = BackupResult {
            success,
            mode,
            snapshots_created: Some(0),
            snapshots_sent: Some(0),
            snapshots_cleaned: 0,
            bytes_sent: Some(0),
            boot: BootStep::NotSelected,
            recovery_os: RecoveryOsStep::NotSelected,
            usb_link: UsbLinkStep::NotChecked,
            expiry,
            static_subvolumes,
            indexed: false,
            report_sent: false,
            errors,
            duration_secs: start.elapsed().as_secs(),
            coverage_message: String::new(),
        };
        return Ok(result);
    }

    // ---------- Live pipeline ----------
    //
    // Incremental: `btrbk snapshot` + `btrbk resume` (no --preserve)
    //   Two steps, so snapshot-only and send-only are possible.  btrbk
    //   enforces the retention policy in both modes (`run_pipeline`).
    //
    // Full: `btrbk run` (one run: snapshot + send + retention cleanup)
    //   The complete backup lifecycle including housekeeping.  Deletes
    //   snapshots and backups outside the configured retention windows.

    // The caller mounted the source volumes (`mount::ensure_sources_mounted`
    // owns whatever it mounted and gives it back), and a run that does not
    // find them refuses rather than mount them itself: this function used to
    // mount any it did not find, outside that guard, and nothing ever
    // unmounted them (bd DAS-Backup-Manager-7tx 3, -8cf).
    // A failed sync left btrbk.conf as it was, and btrbk reads the file, not
    // config.toml: when the two no longer agree, btrbk would act on whatever
    // the file declares — every pair of it when everything is selected, which
    // passes btrbk no filter. The run refuses then; while the file is still
    // what config.toml renders, it goes on, so the configured subvolumes are
    // still backed up (bd DAS-Backup-Manager-03j3).
    if options.subvolume_sync.as_ref().is_some_and(|s| s.failed) {
        let path = &config.general.btrbk_conf;
        let current = std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|file| {
                btrbk_conf::render_btrbk_conf(config).map(|rendered| file == rendered)
            });
        match current {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!(
                    "The subvolume sync failed and {path} is not what config.toml renders: \
                     refusing to run btrbk on it (it would act on entries config.toml no \
                     longer has). Fix what SUBVOLUME SYNC reports and run the backup again."
                )
                .into());
            }
            Err(e) => {
                return Err(format!(
                    "The subvolume sync failed and {path} could not be compared with \
                     config.toml ({e}): refusing to run btrbk on it."
                )
                .into());
            }
        }
    }

    let unmounted = unmounted_source_volumes(config, &effective_sources, env.is_mountpoint);
    if !unmounted.is_empty() {
        return Err(format!(
            "Source volume not mounted: {} — refusing to run btrbk on a bare directory",
            unmounted.join("; ")
        )
        .into());
    }

    // Measure target disk usage before btrbk runs so we can calculate
    // bytes_sent as the delta (btrbk doesn't report transfer sizes).
    // Sync first so both before/after measurements use committed metadata.
    let usage_before = (env.usage)(config, progress);
    progress.on_log(
        LogLevel::Info,
        &format!("Target usage before: {}", usage_text(&usage_before)),
    );

    let btrbk_start = (env.now)();
    let done = run_pipeline(
        config,
        options,
        mode,
        &effective_sources,
        &effective_targets,
        progress,
        env,
    );
    let btrbk_secs = ((env.now)() - btrbk_start).max(0) as u64;
    // The pipeline stopped at its own boundary: nothing after it runs.
    let done_cancelled = cut_short(progress);
    errors.extend(done.errors);
    let (snapshots_created, snapshots_sent, snapshots_cleaned) =
        (done.created, done.sent, done.cleaned);
    let mut bytes_sent = Some(done.bytes);

    // Calculate bytes_sent from target disk usage growth. btrbk doesn't report
    // transfer sizes in its output, so we measure before/after. For incremental
    // mode (no cleanup) this is the actual bytes sent. For full mode (with
    // cleanup) it's the growth less what was purged, which may underestimate.
    // Only a run that counted nothing created and nothing sent is known to
    // have sent 0 without a second reading; a run whose counts are unknown (a
    // step failed or was stopped) is read again, never assumed to have sent
    // nothing (bd DAS-Backup-Manager-3lpr).
    let nothing_done = snapshots_created == Some(0) && snapshots_sent == Some(0);
    //
    // The reading is taken on every live run: `growth.log` takes a line from
    // it whether or not anything was sent.
    // `usage` forces BTRFS to commit pending transactions first, so statvfs
    // reflects the data that was just received. Without that, BTRFS defers
    // metadata updates and statvfs returns stale values, making the delta
    // zero.
    let usage_after = (env.usage)(config, progress);
    if done.bytes == 0 && !nothing_done {
        bytes_sent = bytes_grown(&usage_before, &usage_after);
        progress.on_log(
            if bytes_sent.is_some() {
                LogLevel::Info
            } else {
                LogLevel::Warning
            },
            &format!(
                "Target usage after: {} (grown by: {})",
                usage_text(&usage_after),
                crate::report::format_size(bytes_sent)
            ),
        );
    }

    // The enclosure's USB link, the throughput and growth history and the
    // expiry of retired subvolumes: what backup-run.sh does after btrbk and
    // before the recovery-OS check (bd DAS-Backup-Manager-7qe). The link is
    // read whether or not anything was written: its health is not traffic.
    let usb_link = if done_cancelled {
        UsbLinkStep::NotChecked
    } else {
        let step = (env.usb_link)(config);
        if let UsbLinkStep::Checked(c) = &step {
            let level = match c.status {
                RecordStatus::Ok => LogLevel::Info,
                RecordStatus::Warn => LogLevel::Warning,
                RecordStatus::Fail => LogLevel::Error,
            };
            progress.on_log(level, &format!("DAS USB link: {}", c.detail));
            if step.failed() {
                errors.push(format!("{}{}", run_steps::USB_LINK_ERROR_PREFIX, c.detail));
            }
        }
        step
    };
    append_history_lines(
        config,
        (bytes_sent, btrbk_secs),
        &usb_link,
        &usage_after,
        progress,
        env,
    );
    let expiry = if done_cancelled {
        ExpiryStep::NotRun
    } else {
        let step = expiry_step(config, options, progress, env);
        if let ExpiryStep::Ran { detail, .. } = &step
            && step.failed()
        {
            errors.push(format!("{}{detail}", run_steps::EXPIRY_ERROR_PREFIX));
        }
        step
    };
    // The static subvolumes, after the expiry as backup-run.sh sends them.
    let static_subvolumes = if done_cancelled {
        StaticStep::NotRun
    } else {
        static_step(
            config,
            (&effective_sources, &effective_targets),
            options,
            progress,
            env,
            &mut errors,
        )
    };

    // Recovery OSes — after btrbk, while the targets are mounted, as
    // backup-run.sh's check_recovery_os runs after btrbk and expiry: read
    // each selected mirror target's own OS and record it, so a manual backup
    // clears a record a VM session made out of date (bd DAS-Backup-Manager-58c8).
    // FAIL fails the run; a stale drive or a WARNING row only warns.
    let recovery_os = recovery_os_step(config, &effective_targets, done_cancelled, progress, env);
    if recovery_os.failed()
        && let RecoveryOsStep::Ran(r) = &recovery_os
    {
        errors.push(format!("{RECOVERY_OS_ERROR_PREFIX}{}", r.detail));
    }
    // What the boundaries below were reached after.
    let after_btrbk = if matches!(recovery_os, RecoveryOsStep::Ran(_)) {
        "the recovery OS record"
    } else {
        "btrbk"
    };

    // Step (c): boot subvolumes — create a missing one on every run, archive
    // and replace on a full run, as backup-run.sh's update_boot_subvolumes does
    // (bd woq, dtm). A failure fails the run; an absence only warns.
    // A boundary: btrbk is done, the boot step not begun (the index has its own).
    let cancelled = options.boot_archive && !done_cancelled && stop_requested(progress);
    if cancelled {
        let msg = cancelled_line(after_btrbk, &not_done_after_btrbk(options, false, false));
        progress.on_log(LogLevel::Error, &msg);
        errors.push(msg);
    }
    let boot = if options.boot_archive && (cancelled || done_cancelled) {
        BootStep::Cancelled
    } else if options.boot_archive {
        let step = archive_boot_with(
            config,
            Some(&effective_targets),
            mode == BackupMode::Full,
            progress,
            env,
        );
        if let BootStep::Ran(o) = &step {
            errors.extend(o.failures.iter().map(|f| format!("{BOOT_ERROR_PREFIX}{f}")));
        }
        step
    } else {
        BootStep::NotSelected
    };

    // Step (d): Index — walk each target's mount path to pick up new snapshots.
    // A boundary after the boot step, which a cancel does not interrupt.
    if options.index_after && !cancelled && !done_cancelled {
        if stop_requested(progress) {
            let done = if options.boot_archive {
                "the boot subvolume step"
            } else {
                after_btrbk
            };
            let msg = cancelled_line(done, "index");
            progress.on_log(LogLevel::Error, &msg);
            errors.push(msg);
        } else {
            indexed = (env.index)(config, progress);
        }
    }

    // The report is written and emailed by `run_backup_job`, after the
    // targets are unmounted, so an unmount failure is in it — the order
    // `backup-run.sh` uses (bd DAS-Backup-Manager-ecg, -5oc).
    let success = errors.is_empty();
    let result = BackupResult {
        success,
        mode,
        snapshots_created,
        snapshots_sent,
        snapshots_cleaned,
        bytes_sent,
        boot,
        recovery_os,
        usb_link,
        expiry,
        static_subvolumes,
        indexed,
        report_sent: false,
        errors,
        duration_secs: start.elapsed().as_secs(),
        coverage_message: String::new(),
    };

    Ok(result)
}

/// The static subvolumes of a run (bd DAS-Backup-Manager-5237.8): every
/// `[[source.static]]` table of the selected sources, sent to the selected
/// primary targets, which `env.verify` has just verified. Only a run that
/// sends does it; a failure is an entry of `errors`. A dry run prints the
/// plan and changes nothing.
fn static_step(
    config: &Config,
    (sources, targets): (&[String], &[String]),
    options: &BackupOptions,
    progress: &dyn ProgressCallback,
    env: &StepEnv,
    errors: &mut Vec<String>,
) -> StaticStep {
    if !options.steps.sends() {
        return StaticStep::NotRun;
    }
    let verify = |t: &[Target], l: &[String]| (env.verify)(t, l, progress);
    let outcome = static_send::run(
        config,
        sources,
        targets,
        options.dry_run,
        &static_send::Env {
            runner: env.runner,
            is_mountpoint: env.is_mountpoint,
            verify: &verify,
        },
    );
    let step = StaticStep::from_outcome(&outcome, options.dry_run);
    if let StaticStep::Ran {
        section, failures, ..
    } = &step
    {
        for line in section.lines() {
            progress.on_log(LogLevel::Info, &format!("  {line}"));
        }
        for failure in failures {
            progress.on_log(
                LogLevel::Error,
                &format!("Static subvolumes failed: {failure}"),
            );
            errors.push(format!("{}{failure}", static_send::ERROR_PREFIX));
        }
    }
    step
}

/// Whether what `options` selects is everything the configuration declares —
/// the case in which btrbk is given no filter (`btrbk_filters`). Expiry
/// deletes across the whole configuration, so only such a run may do it.
fn selection_is_everything(config: &Config, options: &BackupOptions) -> bool {
    btrbk_filters(
        config,
        options.sources.as_deref(),
        options.targets.as_deref(),
        &crate::progress::NullProgress,
    )
    .is_ok_and(|filters| filters.is_empty())
}

/// The retired-subvolume expiry of a run, as `backup-run.sh`'s
/// `expire_retired_subvolumes` does it: a dry run in a dry run and when this
/// run's subvolume sync failed (a retired subvolume may be waiting for sync
/// to revive it), never on a run of a selection, nor on one that only
/// snapshots: it deletes on the targets, and that run writes nothing there.
fn expiry_step(
    config: &Config,
    options: &BackupOptions,
    progress: &dyn ProgressCallback,
    env: &StepEnv,
) -> ExpiryStep {
    if !options.steps.sends() || !selection_is_everything(config, options) {
        let step = ExpiryStep::skipped_for_selection();
        progress.on_log(LogLevel::Info, &format!("Retired expiry {}", step.row()));
        return step;
    }
    let held_back = !options.dry_run && options.subvolume_sync.as_ref().is_some_and(|s| s.failed);
    if held_back {
        progress.on_log(
            LogLevel::Warning,
            "Subvolume sync failed this run — retired subvolumes are not expired (dry run only)",
        );
    }
    let step = ExpiryStep::from_run(
        (env.expire)(config, options.dry_run || held_back),
        held_back,
    );
    if let ExpiryStep::Ran {
        status,
        detail,
        section,
    } = &step
    {
        let (level, line) = match status {
            run_steps::ExpiryStatus::Fail => (
                LogLevel::Error,
                format!("Expiry of retired subvolumes failed: {detail}"),
            ),
            run_steps::ExpiryStatus::Warn => (
                LogLevel::Warning,
                format!("Expiry of retired subvolumes: {detail}"),
            ),
            _ => (LogLevel::Info, format!("Retired expiry {}", step.row())),
        };
        progress.on_log(level, &line);
        for l in section.lines() {
            progress.on_log(LogLevel::Info, &format!("  {l}"));
        }
    }
    step
}

/// The run's lines in `throughput.jsonl` (a run that wrote something) and
/// `growth.log` (each target read), beside `[general].growth_log`. A line that
/// cannot be appended is a warning, never a failure of the run.
fn append_history_lines(
    config: &Config,
    (bytes_sent, btrbk_secs): (Option<u64>, u64),
    usb_link: &UsbLinkStep,
    usage_after: &TargetUsage,
    progress: &dyn ProgressCallback,
    env: &StepEnv,
) {
    let now = (env.now)();
    let growth_log = Path::new(&config.general.growth_log);
    if let Some(line) = bytes_sent.and_then(|bytes| {
        run_steps::throughput_line(
            &run_steps::iso_local(now),
            btrbk_secs,
            bytes,
            &usb_link.speed_text(),
        )
    }) {
        let path = run_steps::throughput_log_path(&config.general.growth_log);
        if let Err(e) = (env.append_line)(&path, &line) {
            progress.on_log(
                LogLevel::Warning,
                &format!("Could not append to throughput log {}: {e}", path.display()),
            );
        }
    }
    let capacity = (env.capacity)(config);
    let readings: Vec<run_steps::GrowthReading> = config
        .targets
        .iter()
        .filter_map(|t| {
            usage_after.get(&t.label).map(|used| {
                (
                    t.mount.clone(),
                    *used,
                    capacity.get(&t.label).copied().flatten(),
                )
            })
        })
        .collect();
    for line in run_steps::growth_lines(&run_steps::growth_stamp(now), &readings) {
        if let Err(e) = (env.append_line)(growth_log, &line) {
            progress.on_log(
                LogLevel::Warning,
                &format!(
                    "Could not append to growth log {}: {e}",
                    growth_log.display()
                ),
            );
            break;
        }
    }
}

/// The recovery-OS step of a live run over `targets`: not selected when none
/// of them is a `role = "mirror"` target, cancelled when the btrbk steps
/// were cut short, else [`StepEnv::recovery_os`] over the selected drives
/// only — a drive the run did not select keeps its earlier record. Logged at
/// the level of its outcome, with its section.
fn recovery_os_step(
    config: &Config,
    targets: &[String],
    cancelled: bool,
    progress: &dyn ProgressCallback,
    env: &StepEnv,
) -> RecoveryOsStep {
    let Some(drives) = recovery_drives(config, targets) else {
        return RecoveryOsStep::NotSelected;
    };
    if cancelled {
        return RecoveryOsStep::Cancelled;
    }
    progress.on_log(LogLevel::Info, "Recording the recovery OSes...");
    let recording = (env.recovery_os)(&drives, progress);
    let level = match recording.status {
        RecordStatus::Ok => LogLevel::Info,
        RecordStatus::Warn => LogLevel::Warning,
        RecordStatus::Fail => LogLevel::Error,
    };
    progress.on_log(
        level,
        &format!(
            "Recovery OS: {} — {}",
            recording.status.word(),
            recording.detail
        ),
    );
    for line in recording.section.lines() {
        progress.on_log(LogLevel::Info, &format!("  {line}"));
    }
    RecoveryOsStep::Ran(Box::new(recording))
}

/// The one-line outcome of a backup run, as the CLI prints it and the GUI
/// shows it when the job ends.
pub fn backup_summary(result: &BackupResult, dry_run: bool) -> String {
    let mode = result.mode;
    if dry_run {
        return if result.success {
            format!("DRY RUN ({mode}) completed — no changes made")
        } else {
            format!(
                "DRY RUN ({mode}) FAILED — no changes made: {}",
                result.errors.join("; ")
            )
        };
    }
    if result.success
        && result.snapshots_created == Some(0)
        && result.snapshots_sent == Some(0)
        && result.snapshots_cleaned == 0
        && result.boot.has_nothing_to_report()
    {
        return format!("Backup ({mode}): nothing to do — all snapshots up to date");
    }
    let cleaned = if result.snapshots_cleaned > 0 {
        format!(", {} cleaned up", result.snapshots_cleaned)
    } else {
        String::new()
    };
    let status = if result.success {
        "succeeded"
    } else {
        "completed with errors"
    };
    // A count that could not be measured says so; it is never printed as 0.
    let created = result.snapshots_created.map_or_else(
        || "snapshots created: unknown".to_string(),
        |n| format!("{n} snapshots created"),
    );
    let sent = result
        .snapshots_sent
        .map_or_else(|| "sent: unknown".to_string(), |n| format!("{n} sent"));
    let mut summary = format!(
        "Backup {status} ({mode}): {created}, {sent}{cleaned}, boot subvolumes: {}",
        result.boot.row(),
    );
    if !result.success {
        summary.push_str(&format!(" — {}", result.errors.join("; ")));
    }
    summary
}

/// What became of a run's report: whether it was written, and whether it was
/// mailed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportDelivery {
    /// `Err(why)` when a report was asked for and could not be written;
    /// `Ok` when it was written, or none was asked for.
    pub saved: Result<(), String>,
    /// Whether the email went out.
    pub emailed: bool,
}

impl ReportDelivery {
    /// Why the report is lost, if it is: not written and not mailed either —
    /// the one case in which nothing of it exists. A report that was written
    /// but not mailed (or mailed but not written) is not lost.
    pub fn lost(&self) -> Option<&str> {
        match &self.saved {
            Err(why) if !self.emailed => Some(why),
            _ => None,
        }
    }
}

/// Write the run report to `[general].last_report` — always — and email it
/// when the caller ticked Email and `[email]` is enabled — the report is
/// written whether or not it is mailed, as `backup-run.sh` writes
/// `$LAST_REPORT` before any send. `data` is what was captured while the
/// targets were mounted. Email failure alone is non-fatal — the backup data
/// is safe and the report is on disk — and is logged, not added to the run's
/// errors; a report that exists nowhere is not (see [`ReportDelivery::lost`]).
/// The mail goes through `mailer` ([`crate::report::MAILX`] in production).
pub fn deliver_report(
    config: &Config,
    options: &BackupOptions,
    result: &BackupResult,
    data: &crate::report::ReportData,
    progress: &dyn ProgressCallback,
    mailer: &dyn crate::report::Mailer,
) -> ReportDelivery {
    let report_text =
        crate::report::format_report_from(result, options.subvolume_sync.as_ref(), data);
    // The directory may not exist yet (backup-run.sh: `mkdir -p`). A plain
    // write, not `fsutil::write_atomic`: that makes a new file, which does
    // not keep an existing report's mode and owner.
    let report_path = Path::new(&config.general.last_report);
    let saved = report_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(report_path, &report_text))
        .map_err(|e| {
            let why = format!(
                "Failed to save report to {}: {e}",
                config.general.last_report
            );
            progress.on_log(LogLevel::Warning, &why);
            why
        });
    if !emails_report(options, config) {
        return ReportDelivery {
            saved,
            emailed: false,
        };
    }
    let emailed = match crate::report::send_email_report(&report_text, config, mailer) {
        Ok(()) => {
            progress.on_log(LogLevel::Info, "Email report sent successfully");
            true
        }
        Err(e) => {
            progress.on_log(
                LogLevel::Warning,
                &format!("Failed to send email report (non-fatal): {e}"),
            );
            false
        }
    };
    ReportDelivery { saved, emailed }
}

/// Something a backup job mounted and must give back: [`mount::MountGuard`]
/// in production. Returns what is still mounted afterwards.
pub trait Release {
    fn release(&mut self, progress: &dyn ProgressCallback) -> Vec<String>;
    /// What clearing other programs' processes did to mount these targets,
    /// for the report (bd DAS-Backup-Manager-su1b.31).
    fn clear_notes(&self) -> Vec<mount::ClearNote> {
        Vec::new()
    }
}

impl Release for mount::MountGuard {
    fn clear_notes(&self) -> Vec<mount::ClearNote> {
        mount::MountGuard::clear_notes(self).to_vec()
    }

    fn release(&mut self, progress: &dyn ProgressCallback) -> Vec<String> {
        self.unmount(progress)
    }
}

/// The host-facing steps of a backup job. [`run_backup_job`] decides the
/// order, what a failure means and what is recorded; [`SystemBackupHost`]
/// does each step for real, and tests script them.
pub trait BackupJobHost {
    /// `Ok(None)`: another backup holds the singleton lock. The returned
    /// value holds the locks until it is dropped, and is the proof
    /// `mount_targets` needs.
    fn acquire_locks(
        &self,
        progress: &dyn ProgressCallback,
    ) -> Result<Option<Box<dyn HoldsMaintenance>>, String>;
    /// What the job says when `acquire_locks` found the singleton held: the
    /// holder as it recorded itself.
    fn declined_line(&self) -> String;
    fn mount_sources(&self, config: &Config, progress: &dyn ProgressCallback) -> Box<dyn Release>;
    /// The subvolume sync, and the config the rest of the run uses —
    /// `before` when the config cannot be reloaded after sync.
    fn sync(
        &self,
        before: &Config,
        dry_run: bool,
        progress: &dyn ProgressCallback,
    ) -> (Config, SyncSection);
    /// `dry_run`: another program's mount of a target, and a busy
    /// leftover's holders, are only said, never stopped or unmounted (bd
    /// DAS-Backup-Manager-su1b.12).
    fn mount_targets(
        &self,
        config: &Config,
        dry_run: bool,
        progress: &dyn ProgressCallback,
        held: &MaintenanceHeld,
    ) -> Result<Box<dyn Release>, String>;
    fn run(
        &self,
        config: &Config,
        options: &BackupOptions,
        progress: &dyn ProgressCallback,
    ) -> Result<BackupResult, String>;
    /// The report sections that read the mounted targets. Called while they
    /// are still mounted.
    fn capture_report(&self, config: &Config, filters: &[String]) -> crate::report::ReportData;
    /// Write and email the report; what became of it.
    fn report(
        &self,
        config: &Config,
        options: &BackupOptions,
        result: &BackupResult,
        data: &crate::report::ReportData,
        progress: &dyn ProgressCallback,
    ) -> ReportDelivery;
    /// Add the run to `backup_runs`.
    fn record(&self, config: &Config, result: &BackupResult) -> Result<(), String>;
    /// The first step of a manual `snapshot` / `send` ([`sync_for_manual_step`]):
    /// `btrbk.conf` brought into line, and the config the step then uses.
    /// Unlike [`BackupJobHost::sync`] it records no coverage, and a failed one
    /// stops the step.
    fn sync_manual(
        &self,
        before: &Config,
        progress: &dyn ProgressCallback,
    ) -> Result<Config, String>;
    /// `btrdasd backup snapshot`'s step: the snapshots of `sources` (`None`:
    /// all), as [`create_snapshots`].
    fn snapshot(
        &self,
        config: &Config,
        sources: Option<&[String]>,
        progress: &dyn ProgressCallback,
    ) -> Result<Option<usize>, String>;
    /// `btrdasd backup send`'s step: the snapshots sent to `targets` (none:
    /// all), as [`send_snapshots`] — snapshots sent and bytes.
    fn send(
        &self,
        config: &Config,
        targets: &[String],
        progress: &dyn ProgressCallback,
    ) -> Result<(usize, u64), String>;
    /// `btrdasd backup static`'s step: the static subvolumes of every source
    /// sent to the primary targets ([`static_send::run`]), the report section
    /// logged. `Err` carries every failure.
    fn static_send(
        &self,
        config: &Config,
        dry_run: bool,
        progress: &dyn ProgressCallback,
    ) -> Result<(), String>;
}

/// The step `btrdasd backup snapshot` or `send` runs ([`run_manual_step`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualStep {
    /// The sources selected; `None`: all.
    Snapshot { sources: Option<Vec<String>> },
    /// The targets selected; empty: all.
    Send { targets: Vec<String> },
    /// The static subvolumes of every source, to the primary targets. A dry
    /// run changes nothing: `btrbk.conf` is not even synced.
    Static { dry_run: bool },
}

/// What a manual step got done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualStepDone {
    /// `None`: btrbk did not say how many (never read as 0).
    Snapshots(Option<usize>),
    Sent {
        snapshots: usize,
        bytes: u64,
    },
    /// The static subvolumes were handled; the report section was logged.
    Static,
}

/// How a manual step ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualStepOutcome {
    /// Another backup holds the singleton lock — declined, not queued.
    Declined,
    /// The step ran and everything it mounted was given back.
    Done(ManualStepDone),
    /// Anything went wrong: the locks, the sync, a mount, the step, or a
    /// mount left behind. `why` carries every error; `done` is what the step
    /// still got done, when it finished and only a mount was left.
    Failed {
        done: Option<ManualStepDone>,
        why: String,
    },
}

/// `btrdasd backup snapshot` / `send`, one function for the CLI: the locks,
/// the sources mounted, `btrbk.conf` synced (a failed sync stops the step), a
/// send's targets mounted, the step, and what was mounted given back. Each
/// error is kept: a step that failed *and* left a mount behind says both
/// (bd DAS-Backup-Manager-r1tr).
pub fn run_manual_step(
    host: &dyn BackupJobHost,
    config: &Config,
    step: &ManualStep,
    progress: &dyn ProgressCallback,
) -> ManualStepOutcome {
    let failed = |why: String| ManualStepOutcome::Failed { done: None, why };
    let locks = match host.acquire_locks(progress) {
        Ok(Some(locks)) => locks,
        Ok(None) => return ManualStepOutcome::Declined,
        Err(e) => return failed(e),
    };
    let mut sources = host.mount_sources(config, progress);
    // With the sources mounted and before the targets are: btrbk.conf is
    // brought into line first, because a send of everything passes btrbk no
    // filter. A failed sync stops the step, with the sources given back.
    let synced = match step {
        // Nothing is changed, so nothing is synced.
        ManualStep::Static { dry_run: true } => config.clone(),
        _ => match host.sync_manual(config, progress) {
            Ok(synced) => synced,
            Err(why) => {
                let still = sources.release(progress);
                return failed(with_still_mounted(why, &still));
            }
        },
    };
    let (done, mut still_mounted) = match step {
        ManualStep::Snapshot { sources: selected } => (
            host.snapshot(&synced, selected.as_deref(), progress)
                .map(ManualStepDone::Snapshots),
            Vec::new(),
        ),
        ManualStep::Static { dry_run } => {
            // Only the primary targets receive static subvolumes, so only
            // they are mounted.
            let primaries: Vec<String> = synced
                .targets
                .iter()
                .filter(|t| t.role == TargetRole::Primary)
                .map(|t| t.label.clone())
                .collect();
            let to_mount = targets_named_only(&synced, Some(&primaries));
            match host.mount_targets(&to_mount, *dry_run, progress, locks.maintenance()) {
                Err(why) => (Err(why), Vec::new()),
                Ok(mut mounted) => {
                    let done = host
                        .static_send(&synced, *dry_run, progress)
                        .map(|()| ManualStepDone::Static);
                    (done, mounted.release(progress))
                }
            }
        }
        ManualStep::Send { targets } => {
            // Only the targets the send names are mounted (none named: all),
            // the rule of the job (bd DAS-Backup-Manager-s5jv.10, `u8kk`).
            let to_mount = targets_named_only(&synced, (!targets.is_empty()).then_some(targets));
            match host.mount_targets(&to_mount, false, progress, locks.maintenance()) {
                Err(why) => (Err(why), Vec::new()),
                Ok(mut mounted) => {
                    let done = host
                        .send(&synced, targets, progress)
                        .map(|(snapshots, bytes)| ManualStepDone::Sent { snapshots, bytes });
                    (done, mounted.release(progress))
                }
            }
        }
    };
    still_mounted.extend(sources.release(progress));
    match (done, mount::still_mounted_error(&still_mounted)) {
        (Ok(done), None) => ManualStepOutcome::Done(done),
        (Ok(done), Some(left)) => ManualStepOutcome::Failed {
            done: Some(done),
            why: left,
        },
        (Err(why), _) => failed(with_still_mounted(why, &still_mounted)),
    }
}

/// How a backup job ended.
// One outcome per job, moved once: boxing `Ran` would change every consumer
// of the result for no gain.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum BackupJobOutcome {
    /// The singleton lock is held — by another backup, or by setup or a
    /// config edit — so the job declined rather than queued; the line names
    /// the holder (bd DAS-Backup-Manager-896).
    Declined(String),
    /// The job never began: the selection was refused, or the locks could not
    /// be taken. Nothing was mounted, run or recorded — the cases in which
    /// `backup-run.sh` exits 1.
    CouldNotStart(String),
    /// The job began and stopped on the state of a target or a source — no
    /// target would mount, a target or a source volume was not what it must
    /// be, btrbk could not be started — and ran nothing, or nothing that
    /// counts. Recorded as a failed run unless it was a dry run, as the
    /// script's abort path does (bd `2my`), so it does not vanish from the
    /// history. Exits 3.
    Aborted(String),
    /// The job ran. Recorded in `backup_runs` (unless a dry run); its
    /// `success` says whether everything worked.
    Ran(BackupResult),
}

impl BackupJobOutcome {
    pub fn success(&self) -> bool {
        matches!(self, Self::Ran(r) if r.success)
    }

    /// The exit status of `btrdasd backup run`, which is the rule of
    /// `btrdasd doctor` and of `backup-run.sh` (bd `d1r`, `vzsu`): **0** it
    /// ran and nothing failed (a warning is still 0) or another backup was
    /// running and this one declined; **3** it began and something failed or
    /// it aborted on a target's or a source's state — whatever caused it will
    /// usually still be there on the next start; **1** it could not start.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Declined(_) => 0,
            Self::CouldNotStart(_) => 1,
            Self::Aborted(_) => 3,
            Self::Ran(result) if result.success => 0,
            Self::Ran(_) => 3,
        }
    }

    /// Whether the job succeeded, and the line that says how it ended — what
    /// the GUI shows when the job finishes.
    pub fn finish_line(&self, dry_run: bool) -> (bool, String) {
        match self {
            Self::Declined(line) => (false, line.clone()),
            Self::CouldNotStart(why) | Self::Aborted(why) => (false, why.clone()),
            Self::Ran(result) => {
                let mut line = backup_summary(result, dry_run);
                // A dry run changes nothing, so its boot step has nothing to
                // add, and it records no recovery OS.
                if !dry_run {
                    for messages in [
                        result.recovery_os.message_line(),
                        result.boot.message_lines(),
                    ] {
                        if !messages.is_empty() {
                            line.push('\n');
                            line.push_str(&messages);
                        }
                    }
                }
                // A coverage drop is there whether or not the run records
                // anything, so it is said on a dry run as well.
                if !result.coverage_message.is_empty() {
                    line.push('\n');
                    line.push_str(&result.coverage_message);
                }
                (result.success, line)
            }
        }
    }
}

/// A failure message with the mount points left mounted appended.
fn with_still_mounted(msg: String, still_mounted: &[String]) -> String {
    match mount::still_mounted_error(still_mounted) {
        Some(e) => format!("{msg}; {e}"),
        None => msg,
    }
}

/// What a job a cancel stopped says: `cancelled after <done>; not done:
/// <not_done>` — the summary the GUI shows, and the error in its row.
pub fn cancelled_line(done: &str, not_done: &str) -> String {
    format!("cancelled after {done}; not done: {not_done}")
}

/// The selected steps a run skips when it stops after its btrbk step (or,
/// `with_send`, after the snapshot half of it); `recovery_os` when the
/// recovery-OS step was due and has not run.
fn not_done_after_btrbk(options: &BackupOptions, with_send: bool, recovery_os: bool) -> String {
    let mut steps = Vec::new();
    if with_send {
        steps.push("send");
    }
    if recovery_os {
        steps.push("recovery OS record");
    }
    if options.boot_archive {
        steps.push("boot subvolumes");
    }
    if options.index_after {
        steps.push("index");
    }
    steps.join(", ")
}

/// The job was cancelled at a boundary before btrbk: give back what it
/// mounted (`mounts`, in release order) and record it as a cancelled run —
/// every count unknown — saying what it did and what it did not.
fn cancel_job(
    host: &dyn BackupJobHost,
    config: &Config,
    options: &BackupOptions,
    started: std::time::Instant,
    (done, not_done): (&str, &str),
    mounts: &mut [&mut Box<dyn Release>],
    progress: &dyn ProgressCallback,
) -> BackupJobOutcome {
    let msg = cancelled_line(done, not_done);
    progress.on_log(LogLevel::Warning, &msg);
    let still: Vec<String> = mounts
        .iter_mut()
        .flat_map(|m| m.release(progress))
        .collect();
    abort_job(
        host,
        config,
        options,
        started,
        with_still_mounted(msg, &still),
        progress,
    )
}

/// The job began and stopped on the state of a target or a source: the
/// outcome, after recording it as a failed run — counts unknown, the reason as
/// its error — unless it was a dry run, as `backup-run.sh` records an abort
/// (bd `2my`). A record that cannot be written is added to the reason.
fn abort_job(
    host: &dyn BackupJobHost,
    config: &Config,
    options: &BackupOptions,
    started: std::time::Instant,
    why: String,
    progress: &dyn ProgressCallback,
) -> BackupJobOutcome {
    if options.dry_run {
        return BackupJobOutcome::Aborted(why);
    }
    let result = BackupResult {
        success: false,
        mode: options.mode.unwrap_or(BackupMode::Incremental),
        snapshots_created: None,
        snapshots_sent: None,
        snapshots_cleaned: 0,
        // Stopped before btrbk ran: nothing was sent, which is known.
        bytes_sent: Some(0),
        boot: BootStep::NotSelected,
        recovery_os: RecoveryOsStep::NotSelected,
        usb_link: UsbLinkStep::NotChecked,
        expiry: ExpiryStep::NotRun,
        static_subvolumes: StaticStep::NotRun,
        indexed: false,
        report_sent: false,
        errors: vec![why.clone()],
        duration_secs: started.elapsed().as_secs(),
        coverage_message: String::new(),
    };
    match host.record(config, &result) {
        Ok(()) => BackupJobOutcome::Aborted(why),
        Err(e) => {
            let msg = format!("{why}; history not recorded: {e}");
            progress.on_log(LogLevel::Error, &format!("history not recorded: {e}"));
            BackupJobOutcome::Aborted(msg)
        }
    }
}

/// Run one backup job, whoever starts it — `btrdasd backup run` and the GUI
/// (D-Bus helper) both come through here, so they cannot drift apart:
/// locks (decline if a backup is running, wait for a scrub), mount the
/// sources, sync subvolumes, mount the targets, run btrbk, unmount, then
/// report and record.
///
/// A mount point that cannot be released fails the run: its error says
/// `still mounted: <paths>`, and it is in the report and in `backup_runs`
/// (bd DAS-Backup-Manager-5oc). The report is built after the unmount for
/// that reason, as `backup-run.sh` does.
pub fn run_backup_job(
    host: &dyn BackupJobHost,
    config: Config,
    mut options: BackupOptions,
    progress: &dyn ProgressCallback,
) -> BackupJobOutcome {
    // Before the first lock and the first mount: a selection of nothing is
    // refused with nothing touched (bd DAS-Backup-Manager-7tx).
    if let Some(why) = empty_selection(&options).or_else(|| unknown_label(&config, &options)) {
        return BackupJobOutcome::CouldNotStart(why);
    }
    let started = std::time::Instant::now();
    let locks = match host.acquire_locks(progress) {
        Ok(Some(locks)) => locks,
        Ok(None) => return BackupJobOutcome::Declined(host.declined_line()),
        // Cancelled while it waited: it holds nothing, mounted nothing.
        Err(_) if cut_short(progress) => {
            return BackupJobOutcome::CouldNotStart(CANCELLED_WAITING.into());
        }
        Err(e) => {
            return BackupJobOutcome::CouldNotStart(format!("Could not acquire backup locks: {e}"));
        }
    };
    // Every stage below runs to its end; a cancel stops the job at the
    // boundary after it (bd DAS-Backup-Manager-yq2).
    let mut sources = host.mount_sources(&config, progress);
    if stop_requested(progress) {
        return cancel_job(
            host,
            &config,
            &options,
            started,
            (
                "mounting the sources",
                "subvolume sync, target mount, btrbk, report",
            ),
            &mut [&mut sources],
            progress,
        );
    }
    // Same rule on every path: a failed sync never stops the run, but the
    // run's result, record and report all say it failed.
    let (config, sync) = host.sync(&config, options.dry_run, progress);
    options.subvolume_sync = Some(sync);
    if stop_requested(progress) {
        return cancel_job(
            host,
            &config,
            &options,
            started,
            ("the subvolume sync", "target mount, btrbk, report"),
            &mut [&mut sources],
            progress,
        );
    }
    let mut targets = match host.mount_targets(
        &selected_targets_only(&config, &options),
        options.dry_run,
        progress,
        locks.maintenance(),
    ) {
        Ok(targets) => targets,
        Err(e) => {
            let still = sources.release(progress);
            return abort_job(
                host,
                &config,
                &options,
                started,
                with_still_mounted(format!("Mount failed: {e}"), &still),
                progress,
            );
        }
    };
    if stop_requested(progress) {
        return cancel_job(
            host,
            &config,
            &options,
            started,
            ("mounting the targets", "btrbk, report"),
            &mut [&mut targets, &mut sources],
            progress,
        );
    }
    let ran = host.run(&config, &options, progress);
    // Capacity, SMART and the latest snapshots are read now, while the
    // targets are mounted; the report itself is built after the unmount so
    // it can say what was left mounted (backup-run.sh: capture_report_data,
    // then unmount_all).
    let captured = (!options.dry_run && ran.is_ok()).then(|| {
        // The listing reads the run's own selection, so an unselected (and
        // unmounted) target is not read (bd DAS-Backup-Manager-s5jv.6). A
        // selection btrbk cannot be given as filters has failed the run
        // already; the listing then reads every target, as it always did.
        let filters = btrbk_filters(
            &config,
            options.sources.as_deref(),
            options.targets.as_deref(),
            progress,
        )
        .unwrap_or_default();
        host.capture_report(&config, &filters)
    });
    // What clearing other programs' processes did to mount the targets: a
    // stop is a WARN row naming each, a target skipped a FAIL row (the
    // script's CLEAR_NOTES, bd su1b.31).
    let clear_notes = targets.clear_notes();
    let captured = captured.map(|mut data| {
        data.clear_rows = clear_notes.iter().map(mount::ClearNote::row).collect();
        data
    });
    let mut still_mounted = targets.release(progress);
    still_mounted.extend(sources.release(progress));
    let mut result = match ran {
        Ok(result) => result,
        Err(e) => {
            return abort_job(
                host,
                &config,
                &options,
                started,
                with_still_mounted(format!("Backup failed: {e}"), &still_mounted),
                progress,
            );
        }
    };
    if let Some(e) = mount::still_mounted_error(&still_mounted) {
        progress.on_log(LogLevel::Error, &e);
        result.errors.push(e);
        result.success = false;
    }
    for note in clear_notes.iter().filter(|n| n.is_fail()) {
        let msg = format!("target {}: {}", note.label, note.detail);
        progress.on_log(LogLevel::Error, &msg);
        result.errors.push(msg);
        result.success = false;
    }
    if let Some(captured) = &captured {
        let delivery = host.report(&config, &options, &result, captured, progress);
        result.report_sent = delivery.emailed;
        // With email off — or failing — a report that was not written exists
        // nowhere: the run fails, and the row below says why, as in
        // `backup-run.sh` (bd `d1r` N4). An email that fails beside a report
        // that was written stays a warning: the report is on disk.
        if let Some(why) = delivery.lost() {
            let msg = format!("report: {why}");
            progress.on_log(LogLevel::Error, &msg);
            result.errors.push(msg);
            result.success = false;
        }
        // A run that cannot be recorded vanishes from the history while the
        // job reports success: it fails the job, in its errors and its status
        // (bd DAS-Backup-Manager-no4).
        if let Err(e) = host.record(&config, &result) {
            let msg = format!("history not recorded: {e}");
            progress.on_log(LogLevel::Error, &msg);
            result.errors.push(msg);
            result.success = false;
            // The report above was written before the row, so it reads as
            // if the run were recorded. Write and send it again saying it
            // was not, as `backup-run.sh` does (`report_unrecorded_run`, bd
            // DAS-Backup-Manager-4cww).
            let again = host.report(&config, &options, &result, captured, progress);
            result.report_sent = result.report_sent || again.emailed;
            if let Some(why) = again.lost() {
                progress.on_log(
                    LogLevel::Warning,
                    &format!("The report saying this run is not recorded was not saved: {why}"),
                );
            }
        }
    }
    if let Some(sync) = &options.subvolume_sync {
        result.coverage_message = crate::coverage::message_line(sync.coverage.as_ref());
    }
    BackupJobOutcome::Ran(result)
}

/// `config` with only the targets `options` selects, for mounting: an
/// unticked target gets no btrbk write, so it is not mounted either (bd
/// DAS-Backup-Manager-u8kk). Not specified: every target. Every selected
/// label is in the configuration (`unknown_label`, checked before the locks).
fn selected_targets_only(config: &Config, options: &BackupOptions) -> Config {
    targets_named_only(config, options.targets.as_deref())
}

/// `config` with only the targets `named` names (`None`: every target).
fn targets_named_only(config: &Config, named: Option<&[String]>) -> Config {
    let mut selected = config.clone();
    if let Some(named) = named {
        selected.targets.retain(|t| named.contains(&t.label));
    }
    selected
}

/// [`BackupJobHost`] on this machine.
pub struct SystemBackupHost {
    /// The config file sync rewrites and the run reloads.
    pub config_path: std::path::PathBuf,
    pub singleton_lock: std::path::PathBuf,
    pub maintenance_lock: std::path::PathBuf,
    /// Where the job claims the maintenance lock, so a scrub pass lets it go
    /// first (bd DAS-Backup-Manager-su1b.2).
    pub claim: ClaimSite,
    /// Who runs the job — `btrdasd backup run`, or the GUI's — recorded in
    /// the maintenance lock file while it holds the lock.
    pub job: String,
    /// What mails the report. Outside this crate there is no way to set it:
    /// [`SystemBackupHost::new`] makes it [`crate::report::MAILX`], so neither
    /// the CLI nor the D-Bus helper can hand a run another mailer
    /// (bd DAS-Backup-Manager-1x76). This crate's tests set it.
    pub(crate) mailer: std::sync::Arc<dyn crate::report::Mailer>,
}

impl SystemBackupHost {
    /// The production host: the given config, the production lock files,
    /// reports mailed through [`crate::report::MAILX`].
    pub fn new(config_path: &Path, job: &str) -> Self {
        Self {
            config_path: config_path.to_path_buf(),
            singleton_lock: BACKUP_LOCK_PATH.into(),
            maintenance_lock: scrub::MAINTENANCE_LOCK_PATH.into(),
            claim: ClaimSite::production(),
            job: job.to_string(),
            mailer: std::sync::Arc::new(crate::report::MAILX),
        }
    }
}

impl BackupJobHost for SystemBackupHost {
    fn acquire_locks(
        &self,
        progress: &dyn ProgressCallback,
    ) -> Result<Option<Box<dyn HoldsMaintenance>>, String> {
        match acquire_claiming_locks_at(
            &self.singleton_lock,
            &self.maintenance_lock,
            &self.claim,
            &self.job,
            progress,
        ) {
            Ok(BackupLockAttempt::Acquired(locks)) => Ok(Some(locks)),
            Ok(BackupLockAttempt::AlreadyRunning) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn declined_line(&self) -> String {
        declined_line_at(&self.singleton_lock)
    }

    fn mount_sources(&self, config: &Config, progress: &dyn ProgressCallback) -> Box<dyn Release> {
        Box::new(mount::ensure_sources_mounted(config, progress))
    }

    fn sync(
        &self,
        before: &Config,
        dry_run: bool,
        progress: &dyn ProgressCallback,
    ) -> (Config, SyncSection) {
        // A backup run records the coverage check; on a dry run the sync
        // itself never does.
        sync_before_backup(
            &self.config_path,
            before,
            dry_run,
            &crate::caldate::today(),
            &crate::fsutil::SystemRunner,
            &health::is_mountpoint,
            crate::adopt::CoverageMode::Record {
                db: Path::new(&before.general.db_path),
            },
            progress,
        )
    }

    fn mount_targets(
        &self,
        config: &Config,
        dry_run: bool,
        progress: &dyn ProgressCallback,
        held: &MaintenanceHeld,
    ) -> Result<Box<dyn Release>, String> {
        let mount = if dry_run {
            mount::ensure_targets_mounted_dry_run
        } else {
            mount::ensure_targets_mounted
        };
        mount(config, crate::raid_guard::Job::Backup, progress, held)
            .map(|guard| Box::new(guard) as Box<dyn Release>)
            .map_err(|e| e.to_string())
    }

    fn run(
        &self,
        config: &Config,
        options: &BackupOptions,
        progress: &dyn ProgressCallback,
    ) -> Result<BackupResult, String> {
        // The expiry rewrites the config file, so it needs the file's path:
        // the one this job loaded (`run_backup` alone has no path to give).
        let expire = |config: &Config, dry_run: bool| {
            run_steps::expire_at(
                &self.config_path,
                Path::new(&config.general.db_path),
                dry_run,
                &crate::caldate::today(),
                &SystemRunner,
                &health::is_mountpoint,
            )
        };
        let env = StepEnv {
            expire: &expire,
            ..StepEnv::HOST
        };
        run_backup_with(config, options, progress, &env).map_err(|e| e.to_string())
    }

    fn capture_report(&self, config: &Config, filters: &[String]) -> crate::report::ReportData {
        crate::report::capture_report_data(config, filters)
    }

    fn report(
        &self,
        config: &Config,
        options: &BackupOptions,
        result: &BackupResult,
        data: &crate::report::ReportData,
        progress: &dyn ProgressCallback,
    ) -> ReportDelivery {
        deliver_report(config, options, result, data, progress, &*self.mailer)
    }

    fn record(&self, config: &Config, result: &BackupResult) -> Result<(), String> {
        let db = Database::open(&config.general.db_path)
            .map_err(|e| format!("cannot open {}: {e}", config.general.db_path))?;
        crate::report::record_backup_run(&db, result)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn sync_manual(
        &self,
        before: &Config,
        progress: &dyn ProgressCallback,
    ) -> Result<Config, String> {
        sync_for_manual_step(&self.config_path, before, progress)
    }

    fn snapshot(
        &self,
        config: &Config,
        sources: Option<&[String]>,
        progress: &dyn ProgressCallback,
    ) -> Result<Option<usize>, String> {
        create_snapshots(config, sources, progress).map_err(|e| e.to_string())
    }

    fn static_send(
        &self,
        config: &Config,
        dry_run: bool,
        progress: &dyn ProgressCallback,
    ) -> Result<(), String> {
        let sources: Vec<String> = config.sources.iter().map(|s| s.label.clone()).collect();
        let targets: Vec<String> = config.targets.iter().map(|t| t.label.clone()).collect();
        let verify = |t: &[Target], l: &[String]| mount::verify_write_targets(t, l, progress);
        let outcome = static_send::run(
            config,
            &sources,
            &targets,
            dry_run,
            &static_send::Env {
                runner: &SystemRunner,
                is_mountpoint: &health::is_mountpoint,
                verify: &verify,
            },
        );
        for line in outcome.section(dry_run).lines() {
            progress.on_log(LogLevel::Info, line);
        }
        match outcome.failures() {
            failures if failures.is_empty() => Ok(()),
            failures => Err(format!(
                "{}{}",
                static_send::ERROR_PREFIX,
                failures.join("; ")
            )),
        }
    }

    fn send(
        &self,
        config: &Config,
        targets: &[String],
        progress: &dyn ProgressCallback,
    ) -> Result<(usize, u64), String> {
        // The directories the targets receive into, as `run_backup` makes
        // them (bd DAS-Backup-Manager-arx): a target never backed up, or a
        // source sync just adopted, has none, and btrbk then skips that
        // target — "Failed to fetch subvolume detail", exit 10. Only the
        // targets this send writes to; the step verifies them again before
        // btrbk runs.
        let named = step_targets(config, targets).map_err(|e| e.to_string())?;
        mount::create_target_dirs(config, &named, progress)?;
        send_snapshots(config, None, targets, false, progress).map_err(|e| e.to_string())
    }
}

// ---------------------------------------------------------------------------
// `btrdasd recovery-os record` — the recovery-OS step without a backup
// (bd DAS-Backup-Manager-58c8)
// ---------------------------------------------------------------------------

/// The recovery drives `btrdasd recovery-os record` is asked for: every
/// `role = "mirror"` target when `labels` is empty, else exactly those, in
/// config order. A label the config does not have, or one that names a
/// target that is no recovery drive, is refused — before the first lock.
pub fn record_selection(config: &Config, labels: &[String]) -> Result<Config, String> {
    for label in labels {
        match config.targets.iter().find(|t| &t.label == label) {
            None => return Err(format!("no target '{label}' in the configuration")),
            Some(t) if t.role != TargetRole::Mirror => {
                return Err(format!(
                    "target '{label}' is not a recovery drive (role = \"mirror\")"
                ));
            }
            Some(_) => {}
        }
    }
    let wanted: Vec<String> = if labels.is_empty() {
        config.targets.iter().map(|t| t.label.clone()).collect()
    } else {
        labels.to_vec()
    };
    recovery_drives(config, &wanted)
        .ok_or_else(|| "no role = \"mirror\" target in the configuration".to_string())
}

/// Take the locks `recovery-os record` holds: the backup singleton, then the
/// maintenance lock — that order, as every job takes them — neither waited
/// for. `Ok(Err(why))` when either is held: a backup that is running records
/// the drives it mounted itself, and a scrub, a doctor or a recovery-drive
/// session must not have a drive mounted under it.
pub fn try_record_locks_at(
    singleton_path: &Path,
    maintenance_path: &Path,
    job: &str,
) -> Result<Result<Box<dyn HoldsMaintenance>, String>, scrub::ScrubError> {
    let Some(singleton) = SingletonHeld::try_acquire_at(singleton_path, job)? else {
        return Ok(Err(format!(
            "a backup is running ({} is held by {}); it records the recovery drives it mounts",
            singleton_path.display(),
            crate::maintenance::holder_of(singleton_path)
        )));
    };
    let Some(maintenance) = MaintenanceHeld::try_acquire_at(maintenance_path, job)? else {
        return Ok(Err(format!(
            "the DAS maintenance lock {} is held by {}",
            maintenance_path.display(),
            crate::maintenance::holder_of(maintenance_path)
        )));
    };
    Ok(Ok(Box::new(BackupLocks {
        maintenance,
        _singleton: singleton,
    })))
}

/// The host-facing steps of `recovery-os record`. [`record_recovery_os_job`]
/// decides the order and what each outcome means; [`SystemRecordHost`] does
/// each for real, and tests script them.
pub trait RecordHost {
    /// `Ok(Err(why))`: another job holds a lock, and nothing was taken.
    #[allow(clippy::type_complexity)]
    fn acquire_locks(&self) -> Result<Result<Box<dyn HoldsMaintenance>, String>, String>;
    fn mount_targets(
        &self,
        drives: &Config,
        progress: &dyn ProgressCallback,
        held: &MaintenanceHeld,
    ) -> Result<Box<dyn Release>, String>;
    /// Whether a target's mount point is a mount point now.
    fn is_mounted(&self, mount: &Path) -> bool;
    /// Refuse unless each target in `labels` is mounted from the filesystem
    /// it must be ([`mount::verify_write_targets`]).
    fn verify(
        &self,
        drives: &Config,
        labels: &[String],
        progress: &dyn ProgressCallback,
    ) -> Result<(), String>;
    /// Read the drives' OSes and write the state file.
    fn record(&self, drives: &Config, progress: &dyn ProgressCallback) -> recovery_os::Recording;
}

/// How `recovery-os record` ended.
#[derive(Debug)]
pub enum RecordOutcome {
    /// Refused before any lock: an unknown label, or none to record.
    CouldNotStart(String),
    /// A lock was held: nothing was mounted or written.
    Deferred(String),
    /// It began and stopped on a drive's state — none would mount, or one
    /// is not the filesystem it must be — and recorded nothing.
    Aborted(String),
    /// The drives that mounted were read, and the record written (unless
    /// the recording says it could not be).
    Ran {
        recording: recovery_os::Recording,
        /// Asked for, and not mounted: its earlier record is kept.
        not_mounted: Vec<String>,
        /// Mounted by this command and left mounted.
        still_mounted: Vec<String>,
    },
}

impl RecordOutcome {
    /// The doctor's rule, as `backup run` keeps it: **0** every drive asked
    /// for was recorded (a stale one, or a WARNING, is a finding, not a
    /// failure); **75** deferred, a lock was held (`EX_TEMPFAIL`, as `walk
    /// --no-wait` and `setup` exit); **1** could not start; **3** it began
    /// and a drive was not mounted, not read, not recorded, or left mounted.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::CouldNotStart(_) => 1,
            Self::Deferred(_) => crate::maintenance::DEFERRED_EXIT_CODE,
            Self::Aborted(_) => 3,
            Self::Ran {
                recording,
                not_mounted,
                still_mounted,
            } => {
                if recording.status == RecordStatus::Fail
                    || !not_mounted.is_empty()
                    || !still_mounted.is_empty()
                {
                    3
                } else {
                    0
                }
            }
        }
    }
}

impl RecordOutcome {
    /// Whether the job succeeded (exactly when [`Self::exit_code`] is 0), and
    /// the line that says how it ended: what the GUI shows when a record job
    /// finishes. A deferral is not a success: nothing was recorded.
    pub fn finish_line(&self) -> (bool, String) {
        let line = match self {
            Self::CouldNotStart(why) | Self::Aborted(why) => why.clone(),
            Self::Deferred(why) => format!("Deferred: {why}; nothing was mounted"),
            Self::Ran {
                recording,
                not_mounted,
                still_mounted,
            } => {
                let mut line = format!(
                    "Recovery OS: {}  ({})",
                    recording.status.word(),
                    recording.detail
                );
                if !not_mounted.is_empty() {
                    line.push_str(&format!("; not mounted: {}", not_mounted.join(", ")));
                }
                with_still_mounted(line, still_mounted)
            }
        };
        (self.exit_code() == 0, line)
    }
}

/// `btrdasd recovery-os record`: refuse an unknown label, take the backup
/// singleton and the maintenance lock (defer if either is held), mount the
/// recovery drives asked for, check each mounted one is the filesystem it
/// must be, read and record them, and unmount exactly what was mounted.
pub fn record_recovery_os_job(
    host: &dyn RecordHost,
    config: &Config,
    labels: &[String],
    progress: &dyn ProgressCallback,
) -> RecordOutcome {
    let drives = match record_selection(config, labels) {
        Ok(drives) => drives,
        Err(why) => return RecordOutcome::CouldNotStart(why),
    };
    let locks = match host.acquire_locks() {
        Ok(Ok(locks)) => locks,
        Ok(Err(why)) => return RecordOutcome::Deferred(why),
        Err(e) => return RecordOutcome::CouldNotStart(format!("could not take the locks: {e}")),
    };
    let mut guard = match host.mount_targets(&drives, progress, locks.maintenance()) {
        Ok(guard) => guard,
        Err(e) => return RecordOutcome::Aborted(format!("Mount failed: {e}")),
    };
    let (mut mounted, mut not_mounted) = (Vec::new(), Vec::new());
    for t in &drives.targets {
        if host.is_mounted(Path::new(&t.mount)) {
            mounted.push(t.label.clone());
        } else {
            not_mounted.push(t.label.clone());
        }
    }
    let refusal = if mounted.is_empty() {
        Some(format!(
            "no recovery drive is mounted (not mounted: {})",
            not_mounted.join(", ")
        ))
    } else {
        host.verify(&drives, &mounted, progress)
            .err()
            .map(|e| format!("refusing to record: {e}"))
    };
    if let Some(why) = refusal {
        let still = guard.release(progress);
        return RecordOutcome::Aborted(with_still_mounted(why, &still));
    }
    let recording = host.record(&drives, progress);
    let still_mounted = guard.release(progress);
    RecordOutcome::Ran {
        recording,
        not_mounted,
        still_mounted,
    }
}

/// `drives` with `ro` added to `[das].mount_opts`: the record step only
/// reads the recovery OSes, and a read-only mount makes that the kernel's
/// guarantee rather than the code's (bd DAS-Backup-Manager-sp78.17). A drive
/// already mounted is used as it is.
fn mounted_read_only(drives: &Config) -> Config {
    let mut ro = drives.clone();
    let opts = &mut ro.das.mount_opts;
    if !opts.split(',').any(|o| o.trim() == "ro") {
        if opts.trim().is_empty() {
            *opts = "ro".into();
        } else {
            opts.push_str(",ro");
        }
    }
    ro
}

/// [`RecordHost`] on this machine.
pub struct SystemRecordHost {
    /// Recorded in the maintenance lock file as its holder.
    pub job: String,
}

impl RecordHost for SystemRecordHost {
    fn acquire_locks(&self) -> Result<Result<Box<dyn HoldsMaintenance>, String>, String> {
        try_record_locks_at(
            Path::new(BACKUP_LOCK_PATH),
            Path::new(scrub::MAINTENANCE_LOCK_PATH),
            &self.job,
        )
        .map_err(|e| e.to_string())
    }

    fn mount_targets(
        &self,
        drives: &Config,
        progress: &dyn ProgressCallback,
        held: &MaintenanceHeld,
    ) -> Result<Box<dyn Release>, String> {
        mount::ensure_targets_mounted(
            &mounted_read_only(drives),
            crate::raid_guard::Job::RecoveryOsRecord,
            progress,
            held,
        )
        .map(|guard| Box::new(guard) as Box<dyn Release>)
        .map_err(|e| e.to_string())
    }

    fn is_mounted(&self, mount: &Path) -> bool {
        health::is_mountpoint(mount)
    }

    fn verify(
        &self,
        drives: &Config,
        labels: &[String],
        progress: &dyn ProgressCallback,
    ) -> Result<(), String> {
        mount::verify_write_targets(&drives.targets, labels, progress)
    }

    fn record(&self, drives: &Config, progress: &dyn ProgressCallback) -> recovery_os::Recording {
        record_recovery_os(drives, progress)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// bd DAS-Backup-Manager-sp78.14: the usage line sums what was read and
    /// counts what was not, never folding an unread target into the sum.
    #[test]
    fn usage_text_sums_the_read_targets_and_names_the_unread_ones() {
        let usage: TargetUsage =
            [("a".to_string(), Some(1000)), ("b".to_string(), Some(24))].into();
        assert_eq!(usage_text(&usage), "1024 bytes");
        let usage: TargetUsage = [
            ("a".to_string(), Some(1000)),
            ("b".to_string(), None),
            ("c".to_string(), None),
        ]
        .into();
        assert_eq!(usage_text(&usage), "1000 bytes (2 target(s) unreadable)");
    }

    #[test]
    fn the_record_step_mounts_its_drives_read_only() {
        let mut drives = make_test_config();
        for (given, want) in [
            ("degraded,noatime", "degraded,noatime,ro"),
            ("", "ro"),
            ("noatime,ro", "noatime,ro"),
        ] {
            drives.das.mount_opts = given.into();
            assert_eq!(mounted_read_only(&drives).das.mount_opts, want, "{given:?}");
        }
        assert_eq!(
            drives.das.mount_opts, "noatime,ro",
            "the caller's config is not changed"
        );
    }

    // --- manual-backup interlock (bd DAS-Backup-Manager-pe6) ----------------

    #[test]
    fn manual_backup_declines_when_another_backup_holds_the_singleton() {
        // A second backup is redundant, not merely late, so it declines rather
        // than queueing — matching `flock -n` in backup-run.sh.
        let dir = tempfile::tempdir().unwrap();
        let singleton = dir.path().join("backup.lock");
        let maintenance = dir.path().join("maintenance.lock");
        let held = scrub::FileLock::try_acquire(&singleton).unwrap();
        assert!(held.is_some(), "fixture must hold the singleton");

        let progress = crate::progress::NullProgress;
        match acquire_manual_locks_at(&singleton, &maintenance, "btrdasd backup send", &progress)
            .unwrap()
        {
            BackupLockAttempt::AlreadyRunning => {}
            BackupLockAttempt::Acquired(_) => panic!("two backups acquired at once"),
        }
    }

    #[test]
    fn manual_backup_records_itself_as_the_singletons_holder_and_empties_it_on_release() {
        // bd DAS-Backup-Manager-al9: backup-run.sh reads this record to tell a
        // backup (skip) from setup or a config edit (wait).
        let dir = tempfile::tempdir().unwrap();
        let singleton = dir.path().join("backup.lock");
        let maintenance = dir.path().join("maintenance.lock");
        let progress = crate::progress::NullProgress;
        let locks = match acquire_manual_locks_at(
            &singleton,
            &maintenance,
            "btrdasd backup run",
            &progress,
        )
        .unwrap()
        {
            BackupLockAttempt::Acquired(locks) => locks,
            BackupLockAttempt::AlreadyRunning => panic!("declined with nothing held"),
        };
        assert_eq!(
            std::fs::read_to_string(&singleton).unwrap(),
            format!("btrdasd backup run pid {}\n", std::process::id()),
        );
        assert_eq!(
            crate::maintenance::holder_of(&singleton),
            format!("btrdasd backup run pid {}", std::process::id()),
        );
        drop(locks);
        assert_eq!(
            std::fs::read_to_string(&singleton).unwrap(),
            "",
            "a finished job is never named as the holder"
        );
        assert!(scrub::FileLock::try_acquire(&singleton).unwrap().is_some());
    }

    #[test]
    fn the_cli_declining_line_names_the_holder() {
        let dir = tempfile::tempdir().unwrap();
        let singleton = dir.path().join("backup.lock");
        let held = SingletonHeld::try_acquire_at(&singleton, "btrdasd setup")
            .unwrap()
            .unwrap();
        assert_eq!(
            declined_line_at(&singleton),
            format!(
                "A backup is already running — declining ({} is held by btrdasd setup pid {}).",
                singleton.display(),
                std::process::id()
            )
        );
        drop(held);
    }

    #[test]
    fn a_gui_job_declined_by_setup_says_setup_holds_the_lock_not_a_backup() {
        // The GUI's finish text for a job that met a held singleton names its
        // holder, as the CLI's line does (bd DAS-Backup-Manager-896).
        let dir = tempfile::tempdir().unwrap();
        let host = SystemBackupHost {
            config_path: dir.path().join("config.toml"),
            singleton_lock: dir.path().join("backup.lock"),
            maintenance_lock: dir.path().join("maintenance.lock"),
            claim: ClaimSite {
                path: dir.path().join("claim.lock"),
                answer_within: std::time::Duration::from_secs(180),
            },
            job: "btrdasd-helper BackupRun job".into(),
            mailer: std::sync::Arc::new(crate::report::RecordingMailer::accepting()),
        };
        let _held = SingletonHeld::try_acquire_at(&host.singleton_lock, "btrdasd setup --upgrade")
            .unwrap()
            .unwrap();
        let outcome = run_backup_job(
            &host,
            make_test_config(),
            BackupOptions::default(),
            &TestProgress::new(),
        );
        assert!(matches!(outcome, BackupJobOutcome::Declined(_)));
        let (ok, line) = outcome.finish_line(false);
        assert!(!ok);
        assert!(line.contains("btrdasd setup --upgrade pid"), "{line}");
        assert!(
            line.contains(&host.singleton_lock.display().to_string()),
            "{line}"
        );
    }

    #[test]
    fn a_declined_manual_backup_leaves_the_holders_record_alone() {
        // Every opener is `truncate(false)`: a job that does not get the lock
        // must not empty the record of the one that has it.
        let dir = tempfile::tempdir().unwrap();
        let singleton = dir.path().join("backup.lock");
        let maintenance = dir.path().join("maintenance.lock");
        let held = SingletonHeld::try_acquire_at(&singleton, "btrdasd setup --upgrade")
            .unwrap()
            .expect("fixture must hold the singleton");
        let record = format!("btrdasd setup --upgrade pid {}\n", std::process::id());

        let progress = crate::progress::NullProgress;
        assert!(matches!(
            acquire_manual_locks_at(&singleton, &maintenance, "btrdasd backup run", &progress)
                .unwrap(),
            BackupLockAttempt::AlreadyRunning
        ));
        assert_eq!(std::fs::read_to_string(&singleton).unwrap(), record);
        assert!(
            SingletonHeld::try_acquire_at(&singleton, "config edit")
                .unwrap()
                .is_none()
        );
        assert_eq!(std::fs::read_to_string(&singleton).unwrap(), record);
        drop(held);
    }

    #[test]
    fn recovery_os_record_locks_record_the_job_and_a_refusal_names_the_holder() {
        let dir = tempfile::tempdir().unwrap();
        let singleton = dir.path().join("backup.lock");
        let maintenance = dir.path().join("maintenance.lock");
        let locks = try_record_locks_at(&singleton, &maintenance, "btrdasd recovery-os record")
            .unwrap()
            .expect("free locks");
        assert_eq!(
            std::fs::read_to_string(&singleton).unwrap(),
            format!("btrdasd recovery-os record pid {}\n", std::process::id()),
        );
        let why = match try_record_locks_at(&singleton, &maintenance, "btrdasd recovery-os record")
            .unwrap()
        {
            Err(why) => why,
            Ok(_) => panic!("two holders of one singleton"),
        };
        assert!(
            why.contains(&format!(
                "held by btrdasd recovery-os record pid {}",
                std::process::id()
            )),
            "{why}"
        );
        drop(locks);
        assert_eq!(std::fs::read_to_string(&singleton).unwrap(), "");
    }

    // --- the claim (bd DAS-Backup-Manager-su1b.2, step A6) ----------------

    fn claim_site(dir: &Path, answer_within: std::time::Duration) -> ClaimSite {
        ClaimSite {
            path: dir.join("claim.lock"),
            answer_within,
        }
    }

    /// How long a test waits for a thread it spawned to reach a lock: long,
    /// because CI's runner also runs the mutation shards.
    const THREAD_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

    fn wait_for(limit: std::time::Duration, what: &str, f: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + limit;
        while !f() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A backup that finds the maintenance lock held claims it for as long
    /// as it waits, records itself in the claim, and lets the claim go the
    /// moment it holds the lock: nothing it does afterwards keeps a scrub
    /// paused.
    #[test]
    fn a_waiting_backup_claims_the_lock_and_lets_the_claim_go_once_it_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let (singleton, maintenance) = (dir.path().join("backup.lock"), dir.path().join("m.lock"));
        let site = claim_site(dir.path(), std::time::Duration::from_secs(60));
        let scrub = MaintenanceHeld::try_acquire_at(&maintenance, "btrdasd scrub run")
            .unwrap()
            .unwrap();
        let (s2, m2, c2) = (singleton.clone(), maintenance.clone(), site.clone());
        let backup = std::thread::spawn(move || {
            let progress = crate::progress::NullProgress;
            match acquire_claiming_locks_at(&s2, &m2, &c2, "btrdasd backup run", &progress).unwrap()
            {
                BackupLockAttempt::Acquired(locks) => {
                    let claimed = crate::maintenance::claim_is_held(&c2.path).unwrap();
                    drop(locks);
                    claimed
                }
                BackupLockAttempt::AlreadyRunning => panic!("nothing else runs"),
            }
        });
        wait_for(THREAD_WAIT, "the claim", || {
            crate::maintenance::claim_is_held(&site.path).unwrap()
        });
        assert_eq!(
            std::fs::read_to_string(&site.path).unwrap(),
            format!("btrdasd backup run pid {}\n", std::process::id())
        );
        drop(scrub);
        assert!(
            !backup.join().unwrap(),
            "the claim is let go once the maintenance lock is held"
        );
        assert!(!crate::maintenance::claim_is_held(&site.path).unwrap());
    }

    /// A free lock: claimed and let go at once, never left behind.
    #[test]
    fn a_backup_that_finds_the_lock_free_leaves_no_claim() {
        let dir = tempfile::tempdir().unwrap();
        let site = claim_site(dir.path(), std::time::Duration::from_secs(60));
        let attempt = acquire_claiming_locks_at(
            &dir.path().join("backup.lock"),
            &dir.path().join("m.lock"),
            &site,
            "btrdasd backup send",
            &crate::progress::NullProgress,
        )
        .unwrap();
        assert!(matches!(attempt, BackupLockAttempt::Acquired(_)));
        assert!(site.path.exists(), "the claim was taken");
        assert!(!crate::maintenance::claim_is_held(&site.path).unwrap());
    }

    /// A GUI job cancelled while it waits lets the claim go with the
    /// singleton: a cancelled job never keeps a scrub paused.
    #[test]
    fn a_cancelled_wait_lets_the_claim_go() {
        let dir = tempfile::tempdir().unwrap();
        let (singleton, maintenance) = (dir.path().join("backup.lock"), dir.path().join("m.lock"));
        let site = claim_site(dir.path(), std::time::Duration::from_secs(60));
        let _scrub = MaintenanceHeld::try_acquire_at(&maintenance, "btrdasd scrub run")
            .unwrap()
            .unwrap();
        let progress = std::sync::Arc::new(TestProgress::cancellable());
        let (s2, m2, c2, p2) = (
            singleton.clone(),
            maintenance.clone(),
            site.clone(),
            progress.clone(),
        );
        let backup = std::thread::spawn(move || {
            acquire_claiming_locks_at(&s2, &m2, &c2, "btrdasd-helper BackupRun job", &*p2).is_err()
        });
        wait_for(THREAD_WAIT, "the claim", || {
            crate::maintenance::claim_is_held(&site.path).unwrap()
        });
        progress.cancel.as_ref().unwrap().cancel();
        assert!(
            backup.join().unwrap(),
            "a cancelled wait is an error, as before"
        );
        assert!(!crate::maintenance::claim_is_held(&site.path).unwrap());
        assert!(scrub::FileLock::try_acquire(&singleton).unwrap().is_some());
    }

    /// A claim nobody answers (the holder is not a scrub that yields): one
    /// warning naming the holder after the interval, and the backup keeps
    /// waiting, then runs once the lock is free.
    #[test]
    fn an_unanswered_claim_warns_once_and_the_backup_keeps_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let (singleton, maintenance) = (dir.path().join("backup.lock"), dir.path().join("m.lock"));
        let site = claim_site(dir.path(), std::time::Duration::from_millis(100));
        let vm = MaintenanceHeld::try_acquire_at(&maintenance, "recovery-os-vm.sh session")
            .unwrap()
            .unwrap();
        let progress = std::sync::Arc::new(TestProgress::new());
        let (s2, m2, c2, p2) = (
            singleton.clone(),
            maintenance.clone(),
            site.clone(),
            progress.clone(),
        );
        let backup = std::thread::spawn(move || {
            matches!(
                acquire_claiming_locks_at(&s2, &m2, &c2, "btrdasd backup run", &*p2).unwrap(),
                BackupLockAttempt::Acquired(_)
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(600));
        assert!(!backup.is_finished(), "it keeps waiting");
        let warnings: Vec<String> = progress
            .logs
            .lock()
            .unwrap()
            .iter()
            .filter(|(level, _)| *level == LogLevel::Warning)
            .map(|(_, m)| m.clone())
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains(&format!(
                "recovery-os-vm.sh session pid {}",
                std::process::id()
            )),
            "{}",
            warnings[0]
        );
        drop(vm);
        assert!(backup.join().unwrap());
    }

    /// A claim lock that cannot be opened costs the backup its claim, never
    /// its run: a warning, and the backup waits as it always did — as
    /// `backup-run.sh`'s `acquire_claim` does. The claim decides only how soon
    /// a scrub lets go, never whether the backup may run.
    #[test]
    fn a_claim_that_cannot_be_taken_is_a_warning_and_the_backup_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), "").unwrap();
        let site = ClaimSite {
            path: dir.path().join("file").join("claim.lock"),
            answer_within: std::time::Duration::from_secs(60),
        };
        let progress = TestProgress::new();
        let attempt = acquire_claiming_locks_at(
            &dir.path().join("backup.lock"),
            &dir.path().join("m.lock"),
            &site,
            "btrdasd backup run",
            &progress,
        )
        .expect("the backup still runs");
        assert!(matches!(attempt, BackupLockAttempt::Acquired(_)));
        let logs = progress.logs.lock().unwrap();
        assert!(
            logs.iter().any(|(level, m)| *level == LogLevel::Warning
                && m.contains("could not claim")
                && m.contains("claim.lock")),
            "{logs:?}"
        );
    }

    /// `backup boot-archive` is not a backup the operator lets pause a scrub:
    /// the plain locks never claim.
    #[test]
    fn the_plain_manual_locks_never_claim() {
        let dir = tempfile::tempdir().unwrap();
        let (singleton, maintenance) = (dir.path().join("backup.lock"), dir.path().join("m.lock"));
        let claim = dir.path().join("claim.lock");
        let scrub = MaintenanceHeld::try_acquire_at(&maintenance, "btrdasd scrub run")
            .unwrap()
            .unwrap();
        let (s2, m2) = (singleton.clone(), maintenance.clone());
        let backup = std::thread::spawn(move || {
            let progress = crate::progress::NullProgress;
            matches!(
                acquire_manual_locks_at(&s2, &m2, "btrdasd backup boot-archive", &progress)
                    .unwrap(),
                BackupLockAttempt::Acquired(_)
            )
        });
        // Read the holder's record; never probe by taking the lock. A probe
        // that got it as the thread asked made the backup decline, and this
        // waited for nothing (CI, 2026-11-25 and 2026-12-26).
        let record = format!("btrdasd backup boot-archive pid {}\n", std::process::id());
        wait_for(THREAD_WAIT, "the waiter", || {
            std::fs::read_to_string(&singleton).is_ok_and(|text| text == record)
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!claim.exists(), "no claim is ever opened");
        drop(scrub);
        assert!(backup.join().unwrap());
    }

    /// The host a CLI or GUI backup runs on claims the production claim lock.
    #[test]
    fn the_backup_host_claims_the_production_claim_lock() {
        let host = SystemBackupHost::new(Path::new("/etc/das-backup/config.toml"), "x");
        assert_eq!(host.claim, ClaimSite::production());
        assert_eq!(
            ClaimSite::production().path,
            Path::new("/run/das-maintenance-claim.lock")
        );
        assert_eq!(
            ClaimSite::production().answer_within,
            std::time::Duration::from_secs(180)
        );
    }

    #[test]
    fn manual_backup_acquires_when_nothing_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let maintenance = dir.path().join("maintenance.lock");
        let progress = crate::progress::NullProgress;
        match acquire_manual_locks_at(
            &dir.path().join("backup.lock"),
            &maintenance,
            "btrdasd backup send",
            &progress,
        )
        .unwrap()
        {
            BackupLockAttempt::Acquired(locks) => {
                assert_eq!(locks.maintenance().path(), maintenance);
                assert_eq!(
                    std::fs::read_to_string(&maintenance).unwrap(),
                    format!("btrdasd backup send pid {}\n", std::process::id()),
                    "the job is recorded as the maintenance lock's holder"
                );
            }
            BackupLockAttempt::AlreadyRunning => panic!("declined with nothing held"),
        }
    }
    use crate::config::{
        Boot, Config, Das, Doctor, Email, General, Gui, Init, InitSystem, Retention, Schedule,
        Scrub, Source, SubvolConfig, Target, TargetRole,
    };
    use crate::progress::TestProgress;

    // Build a minimal Config suitable for unit tests.
    fn make_test_config() -> Config {
        Config {
            restore: crate::config::Restore::default(),
            recovery_os: crate::config::RecoveryOs::default(),
            general: General {
                version: "0.6.0".into(),
                install_prefix: "/usr".into(),
                // Inside a directory that does not exist: no test can open,
                // create or share it (review round 1, bd sp78.1).
                db_path: "/nonexistent/das-backup-tests/index.db".into(),
                log_file: "/tmp/test.log".into(),
                growth_log: "/tmp/growth.log".into(),
                last_report: "/tmp/last-report.txt".into(),
                btrbk_conf: "/nonexistent/btrbk.conf".into(),
                recovery_drive: false,
            },
            init: Init {
                system: InitSystem::Systemd,
            },
            schedule: Schedule {
                incremental: "03:00".into(),
                full: "Sun 04:00".into(),
                randomized_delay_min: 30,
            },
            das: Das::default(),
            boot: Boot {
                enabled: true,
                subvolumes: vec!["@".into(), "@home".into()],
                archive_retention_days: 365,
            },
            scrub: Scrub::default(),
            doctor: Doctor::default(),
            subvolumes: crate::config::Subvolumes::default(),
            sources: vec![
                Source {
                    label: "nvme-root".into(),
                    volume: "/.btrfs-nvme".into(),
                    subvolumes: vec![
                        SubvolConfig {
                            name: "@".into(),
                            snapshot_name: None,
                            ..Default::default()
                        },
                        SubvolConfig {
                            name: "@home".into(),
                            snapshot_name: None,
                            ..Default::default()
                        },
                    ],
                    device: "/dev/nvme0n1p2".into(),
                    snapshot_dir: ".btrbk-snapshots".into(),
                    // The target is /proc; `self` already exists there, so
                    // the target-directory step has nothing to create and a
                    // test never writes under a real mount point.
                    target_subdirs: vec!["self".into()],
                    target_labels: vec![],
                    static_subvolumes: Vec::new(),
                },
                Source {
                    label: "other-src".into(),
                    volume: "/.btrfs-other".into(),
                    subvolumes: vec![SubvolConfig {
                        name: "@special".into(),
                        snapshot_name: None,
                        ..Default::default()
                    }],
                    device: "/dev/sdb".into(),
                    snapshot_dir: ".btrbk-snapshots".into(),
                    // The target is /proc; `self` already exists there, so
                    // the target-directory step has nothing to create and a
                    // test never writes under a real mount point.
                    target_subdirs: vec!["self".into()],
                    target_labels: vec![],
                    static_subvolumes: Vec::new(),
                },
            ],
            targets: vec![Target {
                label: "primary-22tb".into(),
                serial: "TESTSERIAL".into(),
                serials: vec!["TESTSERIAL".into()],
                mount_uuid: None,
                // Use a path that's definitely mounted in any Linux test environment.
                mount: "/proc".into(),
                role: TargetRole::Primary,
                retention: Retention {
                    weekly: 4,
                    monthly: 2,
                    daily: 365,
                    yearly: 4,
                },
                display_name: "Test 22TB".into(),
                esp_partuuid: None,
            }],
            // Unreachable: a test never names the live relay's port, so not
            // even a broken guard could hand it a report (bd 1x76).
            email: Email {
                smtp_host: "127.0.0.1".into(),
                smtp_port: 1,
                ..Email::default()
            },
            gui: Gui::default(),
        }
    }

    // -----------------------------------------------------------------
    // parse_btrbk_snapshot_count
    // -----------------------------------------------------------------

    #[test]
    fn test_parse_btrbk_snapshot_count() {
        // btrbk marks created snapshots with +++
        let output = "\
+++ /.btrfs-nvme/.btrbk-snapshots/root.20260228T030012
+++ /.btrfs-nvme/.btrbk-snapshots/home.20260228T030012
>>> /mnt/backup/nvme/root.20260228T030012
=== /.btrfs-nvme/.btrbk-snapshots/root.20260227T030012
--- /.btrfs-nvme/.btrbk-snapshots/root.20260220T030012
";
        let count = parse_btrbk_snapshot_count(output);
        assert_eq!(count, 2, "should count 2 +++ lines, got {count}");
    }

    /// btrbk's summary opens with a legend whose lines are its markers,
    /// indented: `    +++  created subvolume (source snapshot)`. Counted, it
    /// made every count from the markers one snapshot and two sends too
    /// many (seen 2026-11-10: 7 created, "Created 8 snapshots"). An entry
    /// starts at column 0.
    #[test]
    fn the_summary_legend_is_not_counted_as_snapshots_or_sends() {
        let output = "\
Options:
    preserve-snapshots: Preserved all snapshots

Legend:
    ===  up-to-date subvolume (source snapshot)
    +++  created subvolume (source snapshot)
    ---  deleted subvolume
    ***  received subvolume (non-incremental)
    >>>  received subvolume (incremental)
--------------------------------------------------------------------------------
/vol/@
+++ /vol/.btrbk-snapshots/root.20261110T0924
>>> /mnt/t/vol/root.20261110T0924
/vol/@home
+++ /vol/.btrbk-snapshots/home.20261110T0924
";
        assert_eq!(parse_btrbk_snapshot_count(output), 2);
        assert_eq!(parse_btrbk_send_count(output), 1);
    }

    #[test]
    fn test_parse_btrbk_snapshot_count_empty() {
        assert_eq!(parse_btrbk_snapshot_count(""), 0);
    }

    #[test]
    fn test_parse_btrbk_snapshot_count_no_snapshots() {
        let output = "=== up-to-date\n--- deleted old\n";
        assert_eq!(parse_btrbk_snapshot_count(output), 0);
    }

    #[test]
    fn test_parse_btrbk_send_count() {
        // btrbk marks incremental sends with >>> and full sends with ***
        let output = "\
+++ /.btrfs-nvme/.btrbk-snapshots/root.20260302T0835
>>> /mnt/backup-22tb/nvme/root.20260302T0835
>>> /mnt/backup-system-recovery-B/nvme/root.20260302T0835
*** /mnt/backup-system-recovery-A/nvme/root.20260302T0835
=== /.btrfs-nvme/.btrbk-snapshots/home.20260302T0828
--- /mnt/backup-22tb/nvme/root.20260220T030012
";
        let count = parse_btrbk_send_count(output);
        assert_eq!(count, 3, "should count 2 >>> + 1 ***, got {count}");
    }

    #[test]
    fn test_parse_btrbk_send_count_none() {
        let output = "+++ snapshot\n=== up-to-date\n--- deleted\n";
        assert_eq!(parse_btrbk_send_count(output), 0);
    }

    // -----------------------------------------------------------------
    // parse_btrbk_size_field
    // -----------------------------------------------------------------

    #[test]
    fn test_parse_size_field_incremental() {
        let line = "*** /mnt/backup-22tb/nvme/root.20260302T0835 (incremental, 45.3 MiB)";
        let bytes = parse_btrbk_size_field(line);
        // 45.3 * 1_048_576 = 47_508_377
        assert!(bytes > 47_000_000 && bytes < 48_000_000, "got {bytes}");
    }

    #[test]
    fn test_parse_size_field_full_send() {
        let line = ">>> /mnt/backup-22tb/nvme/root.20260302T0835 (full send, 1.2 GiB)";
        let bytes = parse_btrbk_size_field(line);
        // 1.2 * 1_073_741_824 = 1_288_490_188
        assert!(
            bytes > 1_200_000_000 && bytes < 1_400_000_000,
            "got {bytes}"
        );
    }

    #[test]
    fn test_parse_size_field_no_parens() {
        let line = ">>> /mnt/backup-22tb/nvme/root.20260302T0835";
        assert_eq!(parse_btrbk_size_field(line), 0);
    }

    #[test]
    fn test_parse_size_field_no_size_in_parens() {
        let line = ">>> /mnt/backup-22tb/nvme/root.20260302T0835 (incremental)";
        assert_eq!(parse_btrbk_size_field(line), 0);
    }

    // -----------------------------------------------------------------
    // format_timestamp
    // -----------------------------------------------------------------

    #[test]
    fn test_format_timestamp() {
        let ts = format_timestamp();
        // Must match YYYYMMDDTHHMMSS: 15 chars, digit positions, 'T' at index 8.
        assert_eq!(ts.len(), 15, "timestamp length must be 15, got '{ts}'");
        assert_eq!(&ts[8..9], "T", "char at index 8 must be 'T', got '{ts}'");
        // All other characters must be ASCII digits.
        for (i, ch) in ts.chars().enumerate() {
            if i == 8 {
                continue;
            }
            assert!(
                ch.is_ascii_digit(),
                "char {i} ('{ch}') must be a digit in '{ts}'"
            );
        }
        // Year must be >= 2026 (this test was written in 2026).
        let year: u32 = ts[0..4].parse().expect("year must be numeric");
        assert!(year >= 2026, "year {year} should be >= 2026");
    }

    // -----------------------------------------------------------------
    // Dry-run: no commands spawned
    // -----------------------------------------------------------------

    #[test]
    fn test_dry_run_doesnt_execute() {
        let config = make_test_config();
        let options = BackupOptions {
            dry_run: true,
            ..Default::default()
        };
        let progress = TestProgress::new();

        let result = run_backup_with(
            &config,
            &options,
            &progress,
            &env(&Scripted::from_owned(vec![])),
        )
        .expect("dry_run should succeed even with non-existent btrbk.conf");

        assert!(result.success, "dry_run result must be success");
        assert_eq!(
            result.snapshots_created,
            Some(0),
            "dry_run must create 0 snapshots"
        );
        assert_eq!(
            result.snapshots_sent,
            Some(0),
            "dry_run must send 0 snapshots"
        );
        assert_eq!(result.bytes_sent, Some(0));
        assert_eq!(result.boot, BootStep::NotSelected);

        // Verify at least one DRY RUN log message was emitted.
        let logs = progress.logs.lock().unwrap();
        assert!(
            logs.iter().any(|(_, msg)| msg.contains("DRY RUN")),
            "expected DRY RUN log message, got: {logs:?}"
        );

        // run_backup is a step of a job, not the job: it does not end it.
        // `run_backup_job`'s caller does, once (bd DAS-Backup-Manager-6bp).
        assert!(
            progress.completed.lock().unwrap().is_none(),
            "run_backup must not call on_complete"
        );
    }

    // -----------------------------------------------------------------
    // No targets mounted -> error (non dry-run)
    // -----------------------------------------------------------------

    #[test]
    fn test_run_backup_checks_mounted_targets() {
        let mut config = make_test_config();
        // Override target mount to something that cannot be mounted.
        config.targets[0].mount = "/nonexistent/das/mount".into();

        let options = BackupOptions {
            dry_run: false,
            ..Default::default()
        };
        let progress = TestProgress::new();

        let result = run_backup_with(
            &config,
            &options,
            &progress,
            &env(&Scripted::from_owned(vec![])),
        );
        assert!(result.is_err(), "must fail when no targets are mounted");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.to_lowercase().contains("no backup targets"),
            "error message must mention targets, got: '{err_msg}'"
        );
    }

    // -----------------------------------------------------------------
    // Existing tests (unchanged)
    // -----------------------------------------------------------------

    #[test]
    fn backup_options_defaults() {
        let opts = BackupOptions::default();
        assert!(opts.mode.is_none());
        assert!(
            opts.sources.is_none(),
            "not specified is not an empty selection"
        );
        assert!(opts.targets.is_none());
        assert!(!opts.dry_run);
        assert_eq!(opts.steps, BtrbkSteps::SnapshotAndSend);
        assert!(!opts.boot_archive);
        assert!(!opts.index_after);
        assert!(!opts.email_report);
    }

    #[test]
    fn backup_mode_equality() {
        assert_eq!(BackupMode::Incremental, BackupMode::Incremental);
        assert_ne!(BackupMode::Incremental, BackupMode::Full);
    }

    // -----------------------------------------------------------------
    // Throughput parsing
    // -----------------------------------------------------------------

    #[test]
    fn test_parse_throughput_mib_s_glued() {
        // "22.3MiB/s" glued token
        let bps = parse_glued_throughput("22.3MiB/s");
        assert!(bps.is_some());
        let bps = bps.unwrap();
        assert!(
            bps > 20_000_000 && bps < 25_000_000,
            "22.3 MiB/s ~ {bps} B/s"
        );
    }

    #[test]
    fn test_parse_throughput_line_spaced() {
        // "send 22.3 MiB/s" with space between value and unit
        let bps = parse_throughput_line("send 22.3 MiB/s");
        assert!(
            bps > 20_000_000 && bps < 25_000_000,
            "22.3 MiB/s ~ {bps} B/s"
        );
    }

    #[test]
    fn test_parse_throughput_line_no_throughput() {
        assert_eq!(parse_throughput_line("Snapshot /.btrfs/root.20260228"), 0);
    }

    // -----------------------------------------------------------------
    // archive_boot: mirror-role targets must never be archived/replaced
    // (bd DAS-Backup-Manager-am1)
    // -----------------------------------------------------------------

    // --- bd DAS-Backup-Manager-az3 --------------------------------------
    // A child that writes more than one pipe buffer (~64 KiB) of stderr used to
    // deadlock stream_command: it blocked in write(2), stopped producing
    // stdout, and the stdout loop waited forever for a line that never came.
    // Run it on a worker thread with a wall-clock bound so a regression FAILS
    // instead of hanging the whole suite.
    #[test]
    fn stream_command_survives_more_stderr_than_a_pipe_buffer() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let progress = TestProgress::new();
            let mut cmd = Command::new("sh");
            // 200 KiB of stderr, comfortably past the 64 KiB default, plus a
            // little stdout so the reader has something to consume first.
            cmd.arg("-c")
                .arg("echo start; head -c 204800 /dev/zero | tr '\\0' 'x' >&2; echo done");
            let _ = tx.send(stream_command(&mut cmd, &SystemRunner, &progress, |_| {}).is_ok());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(20)) {
            Ok(ok) => assert!(ok, "stream_command reported failure"),
            Err(_) => panic!("stream_command deadlocked on a large stderr write"),
        }
    }

    // --- the btrbk steps through a scripted runner (bd DAS-Backup-Manager-thi) ---
    //
    // `create_snapshots`, `send_snapshots` and `run_full_pipeline` spawned btrbk
    // themselves, so nothing they decide could be tested without running it —
    // which is how 152 of the 243 mutants in this file survived. Each now runs
    // btrbk through a `CommandRunner`, and these tests hand it a scripted one:
    // it answers by the exact argument vector and exits 1 for any command it was
    // not told to expect, so a changed argument vector fails a test.

    use crate::fsutil::testing::Scripted;

    const CONF: &str = "/test/btrbk.conf";
    const PRIMARY: &str = "/mnt/test-primary";
    const RECOVERY: &str = "/mnt/test-recovery";

    /// `btrbk -c <conf> <args>`, as the scripted runner keys it.
    fn btrbk(args: &str) -> String {
        btrbk_at(CONF, args)
    }

    /// The same for a config that names its own btrbk.conf.
    fn btrbk_at(conf: &str, args: &str) -> String {
        format!("btrbk -c {conf} {args}")
    }

    fn labels(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    /// Four subvolumes in three sources, two targets. `nvme-root` and `nvme-vm`
    /// share a volume, so a volume path cannot tell them apart, and `nvme-vm`
    /// sends to the primary target only.
    fn steps_config() -> Config {
        let mut config = make_test_config();
        config.general.btrbk_conf = CONF.into();
        let source = |label: &str, volume: &str, subvolumes: &[&str]| Source {
            label: label.into(),
            volume: volume.into(),
            subvolumes: subvolumes
                .iter()
                .map(|name| SubvolConfig {
                    name: name.to_string(),
                    ..Default::default()
                })
                .collect(),
            device: "/dev/test".into(),
            snapshot_dir: ".btrbk-snapshots".into(),
            target_subdirs: vec![label.into()],
            target_labels: vec![],
            static_subvolumes: Vec::new(),
        };
        let mut vm = source("nvme-vm", "/.btrfs-nvme", &["@vm"]);
        vm.target_labels = labels(&["primary-22tb"]);
        config.sources = vec![
            source("nvme-root", "/.btrfs-nvme", &["@", "@home"]),
            vm,
            source("hdd", "/.btrfs-hdd", &["@data"]),
        ];
        config.targets[0].mount = PRIMARY.into();
        let mut recovery = config.targets[0].clone();
        recovery.label = "recovery".into();
        recovery.mount = RECOVERY.into();
        config.targets.push(recovery);
        config
    }

    /// Every filter naming the primary target, in the order the file declares
    /// them: all four subvolumes (`@` is snapshotted as `root`).
    fn primary_filters() -> String {
        ["nvme-root/root", "nvme-root/home", "nvme-vm/vm", "hdd/data"]
            .map(|p| format!("{PRIMARY}/{p}"))
            .join(" ")
    }

    /// One row of `btrbk --format=raw list latest`; an empty `target` is a
    /// snapshot that has not been sent anywhere.
    fn raw_row(snapshot: &str, target: &str) -> String {
        format!(
            "source_subvolume='/.btrfs-nvme/@' snapshot_subvolume='{snapshot}' \
             target_subvolume='{target}' target_type='send-receive'\n"
        )
    }

    /// What `btrbk --format=raw ... snapshot` prints on stdout: its TRANSACTION
    /// LOG, one row per action in btrbk 0.32.7's own raw format
    /// (`format="transaction"`, then single-quoted key=value pairs).
    /// `snapshots` are the targets of the created ones, `errors` those that
    /// failed; `finished` adds the closing row.
    fn tx_log(snapshots: &[&str], errors: &[&str], finished: bool) -> String {
        let row = |ty: &str, status: &str, target: &str, source: &str, message: &str| {
            format!(
                "format=\"transaction\" time='1' localtime='2026-11-10T03:00:00+0000' \
                 type='{ty}' status='{status}' duration='' target_url='{target}' \
                 source_url='{source}' parent_url='' message='{message}'\n"
            )
        };
        let mut out = row("startup", "v0.32.7", "", "", "0.32.7");
        for t in snapshots {
            out += &row("snapshot", "success", t, "/.btrfs-nvme/@", "");
        }
        for t in errors {
            out += &row("snapshot", "ERROR", t, "/.btrfs-nvme/@home", "");
        }
        if finished {
            out += &row("finished", "success", "", "", "");
        }
        out
    }

    /// A step environment for the tests: `runner` runs every command, and every
    /// target verifies clean — unless a test hands in its own `verify`.
    fn env(runner: &dyn CommandRunner) -> StepEnv<'_> {
        env_for(runner, &|_, _, _| Ok(()))
    }

    /// A runner that cannot start any program, as when btrbk is not installed.
    struct Unspawnable;

    impl CommandRunner for Unspawnable {
        fn output(&self, _: &mut Command) -> std::io::Result<std::process::Output> {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        }
        fn stream(
            &self,
            _: &mut Command,
            _: &mut dyn FnMut(&str),
        ) -> std::io::Result<std::process::Output> {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        }
    }

    fn logged(progress: &TestProgress, level: LogLevel, text: &str) -> bool {
        progress
            .logs
            .lock()
            .unwrap()
            .iter()
            .any(|(l, m)| *l == level && m == text)
    }

    // -- btrbk_filters: the sources and targets a step may touch --------------

    fn filters_for(
        config: &Config,
        sources: &[&str],
        targets: Option<&[&str]>,
    ) -> Result<Vec<String>, String> {
        let targets = targets.map(labels);
        btrbk_filters(
            config,
            Some(labels(sources).as_slice()),
            targets.as_deref(),
            &TestProgress::new(),
        )
    }

    /// [`filters_for`] with the sources not specified (`None`: every one).
    fn filters_for_every_source(
        config: &Config,
        targets: Option<&[&str]>,
    ) -> Result<Vec<String>, String> {
        let targets = targets.map(labels);
        btrbk_filters(config, None, targets.as_deref(), &TestProgress::new())
    }

    #[test]
    fn a_selection_of_everything_is_no_filter_at_all() {
        let config = steps_config();
        let every = ["primary-22tb", "recovery"];
        assert_eq!(filters_for_every_source(&config, Some(&every)), Ok(vec![]));
        assert_eq!(filters_for_every_source(&config, None), Ok(vec![]));
        let all = ["nvme-root", "nvme-vm", "hdd"];
        assert_eq!(filters_for(&config, &all, Some(&every)), Ok(vec![]));
        assert_eq!(filters_for(&config, &all, None), Ok(vec![]));
    }

    #[test]
    fn an_unticked_target_is_in_no_filter() {
        let config = steps_config();
        let filters = filters_for_every_source(&config, Some(&["primary-22tb"])).unwrap();
        assert_eq!(filters.join(" "), primary_filters());
        assert!(!filters.iter().any(|f| f.contains(RECOVERY)), "{filters:?}");
        // And the other way round: only the recovery target's directories.
        let filters = filters_for_every_source(&config, Some(&["recovery"])).unwrap();
        assert!(
            filters.iter().all(|f| f.starts_with(RECOVERY)),
            "{filters:?}"
        );
        // nvme-vm sends to the primary only, so it has no recovery filter.
        assert_eq!(
            filters,
            [
                format!("{RECOVERY}/nvme-root/root"),
                format!("{RECOVERY}/nvme-root/home"),
                format!("{RECOVERY}/hdd/data")
            ]
        );
    }

    /// bd 7tx 1a: the old filter was the volume path, and `nvme-root` and
    /// `nvme-vm` share `/.btrfs-nvme`, so unticking one excluded neither.
    #[test]
    fn a_source_is_selected_by_its_subvolumes_not_by_its_volume() {
        let config = steps_config();
        let both = ["primary-22tb", "recovery"];
        let filters = filters_for(&config, &["nvme-root"], Some(&both)).unwrap();
        assert_eq!(
            filters,
            [
                format!("{PRIMARY}/nvme-root/root"),
                format!("{RECOVERY}/nvme-root/root"),
                format!("{PRIMARY}/nvme-root/home"),
                format!("{RECOVERY}/nvme-root/home"),
            ]
        );
        assert!(
            !filters.iter().any(|f| f.contains("nvme-vm")),
            "the source on the same volume is not selected: {filters:?}"
        );
        // A step with no target is filtered by subvolume path, never by volume.
        assert_eq!(
            filters_for(&config, &["nvme-root"], None),
            Ok(labels(&["/.btrfs-nvme/@", "/.btrfs-nvme/@home"]))
        );
        assert_eq!(
            filters_for(&config, &["nvme-vm", "hdd"], None),
            Ok(labels(&["/.btrfs-nvme/@vm", "/.btrfs-hdd/@data"]))
        );
    }

    /// bd xtnq: btrbk gives `subvolume .` the volume's own path, and a filter
    /// matching a volume selects every subvolume in it. So the top level is
    /// selected by the path of its snapshots, `<volume>/<snapshot_dir>/<name>`,
    /// which btrbk matches against that one subvolume alone.
    #[test]
    fn the_top_level_is_filtered_by_its_snapshot_path_never_by_the_volume() {
        let mut config = steps_config();
        let mut top = config.sources[2].clone();
        top.label = "hdd-adopted".into();
        top.target_subdirs = labels(&["hdd-adopted"]);
        top.target_labels = labels(&["primary-22tb"]);
        top.subvolumes = vec![SubvolConfig {
            name: crate::adopt::TOP_LEVEL.into(),
            snapshot_name: Some("btrfs-hdd-toplevel".into()),
            ..Default::default()
        }];
        config.sources.push(top);
        assert_eq!(
            filters_for(&config, &["hdd-adopted"], None),
            Ok(labels(&["/.btrfs-hdd/.btrbk-snapshots/btrfs-hdd-toplevel"]))
        );
        assert_eq!(
            filters_for(&config, &["hdd-adopted"], Some(&["primary-22tb"])),
            Ok(vec![format!("{PRIMARY}/hdd-adopted/btrfs-hdd-toplevel")])
        );
        // A snapshot_dir written with a trailing slash still yields one path.
        config.sources[3].snapshot_dir = "snaps/".into();
        assert_eq!(
            filters_for(&config, &["hdd-adopted"], None),
            Ok(labels(&["/.btrfs-hdd/snaps/btrfs-hdd-toplevel"]))
        );
    }

    #[test]
    fn a_filter_names_the_snapshot_name_btrbk_gives_not_the_subvolume_name() {
        let mut config = steps_config();
        config.sources[0].subvolumes[1].snapshot_name = Some("home-data".into());
        let filters = filters_for(&config, &["nvme-root"], Some(&["primary-22tb"])).unwrap();
        assert_eq!(
            filters,
            [
                format!("{PRIMARY}/nvme-root/root"),
                format!("{PRIMARY}/nvme-root/home-data")
            ]
        );
    }

    #[test]
    fn a_retired_subvolume_is_not_named() {
        let mut config = steps_config();
        config.sources[0].subvolumes[1].retired = Some("2026-10-01".into());
        let filters = filters_for(&config, &["nvme-root"], Some(&["primary-22tb"])).unwrap();
        assert_eq!(filters, [format!("{PRIMARY}/nvme-root/root")]);
    }

    #[test]
    fn a_source_that_sends_to_no_selected_target_is_said_and_left_out() {
        let config = steps_config();
        let progress = TestProgress::new();
        // nvme-vm sends to the primary target only; the recovery one is selected.
        let filters = btrbk_filters(
            &config,
            Some(labels(&["nvme-vm", "hdd"]).as_slice()),
            Some(&labels(&["recovery"])),
            &progress,
        )
        .unwrap();
        assert_eq!(filters, [format!("{RECOVERY}/hdd/data")]);
        assert!(logged(
            &progress,
            LogLevel::Warning,
            "Source 'nvme-vm' sends to none of the selected targets — nothing is done for it"
        ));
        // A source that does send there is not warned about.
        assert!(
            !progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(_, m)| m.contains("'hdd'"))
        );
    }

    // -- what the send and the full run read from btrbk's own output --

    /// btrbk's lines for two sends with sizes, one without, and noise.
    const SEND_LINES: &str = ">>> /t/a.1 (incremental, 1.0 MiB)\n\
         *** /t/b.1 (full, 2.0 MiB)\n\
         >>> /t/c.1\n\
         not a send line (3.0 MiB)\n";

    #[test]
    fn the_sizes_btrbk_prints_on_its_send_lines_are_added_up_by_a_send_and_a_full_run() {
        let f = primary_filters();
        let send_only = BackupOptions {
            steps: BtrbkSteps::SendOnly,
            ..Default::default()
        };
        let (done, _, _) = pipeline(
            send_only,
            BackupMode::Incremental,
            vec![
                (btrbk(&format!("resume {f}")), 0, SEND_LINES.into()),
                listing_of(String::new()),
            ],
        );
        assert_eq!(
            done.bytes,
            3 * 1_048_576,
            "1 MiB + 2 MiB, the other lines no size"
        );
        let (done, _, _) = pipeline(
            BackupOptions::default(),
            BackupMode::Full,
            vec![
                (btrbk(&format!("run {f}")), 0, SEND_LINES.into()),
                listing_of(String::new()),
            ],
        );
        assert_eq!(done.bytes, 3 * 1_048_576);
    }

    /// The progress lines btrbk (or `pv`) prints, one per unit, a zero rate and
    /// a line that is no rate at all.
    const RATE_LINES: &str =
        "  10.0 KiB/s\n  10.0 MiB/s\n  1.0 GiB/s\n  0.0 MiB/s\n  no rate here\n";

    #[test]
    fn a_send_and_a_full_run_report_each_rate_btrbk_prints_and_never_a_zero_one() {
        let f = primary_filters();
        let want = [10 * 1_024, 10 * 1_048_576, 1_073_741_824];
        let send_only = BackupOptions {
            steps: BtrbkSteps::SendOnly,
            ..Default::default()
        };
        let (_, _, progress) = pipeline(
            send_only,
            BackupMode::Incremental,
            vec![
                (btrbk(&format!("resume {f}")), 0, RATE_LINES.into()),
                listing_of(String::new()),
            ],
        );
        assert_eq!(*progress.throughput.lock().unwrap(), want);
        let (_, _, progress) = pipeline(
            BackupOptions::default(),
            BackupMode::Full,
            vec![
                (btrbk(&format!("run {f}")), 0, RATE_LINES.into()),
                listing_of(String::new()),
            ],
        );
        assert_eq!(*progress.throughput.lock().unwrap(), want);
    }

    #[test]
    fn a_rate_is_read_in_every_unit_btrbk_prints_it_in() {
        for (line, bytes) in [
            ("22.5 MiB/s", 23_592_960),
            ("22.5 MB/s", 23_592_960),
            ("2 GiB/s", 2_147_483_648),
            ("2 GB/s", 2_147_483_648),
            ("3 KiB/s", 3_072),
            ("3 KB/s", 3_072),
            ("5 B/s", 5),
            ("22.5MiB/s", 23_592_960),
            ("nothing", 0),
        ] {
            assert_eq!(parse_throughput_line(line), bytes, "{line:?}");
        }
    }

    #[test]
    fn a_size_is_read_from_the_last_parenthetical_in_every_unit_btrbk_may_use() {
        for (line, bytes) in [
            (">>> /t/a (incremental, 1.5 TiB)", 1_649_267_441_664),
            (">>> /t/a (incremental, 1 TB)", 1_099_511_627_776),
            (">>> /t/a (full, 2 GiB)", 2_147_483_648),
            (">>> /t/a (full, 2 MB)", 2_097_152),
            (">>> /t/a (full, 3 KiB)", 3_072),
            (">>> /t/a (full, 7 B)", 7),
            (">>> /t/a (full, 7 parsecs)", 0),
            (">>> /t/a (no size here)", 0),
            (">>> /t/a with no parenthetical", 0),
            // A `)` before the last `(` is no parenthetical.
            (">>> /t/a ) then (", 0),
        ] {
            assert_eq!(parse_btrbk_size_field(line), bytes, "{line:?}");
        }
    }

    #[test]
    fn used_bytes_is_the_blocks_in_use_times_the_block_size() {
        assert_eq!(used_bytes(1_000, 400, 4_096), 600 * 4_096);
        assert_eq!(used_bytes(1_000, 1_000, 4_096), 0);
        // A reading with more available than total is zero, never a wrapped number.
        assert_eq!(used_bytes(10, 20, 4_096), 0);
    }

    // -- the stage count a run announces --

    #[test]
    fn a_run_announces_one_stage_step_for_each_thing_it_will_do() {
        let announced = |options: BackupOptions| {
            let runner = Scripted::from_owned(vec![]);
            let progress = TestProgress::new();
            let options = BackupOptions {
                dry_run: true,
                targets: Some(labels(&["primary-22tb"])),
                ..options
            };
            run_backup_with(&live_config(), &options, &progress, &env(&runner)).unwrap();
            let stages = progress.stages.lock().unwrap();
            stages
                .iter()
                .find(|(name, _)| name == "Backup")
                .map(|(_, total)| *total)
                .expect("the run announces its stage")
        };
        let with = |f: &dyn Fn(&mut BackupOptions)| {
            let mut options = BackupOptions::default();
            f(&mut options);
            options
        };
        assert_eq!(announced(with(&|_| {})), 3, "snapshot + send + report");
        assert_eq!(announced(with(&|o| o.steps = BtrbkSteps::SendOnly)), 2);
        assert_eq!(announced(with(&|o| o.steps = BtrbkSteps::SnapshotOnly)), 2);
        assert_eq!(announced(with(&|o| o.boot_archive = true)), 4);
        assert_eq!(announced(with(&|o| o.index_after = true)), 4);
        assert_eq!(
            announced(with(&|o| o.email_report = true)),
            3,
            "the report is written whether or not it is emailed"
        );
        assert_eq!(
            announced(with(&|o| {
                o.boot_archive = true;
                o.index_after = true;
                o.email_report = true;
            })),
            5
        );
    }

    #[test]
    fn btrbk_steps_from_the_two_ticks_and_nothing_ticked_is_refused() {
        assert_eq!(
            BtrbkSteps::from_ticks(true, true),
            Ok(BtrbkSteps::SnapshotAndSend)
        );
        assert_eq!(
            BtrbkSteps::from_ticks(true, false),
            Ok(BtrbkSteps::SnapshotOnly)
        );
        assert_eq!(
            BtrbkSteps::from_ticks(false, true),
            Ok(BtrbkSteps::SendOnly)
        );
        let why = BtrbkSteps::from_ticks(false, false).unwrap_err();
        assert!(why.contains("neither Snapshot nor Send"), "{why}");
        assert!(BtrbkSteps::SnapshotOnly.snapshots() && !BtrbkSteps::SnapshotOnly.sends());
        assert!(!BtrbkSteps::SendOnly.snapshots() && BtrbkSteps::SendOnly.sends());
        assert!(BtrbkSteps::SnapshotAndSend.snapshots() && BtrbkSteps::SnapshotAndSend.sends());
    }

    fn entries(pairs: &[(&str, Option<bool>)]) -> Vec<(String, Option<bool>)> {
        pairs.iter().map(|(k, v)| ((*k).to_string(), *v)).collect()
    }

    #[test]
    fn run_steps_reads_every_key_and_each_one_reaches_its_own_field() {
        let all = [
            ("snapshot", true),
            ("send", true),
            ("boot_archive", true),
            ("index", true),
            ("email", true),
        ];
        // Flip one key at a time: a swapped key (index <-> email) fails here.
        for flipped in ["boot_archive", "index", "email"] {
            let pairs: Vec<_> = all
                .iter()
                .map(|(k, v)| (*k, Some(if *k == flipped { !v } else { *v })))
                .collect();
            let s = RunSteps::from_entries(entries(&pairs)).unwrap();
            assert_eq!(s.boot_archive, flipped != "boot_archive", "{flipped}");
            assert_eq!(s.index, flipped != "index", "{flipped}");
            assert_eq!(s.email, flipped != "email", "{flipped}");
            assert_eq!(s.btrbk, BtrbkSteps::SnapshotAndSend);
        }
    }

    #[test]
    fn run_steps_refuses_a_missing_unknown_or_non_boolean_key_and_never_defaults() {
        let full = [
            ("snapshot", Some(true)),
            ("send", Some(true)),
            ("boot_archive", Some(true)),
            ("index", Some(true)),
            ("email", Some(true)),
        ];
        for missing in RUN_STEP_KEYS {
            let pairs: Vec<_> = full
                .iter()
                .copied()
                .filter(|(k, _)| *k != missing)
                .collect();
            let why = RunSteps::from_entries(entries(&pairs)).unwrap_err();
            assert!(why.contains(missing) && why.contains("not given"), "{why}");
        }
        let mut extra = full.to_vec();
        extra.push(("preserve", Some(true)));
        assert!(
            RunSteps::from_entries(entries(&extra))
                .unwrap_err()
                .contains("unknown step 'preserve'")
        );
        let mut not_bool = full.to_vec();
        not_bool[3] = ("index", None);
        assert!(
            RunSteps::from_entries(entries(&not_bool))
                .unwrap_err()
                .contains("'index' is not a boolean")
        );
        assert!(
            RunSteps::from_entries(Vec::new()).is_err(),
            "an empty dictionary is refused"
        );
        let mut neither = full.to_vec();
        neither[0] = ("snapshot", Some(false));
        neither[1] = ("send", Some(false));
        assert!(
            RunSteps::from_entries(entries(&neither))
                .unwrap_err()
                .contains("neither Snapshot nor Send")
        );
    }

    #[test]
    fn run_steps_apply_puts_each_step_into_its_own_option() {
        let mut options = BackupOptions::default();
        RunSteps {
            btrbk: BtrbkSteps::SendOnly,
            boot_archive: true,
            index: false,
            email: true,
        }
        .apply(&mut options);
        assert_eq!(options.steps, BtrbkSteps::SendOnly);
        assert!(options.boot_archive && !options.index_after && options.email_report);
    }

    /// The helper's BackupRun builds its options here (bd
    /// DAS-Backup-Manager-3npi): the GUI's tick lists are always `Some`, an
    /// empty one included — a selection of nothing, which the job refuses —
    /// and never `None`, which would mean every source or every target.
    #[test]
    fn gui_options_keep_the_ticks_and_an_empty_list_is_a_selection_of_nothing() {
        let steps = RunSteps {
            btrbk: BtrbkSteps::SnapshotOnly,
            boot_archive: false,
            index: true,
            email: false,
        };
        let o = BackupOptions::from_gui(
            BackupMode::Full,
            vec!["nvme".into()],
            vec!["primary".into(), "small".into()],
            true,
            steps,
        );
        assert_eq!(o.mode, Some(BackupMode::Full));
        assert_eq!(o.sources, Some(vec!["nvme".to_string()]));
        assert_eq!(
            o.targets,
            Some(vec!["primary".to_string(), "small".to_string()])
        );
        assert!(o.dry_run);
        assert_eq!(o.steps, BtrbkSteps::SnapshotOnly);
        assert!(!o.boot_archive && o.index_after && !o.email_report);
        assert!(o.subvolume_sync.is_none());

        for (sources, targets) in [
            (vec![], vec!["primary".into()]),
            (vec!["nvme".into()], vec![]),
        ] {
            let o =
                BackupOptions::from_gui(BackupMode::Incremental, sources, targets, false, steps);
            assert!(o.sources.is_some() && o.targets.is_some(), "{o:?}");
            assert!(
                empty_selection(&o).is_some(),
                "an empty tick list is refused, never widened to all: {o:?}"
            );
        }
    }

    #[test]
    fn every_mode_and_step_choice_makes_exactly_its_btrbk_calls() {
        use BackupMode::{Full, Incremental};
        use BtrbkSteps::{SendOnly, SnapshotAndSend, SnapshotOnly};
        let f = primary_filters();
        let run = btrbk(&format!("run {f}"));
        let snap = btrbk(&format!("--format=raw --preserve-snapshots snapshot {f}"));
        let resume = btrbk(&format!("resume {f}"));
        let cases = [
            (Full, SnapshotAndSend, vec![run.clone()], (1, 1)),
            (Full, SnapshotOnly, vec![snap.clone()], (1, 0)),
            (Full, SendOnly, vec![resume.clone()], (0, 1)),
            (
                Incremental,
                SnapshotAndSend,
                vec![snap.clone(), resume.clone()],
                (1, 1),
            ),
            (Incremental, SnapshotOnly, vec![snap.clone()], (1, 0)),
            (Incremental, SendOnly, vec![resume.clone()], (0, 1)),
        ];
        for (mode, steps, want, (created, sent)) in cases {
            let (done, calls, _) = pipeline(
                BackupOptions {
                    steps,
                    ..Default::default()
                },
                mode,
                vec![
                    (run.clone(), 0, String::new()),
                    (snap.clone(), 0, tx_log(&["/s/a.1"], &[], true)),
                    (resume.clone(), 0, String::new()),
                    listing_of(raw_row("/s/a.1", "/t1/a.1")),
                ],
            );
            // The listings btrbk is asked for between steps are not steps.
            let btrbk_calls: Vec<_> = calls
                .iter()
                .filter(|c| !c.contains(" list "))
                .cloned()
                .collect();
            assert_eq!(btrbk_calls, want, "{mode} {steps:?}: {calls:?}");
            assert_eq!(
                (done.created, done.sent),
                (Some(created), Some(sent)),
                "{mode} {steps:?}"
            );
        }
    }

    #[test]
    fn a_dry_run_names_only_the_btrbk_steps_it_would_take() {
        let log_of = |steps: BtrbkSteps| {
            let runner = Scripted::from_owned(vec![]);
            let progress = TestProgress::new();
            let options = BackupOptions {
                dry_run: true,
                steps,
                targets: Some(labels(&["primary-22tb"])),
                ..Default::default()
            };
            run_backup_with(&live_config(), &options, &progress, &env(&runner)).unwrap();
            let logs = progress.logs.lock().unwrap();
            logs.iter()
                .map(|(_, m)| m.clone())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let send = log_of(BtrbkSteps::SendOnly);
        assert!(send.contains("would send to targets"), "{send}");
        assert!(!send.contains("would create snapshots"), "{send}");
        let snap = log_of(BtrbkSteps::SnapshotOnly);
        assert!(snap.contains("would create snapshots"), "{snap}");
        assert!(!snap.contains("would send to targets"), "{snap}");
        let both = log_of(BtrbkSteps::SnapshotAndSend);
        assert!(both.contains("would create snapshots") && both.contains("would send to targets"));
        assert!(
            both.contains("would save the report without emailing it"),
            "{both}"
        );
    }

    // -- the index step --

    fn walked() -> Result<indexer::WalkResult, Box<dyn std::error::Error>> {
        Ok(indexer::WalkResult {
            snapshots_discovered: 2,
            snapshots_indexed: 2,
            snapshots_skipped: 0,
            presence_recorded: 0,
            results: Vec::new(),
        })
    }

    fn indexing_config(dir: &Path) -> Config {
        let mut config = live_config();
        config.general.db_path = dir.join("index.db").to_string_lossy().into_owned();
        config
    }

    #[test]
    fn the_index_step_walks_each_mounted_target_and_says_whether_any_was_indexed() {
        let dir = tempfile::tempdir().unwrap();
        let config = indexing_config(dir.path());
        let walked_paths = std::sync::Mutex::new(Vec::<String>::new());
        let progress = TestProgress::new();
        // Only the first target is mounted.
        let indexed = index_targets_with(
            &config,
            &progress,
            &|t| (t.label == "primary-22tb").then(|| "/mnt/primary".to_string()),
            &|path, _| {
                walked_paths
                    .lock()
                    .unwrap()
                    .push(path.display().to_string());
                walked()
            },
        );
        assert!(indexed);
        assert_eq!(*walked_paths.lock().unwrap(), ["/mnt/primary"]);
        assert!(logged(
            &progress,
            LogLevel::Info,
            "Indexed 'primary-22tb': 2 new snapshots (0 files)"
        ));

        // Nothing mounted: nothing walked, nothing indexed.
        walked_paths.lock().unwrap().clear();
        let indexed = index_targets_with(&config, &TestProgress::new(), &|_| None, &|path, _| {
            walked_paths
                .lock()
                .unwrap()
                .push(path.display().to_string());
            walked()
        });
        assert!(!indexed);
        assert!(walked_paths.lock().unwrap().is_empty());
    }

    #[test]
    fn a_target_whose_walk_fails_is_a_warning_and_indexes_nothing_but_the_others_still_count() {
        let dir = tempfile::tempdir().unwrap();
        let config = indexing_config(dir.path());
        let progress = TestProgress::new();
        let indexed = index_targets_with(
            &config,
            &progress,
            &|t| Some(format!("/mnt/{}", t.label)),
            &|path, _| {
                if path.ends_with("recovery") {
                    walked()
                } else {
                    Err("walk failed".into())
                }
            },
        );
        assert!(indexed, "one target was indexed");
        assert!(logged(
            &progress,
            LogLevel::Warning,
            "Indexing target 'primary-22tb' failed (non-fatal): walk failed"
        ));

        let progress = TestProgress::new();
        let indexed = index_targets_with(
            &config,
            &progress,
            &|t| Some(format!("/mnt/{}", t.label)),
            &|_, _| Err("walk failed".into()),
        );
        assert!(!indexed, "every walk failed");
    }

    #[test]
    fn an_index_that_cannot_be_opened_is_a_warning_and_nothing_is_walked() {
        let mut config = live_config();
        config.general.db_path = "/nonexistent-dir/index.db".into();
        let progress = TestProgress::new();
        let walks = std::cell::Cell::new(0);
        let indexed = index_targets_with(
            &config,
            &progress,
            &|_| Some("/mnt/x".to_string()),
            &|_, _| {
                walks.set(walks.get() + 1);
                walked()
            },
        );
        assert!(!indexed);
        assert_eq!(walks.get(), 0);
        assert!(
            progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(l, m)| *l == LogLevel::Warning
                    && m.starts_with("Cannot open index DB for post-backup indexing (non-fatal)")),
            "{:?}",
            progress.logs.lock().unwrap()
        );
    }

    #[test]
    fn a_run_indexes_only_when_asked_and_reports_what_the_step_found() {
        let f = "/proc/self/root /proc/self/home";
        let at = |args: &str| btrbk_at("/nonexistent/btrbk.conf", args);
        let script = || {
            vec![
                (
                    at(&format!("--format=raw --preserve-snapshots snapshot {f}")),
                    0,
                    String::new(),
                ),
                (at(&format!("resume {f}")), 0, String::new()),
                (
                    at(&format!("--format=raw list latest {f}")),
                    0,
                    String::new(),
                ),
            ]
        };
        let run = |index_after: bool, steps_find: bool| {
            let runner = Scripted::from_owned(script());
            let asked = std::cell::Cell::new(0);
            let index = |_: &Config, _: &dyn ProgressCallback| {
                asked.set(asked.get() + 1);
                steps_find
            };
            let nvme_mounted = |p: &Path| p == Path::new("/.btrfs-nvme");
            let host = StepEnv {
                is_mountpoint: &nvme_mounted,
                index: &index,
                ..env(&runner)
            };
            let options = BackupOptions {
                index_after,
                ..live_options()
            };
            let result =
                run_backup_with(&live_config(), &options, &TestProgress::new(), &host).unwrap();
            (result.indexed, asked.get())
        };
        assert_eq!(run(true, true), (true, 1));
        assert_eq!(run(true, false), (false, 1));
        assert_eq!(run(false, true), (false, 0), "not asked for: not run");
    }

    #[test]
    fn a_source_with_nothing_declared_is_not_said_to_send_nowhere() {
        // `hdd` has only a retired subvolume: it has no block in btrbk.conf, so
        // there is nothing to say about it. `nvme-vm` is declared, sends to the
        // primary target only, and is said.
        let mut config = steps_config();
        config.sources[2].subvolumes[0].retired = Some("2026-09-01".into());
        let progress = TestProgress::new();
        let filters = btrbk_filters(
            &config,
            Some(labels(&["nvme-root", "nvme-vm", "hdd"]).as_slice()),
            Some(&labels(&["recovery"])),
            &progress,
        )
        .unwrap();
        assert_eq!(
            filters,
            [
                format!("{RECOVERY}/nvme-root/root"),
                format!("{RECOVERY}/nvme-root/home")
            ]
        );
        let warnings: Vec<String> = progress
            .logs
            .lock()
            .unwrap()
            .iter()
            .filter(|(l, _)| *l == LogLevel::Warning)
            .map(|(_, m)| m.clone())
            .collect();
        assert_eq!(
            warnings,
            ["Source 'nvme-vm' sends to none of the selected targets — nothing is done for it"]
        );
    }

    #[test]
    fn each_source_snapshotted_is_logged_by_its_own_label_and_volume() {
        let config = steps_config();
        let runner = Scripted::from_owned(vec![
            (
                btrbk(&format!(
                    "--format=raw --preserve-snapshots snapshot {PRIMARY}/hdd/data"
                )),
                0,
                String::new(),
            ),
            (
                btrbk(&format!("--format=raw list latest {PRIMARY}/hdd/data")),
                0,
                String::new(),
            ),
        ]);
        let progress = TestProgress::new();
        create_snapshots_with(
            &config,
            Some(labels(&["hdd"]).as_slice()),
            Some(&labels(&["primary-22tb"])),
            &progress,
            &runner,
        )
        .unwrap();
        let said: Vec<String> = progress
            .logs
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, m)| m.starts_with("Snapshotting source"))
            .map(|(_, m)| m.clone())
            .collect();
        assert_eq!(said, ["Snapshotting source 'hdd' at /.btrfs-hdd"]);
    }

    #[test]
    fn nothing_selected_is_an_error_and_never_an_empty_filter_list() {
        let config = steps_config();
        // btrbk reads an empty filter list as everything.
        for result in [
            filters_for(&config, &["nvme-vm"], Some(&["recovery"])),
            filters_for_every_source(&config, Some(&[])),
        ] {
            let err = result.unwrap_err();
            assert!(err.contains("there is nothing to run"), "{err}");
        }
        // A source list that was given and is empty is not "every source".
        let none: &[String] = &[];
        let err = btrbk_filters(&config, Some(none), None, &TestProgress::new()).unwrap_err();
        assert!(err.contains("No source selected"), "{err}");
        let mut config = steps_config();
        for sv in &mut config.sources[1].subvolumes {
            sv.retired = Some("2026-10-01".into());
        }
        let err = filters_for(&config, &["nvme-vm"], None).unwrap_err();
        assert!(
            err.contains("none of the selected sources has a subvolume to snapshot"),
            "{err}"
        );
    }

    #[test]
    fn a_label_that_is_not_in_the_configuration_is_refused_not_ignored() {
        let config = steps_config();
        assert_eq!(
            filters_for(&config, &["hdd", "typo"], Some(&["primary-22tb"])),
            Err("source 'typo' is not in the configuration".to_string())
        );
        assert_eq!(
            filters_for(&config, &["hdd"], Some(&["primary-22tb", "typo"])),
            Err("target 'typo' is not in the configuration".to_string())
        );
        assert_eq!(
            filters_for(&config, &["typo"], None),
            Err("source 'typo' is not in the configuration".to_string())
        );
    }

    #[test]
    fn a_path_btrbk_would_read_as_a_wildcard_or_a_relative_path_is_refused() {
        for mount in ["/mnt/back*up", "relative/mount", "/mnt/with\nnewline"] {
            let mut config = steps_config();
            config.targets[0].mount = mount.into();
            let err = filters_for(&config, &["hdd"], Some(&["primary-22tb"])).unwrap_err();
            assert!(
                err.contains("cannot be given to btrbk as a filter"),
                "{err}"
            );
        }
        let mut config = steps_config();
        config.sources[2].volume = "/.btrfs-h*".into();
        let err = filters_for(&config, &["hdd"], None).unwrap_err();
        assert!(
            err.contains("cannot be given to btrbk as a filter"),
            "{err}"
        );
    }

    /// The filters name exactly what the file declares: each one is a
    /// `<target dir>/<snapshot name>` the rendered `btrbk.conf` has, and
    /// selecting one source and one target at a time reaches every pair.
    /// btrbk answers a filter that matches nothing with exit 2.
    #[test]
    fn every_filter_is_a_declaration_of_the_rendered_btrbk_conf() {
        let config = steps_config();
        let declared = crate::btrbk_conf::pairs_declared_in(
            &crate::btrbk_conf::render_btrbk_conf(&config).unwrap(),
        );
        let mut reached = std::collections::BTreeSet::new();
        for source in &config.sources {
            for target in &config.targets {
                let got = btrbk_filters(
                    &config,
                    Some(std::slice::from_ref(&source.label)),
                    Some(std::slice::from_ref(&target.label)),
                    &TestProgress::new(),
                );
                let Ok(filters) = got else {
                    // nvme-vm has no recovery pair.
                    assert_eq!(
                        (source.label.as_str(), target.label.as_str()),
                        ("nvme-vm", "recovery")
                    );
                    continue;
                };
                for f in filters {
                    assert!(declared.contains(&f), "{f} is not declared in {declared:?}");
                    reached.insert(f);
                }
            }
        }
        assert_eq!(reached, declared);
    }

    // -- create_snapshots ------------------------------------------------------

    /// bd DAS-Backup-Manager-2ab3: without `--preserve-snapshots`, `btrbk
    /// snapshot` reads every target of the subvolumes it snapshots, and one
    /// that is absent (not mounted: `backup snapshot` mounts none) makes it
    /// exit 10 after creating the snapshots, which this step reported as "no
    /// snapshots can be assumed created" (reproduced in a VM, btrbk 0.32.7).
    /// With it, btrbk reads no target and deletes no snapshot; retention is
    /// the `resume` or `run` that sends.
    #[test]
    fn the_snapshot_step_reads_no_target_and_deletes_nothing() {
        // `--format=raw`: the count is read from btrbk's own transaction log,
        // so no `list` (which reads every target) follows (bd s5jv.6).
        let cmd = btrbk("--format=raw --preserve-snapshots snapshot");
        let runner = Scripted::from_owned(vec![(cmd.clone(), 0, tx_log(&[], &[], true))]);
        create_snapshots_with(&steps_config(), None, None, &TestProgress::new(), &runner).unwrap();
        assert_eq!(runner.calls(), [cmd]);
    }

    #[test]
    fn snapshots_of_everything_are_run_with_no_filter_and_counted_from_the_log() {
        let cmd = btrbk("--format=raw --preserve-snapshots snapshot");
        let runner = Scripted::from_owned(vec![(
            cmd.clone(),
            0,
            tx_log(&["/s/a.1", "/s/b.1"], &[], true),
        )]);
        let progress = TestProgress::new();
        let count = create_snapshots_with(
            &steps_config(),
            Some(labels(&["nvme-root", "nvme-vm", "hdd"]).as_slice()),
            None,
            &progress,
            &runner,
        )
        .unwrap();
        assert_eq!(count, Some(2));
        assert_eq!(runner.calls(), [cmd], "no listing: no target is read");
        assert_eq!(
            *progress.stages.lock().unwrap(),
            [("Creating snapshots".to_string(), 3)]
        );
        assert_eq!(
            *progress.steps.lock().unwrap(),
            [
                (1, 3, "nvme-root".to_string()),
                (2, 3, "nvme-vm".to_string()),
                (3, 3, "hdd".to_string())
            ]
        );
        assert!(logged(&progress, LogLevel::Info, "Snapshots created: 2"));
        assert!(logged(
            &progress,
            LogLevel::Info,
            "Snapshotting source 'nvme-vm' at /.btrfs-nvme"
        ));
    }

    #[test]
    fn snapshots_of_one_source_name_its_subvolumes_and_not_the_other_on_its_volume() {
        let filters = "/.btrfs-nvme/@ /.btrfs-nvme/@home";
        let cmd = btrbk(&format!(
            "--format=raw --preserve-snapshots snapshot {filters}"
        ));
        let runner = Scripted::from_owned(vec![(cmd.clone(), 0, tx_log(&["/s/a.1"], &[], true))]);
        let count = create_snapshots_with(
            &steps_config(),
            Some(labels(&["nvme-root"]).as_slice()),
            None,
            &TestProgress::new(),
            &runner,
        )
        .unwrap();
        assert_eq!(count, Some(1));
        assert_eq!(runner.calls(), [cmd]);
    }

    #[test]
    fn snapshots_in_a_run_are_confined_to_the_subvolumes_that_go_to_its_targets() {
        let filters = primary_filters();
        let cmd = btrbk(&format!(
            "--format=raw --preserve-snapshots snapshot {filters}"
        ));
        let runner = Scripted::from_owned(vec![(cmd.clone(), 0, tx_log(&["/s/a.1"], &[], true))]);
        let primary = labels(&["primary-22tb"]);
        create_snapshots_with(
            &steps_config(),
            None,
            Some(primary.as_slice()),
            &TestProgress::new(),
            &runner,
        )
        .unwrap();
        let calls = runner.calls();
        assert_eq!(calls, [cmd]);
        assert!(
            !calls.iter().any(|c| c.contains(RECOVERY)),
            "an unticked target is not named to btrbk: {calls:?}"
        );
    }

    #[test]
    fn a_source_that_is_not_in_the_configuration_is_refused_before_btrbk_runs() {
        let runner = Scripted::from_owned(vec![]);
        let err = create_snapshots_with(
            &steps_config(),
            Some(labels(&["typo"]).as_slice()),
            None,
            &TestProgress::new(),
            &runner,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("source 'typo' is not in the configuration"),
            "{err}"
        );
        // Not "no volume filter, so every volume": nothing ran at all.
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn a_failed_snapshot_run_is_an_error_and_is_not_counted() {
        let cmd = btrbk("--format=raw --preserve-snapshots snapshot");
        let runner = Scripted::from_owned(vec![(cmd.clone(), 10, String::new())])
            .with_stderr(&cmd, "ERROR: x\n\n  \nWARNING: y\n");
        let progress = TestProgress::new();
        let err = create_snapshots_with(&steps_config(), None, None, &progress, &runner)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "btrbk snapshot command failed (exit status 10). No snapshots can be assumed created."
        );
        assert_eq!(
            runner.calls(),
            [btrbk("--format=raw --preserve-snapshots snapshot")],
            "a failed run is not followed by a listing"
        );
        assert!(logged(&progress, LogLevel::Error, &err));
        // Each non-blank stderr line is a warning; blank ones are not logged.
        assert!(logged(
            &progress,
            LogLevel::Warning,
            "btrbk stderr: ERROR: x"
        ));
        assert!(logged(
            &progress,
            LogLevel::Warning,
            "btrbk stderr: WARNING: y"
        ));
        let warnings = progress
            .logs
            .lock()
            .unwrap()
            .iter()
            .filter(|(l, m)| *l == LogLevel::Warning && m.starts_with("btrbk stderr:"))
            .count();
        assert_eq!(warnings, 2);
    }

    #[test]
    fn a_snapshot_run_whose_log_has_no_finished_row_counts_unknown_and_never_zero() {
        // btrbk exited 0 but its log is cut or empty: what it created is not
        // known (fail-silent.md, always a defect 1). The human markers are not
        // a second source.
        let cmd = btrbk("--format=raw --preserve-snapshots snapshot");
        for out in [
            String::new(),
            tx_log(&["/s/a.1"], &[], false),
            "+++ /s/a.1\n+++ /s/b.1\n".to_string(),
        ] {
            let runner = Scripted::from_owned(vec![(cmd.clone(), 0, out.clone())]);
            let progress = TestProgress::new();
            let count =
                create_snapshots_with(&steps_config(), None, None, &progress, &runner).unwrap();
            assert_eq!(count, None, "{out:?}");
            assert!(
                progress.logs.lock().unwrap().iter().any(|(l, m)| {
                    *l == LogLevel::Warning && m.starts_with("btrbk's transaction log")
                }),
                "{:?}",
                progress.logs.lock().unwrap()
            );
        }
    }

    #[test]
    fn only_successful_snapshot_rows_are_counted() {
        let cmd = btrbk("--format=raw --preserve-snapshots snapshot");
        let runner = Scripted::from_owned(vec![(
            cmd,
            0,
            tx_log(&["/s/a.1", "/s/b.1"], &["/s/c.1"], true),
        )]);
        let count =
            create_snapshots_with(&steps_config(), None, None, &TestProgress::new(), &runner)
                .unwrap();
        assert_eq!(count, Some(2));
    }

    #[test]
    fn a_snapshot_row_in_a_message_is_not_a_snapshot() {
        // A field value cannot forge a row: quoting turns its `'` into `'\''`.
        let cmd = btrbk("--format=raw --preserve-snapshots snapshot");
        let forged = "format=\"transaction\" time='1' localtime='x' type='startup' status='v' \
                      duration='' target_url='' source_url='' parent_url='' \
                      message='a '\\''type='\\''snapshot'\\'' status='\\''success'\\'''\n";
        let out = forged.to_string() + &tx_log(&[], &[], true);
        let runner = Scripted::from_owned(vec![(cmd, 0, out)]);
        let count =
            create_snapshots_with(&steps_config(), None, None, &TestProgress::new(), &runner)
                .unwrap();
        assert_eq!(count, Some(0));
    }

    #[test]
    fn a_btrbk_that_cannot_be_started_is_an_error_in_every_step() {
        let config = steps_config();
        let progress = TestProgress::new();
        let primary = labels(&["primary-22tb"]);
        assert!(create_snapshots_with(&config, None, None, &progress, &Unspawnable).is_err());
        assert!(
            send_snapshots_with(
                &config,
                None,
                &primary,
                false,
                &progress,
                &env(&Unspawnable)
            )
            .is_err()
        );
        assert!(
            run_full_pipeline_with(&config, None, &primary, &progress, &env(&Unspawnable)).is_err()
        );
    }

    #[test]
    fn describe_exit_says_the_status_or_the_signal() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            describe_exit(ExitStatus::from_raw(10 << 8)),
            "exit status 10"
        );
        assert_eq!(describe_exit(ExitStatus::from_raw(0)), "exit status 0");
        // Killed by SIGKILL: no exit status, a signal.
        assert_eq!(describe_exit(ExitStatus::from_raw(9)), "killed by signal 9");
        // Stopped, not ended: neither.
        assert_eq!(
            describe_exit(ExitStatus::from_raw(0x137f)),
            "no exit status"
        );
    }

    // -- send_snapshots --------------------------------------------------------

    #[test]
    fn send_to_every_target_of_every_source_names_no_filter_and_preserve_only_when_asked() {
        let every = labels(&["primary-22tb", "recovery"]);
        for (preserve, argv) in [
            (true, format!("btrbk --preserve -c {CONF} resume")),
            (false, btrbk("resume")),
        ] {
            let runner = Scripted::from_owned(vec![(argv.clone(), 0, String::new())]);
            send_snapshots_with(
                &steps_config(),
                None,
                &every,
                preserve,
                &TestProgress::new(),
                &env(&runner),
            )
            .unwrap();
            assert_eq!(
                runner.calls(),
                [argv, btrbk("--format=raw list latest")],
                "preserve={preserve}"
            );
        }
    }

    /// The unticked target (`recovery`) never reaches btrbk. The scripted
    /// runner knows only the filtered command, so sending without the filter
    /// is a failure of this test, not a quiet write.
    #[test]
    fn send_limits_btrbk_to_the_targets_selected() {
        let filters = primary_filters();
        let runner = Scripted::from_owned(vec![(
            btrbk(&format!("resume {filters}")),
            0,
            String::new(),
        )]);
        let progress = TestProgress::new();
        send_snapshots_with(
            &steps_config(),
            None,
            &labels(&["primary-22tb"]),
            false,
            &progress,
            &env(&runner),
        )
        .unwrap();
        let calls = runner.calls();
        assert_eq!(calls[0], btrbk(&format!("resume {filters}")));
        assert_eq!(
            calls[1],
            btrbk(&format!("--format=raw list latest {filters}"))
        );
        assert!(
            !calls.iter().any(|c| c.contains(RECOVERY)),
            "an unticked target is not named to btrbk: {calls:?}"
        );
        assert!(logged(
            &progress,
            LogLevel::Info,
            &format!("Target 'primary-22tb' at {PRIMARY}: will receive")
        ));
        assert!(logged(
            &progress,
            LogLevel::Info,
            &format!(
                "Target 'recovery' at {RECOVERY}: not part of this run — btrbk is told to \
                 leave it alone"
            )
        ));
    }

    #[test]
    fn send_limits_btrbk_to_the_sources_selected_by_subvolume() {
        let filters =
            format!("{PRIMARY}/nvme-root/root {PRIMARY}/nvme-root/home {PRIMARY}/hdd/data");
        let runner = Scripted::from_owned(vec![(
            btrbk(&format!("resume {filters}")),
            0,
            String::new(),
        )]);
        send_snapshots_with(
            &steps_config(),
            Some(labels(&["hdd", "nvme-root"]).as_slice()),
            &labels(&["primary-22tb"]),
            false,
            &TestProgress::new(),
            &env(&runner),
        )
        .unwrap();
        assert_eq!(runner.calls()[0], btrbk(&format!("resume {filters}")));
    }

    /// A target that IS selected and cannot be read still fails the step: btrbk
    /// aborts it and exits 10, and the error says so and carries its message.
    #[test]
    fn a_selected_target_btrbk_cannot_read_still_fails_the_step_and_says_how() {
        let filters = primary_filters();
        let argv = btrbk(&format!("resume {filters}"));
        let runner = Scripted::from_owned(vec![(argv.clone(), 10, String::new())]).with_stderr(
            &argv,
            "WARNING: Skipping target \"/mnt/test-primary/hdd\": Failed to fetch subvolume detail\n",
        );
        let progress = TestProgress::new();
        let err = send_snapshots_with(
            &steps_config(),
            None,
            &labels(&["primary-22tb"]),
            false,
            &progress,
            &env(&runner),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "btrbk resume command failed (exit status 10). The send may be incomplete."
        );
        assert_eq!(runner.calls(), [argv], "no listing after a failure");
        assert!(logged(&progress, LogLevel::Error, &err));
        assert!(logged(
            &progress,
            LogLevel::Warning,
            "btrbk stderr: WARNING: Skipping target \"/mnt/test-primary/hdd\": Failed to fetch subvolume detail"
        ));
        assert!(logged(
            &progress,
            LogLevel::Info,
            "stream_command: exit=10, stdout_lines=0"
        ));
    }

    #[test]
    fn send_without_targets_goes_to_those_mounted_and_not_to_an_absent_one() {
        // `/proc` is mounted wherever the tests run; the other target's mount
        // point is not.
        let mut config = steps_config();
        config.targets[0].mount = "/proc".into();
        let filters = ["nvme-root/root", "nvme-root/home", "nvme-vm/vm", "hdd/data"]
            .map(|p| format!("/proc/{p}"))
            .join(" ");
        let runner = Scripted::from_owned(vec![(
            btrbk(&format!("resume {filters}")),
            0,
            String::new(),
        )]);
        send_snapshots_with(
            &config,
            None,
            &[],
            false,
            &TestProgress::new(),
            &env(&runner),
        )
        .unwrap();
        assert_eq!(runner.calls()[0], btrbk(&format!("resume {filters}")));
    }

    #[test]
    fn send_with_no_target_mounted_and_none_named_runs_nothing() {
        let runner = Scripted::from_owned(vec![]);
        let err = send_snapshots_with(
            &steps_config(),
            None,
            &[],
            false,
            &TestProgress::new(),
            &env(&runner),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, NO_TARGETS_MOUNTED);
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn a_target_that_is_not_in_the_configuration_is_refused_before_btrbk_runs() {
        let runner = Scripted::from_owned(vec![]);
        let err = send_snapshots_with(
            &steps_config(),
            None,
            &labels(&["primary-22tb", "typo"]),
            false,
            &TestProgress::new(),
            &env(&runner),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("target 'typo' is not in the configuration"),
            "{err}"
        );
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());
    }

    #[test]
    fn send_counts_target_rows_and_adds_up_the_sizes_btrbk_printed() {
        let stdout = ">>> /mnt/backup-22tb/nvme/root.1 (incremental, 45.3 MiB)\n\
                      \x20   22.3 MiB/s\n\
                      *** /mnt/b/nvme/root.1 (1.5 GiB)\n\
                      === /.btrfs-nvme/.btrbk-snapshots/up-to-date\n";
        let runner = Scripted::from_owned(vec![
            (btrbk("resume"), 0, stdout.into()),
            (
                btrbk("--format=raw list latest"),
                0,
                // One snapshot on two targets, one sent nowhere: 2 rows.
                raw_row("/s/a.1", "/t1/a.1")
                    + &raw_row("/s/a.1", "/t2/a.1")
                    + &raw_row("/s/b.1", ""),
            ),
        ]);
        let progress = TestProgress::new();
        let (sent, bytes) = send_snapshots_with(
            &steps_config(),
            None,
            &labels(&["primary-22tb", "recovery"]),
            false,
            &progress,
            &env(&runner),
        )
        .unwrap();
        assert_eq!(sent, 2, "target rows of the listing, not marker lines");
        // 45.3 MiB + 1.5 GiB, from the two sends' parentheses.
        assert_eq!(bytes, 47_500_492 + 1_610_612_736);
        // 22.3 MiB/s, once.
        assert_eq!(*progress.throughput.lock().unwrap(), [23_383_244]);
        assert!(logged(&progress, LogLevel::Info, "Snapshots sent: 2"));
        assert_eq!(
            *progress.stages.lock().unwrap(),
            [("Sending snapshots".to_string(), 1)]
        );
        assert!(logged(
            &progress,
            LogLevel::Info,
            "stream_command: exit=0, stdout_lines=4"
        ));
    }

    #[test]
    fn send_counts_fall_back_to_the_markers_when_the_listing_cannot_be_read() {
        let runner = Scripted::from_owned(vec![(
            btrbk("resume"),
            0,
            ">>> /t/a.1\n*** /t/b.1\n+++ /s/c.1\n".into(),
        )]);
        let progress = TestProgress::new();
        let (sent, _) = send_snapshots_with(
            &steps_config(),
            None,
            &labels(&["primary-22tb", "recovery"]),
            false,
            &progress,
            &env(&runner),
        )
        .unwrap();
        assert_eq!(sent, 2, "the >>> and the *** line");
        assert!(logged(
            &progress,
            LogLevel::Warning,
            "btrbk --format=raw list latest failed — counts fall back to output markers"
        ));
    }

    // -- run_full_pipeline -----------------------------------------------------

    #[test]
    fn the_full_pipeline_runs_btrbk_run_and_counts_the_listing_and_the_deletions() {
        let stdout = "+++ /s/a.1\n>>> /t/a.1\n--- /t/old1\n  --- /t/old2\n=== /t/kept\n";
        let runner = Scripted::from_owned(vec![
            (btrbk("run"), 0, stdout.into()),
            (
                btrbk("--format=raw list latest"),
                0,
                raw_row("/s/a.1", "/t1/a.1")
                    + &raw_row("/s/a.1", "/t2/a.1")
                    + &raw_row("/s/b.1", ""),
            ),
        ]);
        let progress = TestProgress::new();
        let got = run_full_pipeline_with(
            &steps_config(),
            Some(labels(&["nvme-root", "nvme-vm", "hdd"]).as_slice()),
            &labels(&["primary-22tb", "recovery"]),
            &progress,
            &env(&runner),
        )
        .unwrap();
        // created: distinct snapshots (2); sent: target rows (2);
        // cleaned: the two `---` lines; bytes: no size was printed.
        assert_eq!(got, (2, 2, 2, 0));
        assert_eq!(
            runner.calls(),
            [btrbk("run"), btrbk("--format=raw list latest")]
        );
        assert_eq!(
            *progress.stages.lock().unwrap(),
            [("Full backup (snapshot + send + cleanup)".to_string(), 1)]
        );
        assert!(logged(
            &progress,
            LogLevel::Info,
            "Full backup: 2 created, 2 sent, 2 cleaned up"
        ));
        assert!(logged(
            &progress,
            LogLevel::Info,
            "Source 'hdd' at /.btrfs-hdd"
        ));
    }

    #[test]
    fn the_full_pipeline_limits_btrbk_to_the_sources_and_targets_selected() {
        let filters = format!("{RECOVERY}/hdd/data");
        let runner =
            Scripted::from_owned(vec![(btrbk(&format!("run {filters}")), 0, String::new())]);
        run_full_pipeline_with(
            &steps_config(),
            Some(labels(&["hdd"]).as_slice()),
            &labels(&["recovery"]),
            &TestProgress::new(),
            &env(&runner),
        )
        .unwrap();
        let calls = runner.calls();
        assert_eq!(calls[0], btrbk(&format!("run {filters}")));
        assert!(!calls.iter().any(|c| c.contains(PRIMARY)), "{calls:?}");
    }

    #[test]
    fn the_full_pipeline_falls_back_to_the_markers_when_the_listing_cannot_be_read() {
        let runner = Scripted::from_owned(vec![(
            btrbk("run"),
            0,
            "+++ /s/a.1\n+++ /s/b.1\n>>> /t/a.1\n--- /t/old\n".into(),
        )]);
        let progress = TestProgress::new();
        let got = run_full_pipeline_with(
            &steps_config(),
            None,
            &labels(&["primary-22tb", "recovery"]),
            &progress,
            &env(&runner),
        )
        .unwrap();
        assert_eq!(got, (2, 1, 1, 0));
        assert!(logged(
            &progress,
            LogLevel::Warning,
            "btrbk --format=raw list latest failed — counts fall back to output markers"
        ));
    }

    #[test]
    fn a_failed_full_run_is_an_error_and_is_not_counted() {
        let runner = Scripted::from_owned(vec![(btrbk("run"), 10, "+++ /s/a.1\n".into())]);
        let progress = TestProgress::new();
        let err = run_full_pipeline_with(
            &steps_config(),
            None,
            &labels(&["primary-22tb", "recovery"]),
            &progress,
            &env(&runner),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "btrbk run command failed (exit status 10). The backup may be incomplete."
        );
        assert_eq!(runner.calls(), [btrbk("run")]);
        assert!(logged(&progress, LogLevel::Error, &err));
    }

    // -- run_pipeline: which steps a run takes, over what -----------------------

    /// What a scripted pipeline did: its calls (filters in `argv` as the
    /// primary-only selection) and what it counted.
    fn pipeline(
        options: BackupOptions,
        mode: BackupMode,
        script: Vec<(String, i32, String)>,
    ) -> (Pipeline, Vec<String>, TestProgress) {
        let runner = Scripted::from_owned(script);
        let progress = TestProgress::new();
        let done = run_pipeline(
            &steps_config(),
            &options,
            mode,
            &labels(&["nvme-root", "nvme-vm", "hdd"]),
            &labels(&["primary-22tb"]),
            &progress,
            &env(&runner),
        );
        (done, runner.calls(), progress)
    }

    fn listing_of(rows: String) -> (String, i32, String) {
        (
            btrbk(&format!("--format=raw list latest {}", primary_filters())),
            0,
            rows,
        )
    }

    #[test]
    fn an_incremental_run_snapshots_and_then_sends_to_the_selected_targets_only() {
        let f = primary_filters();
        let (done, calls, _) = pipeline(
            BackupOptions::default(),
            BackupMode::Incremental,
            vec![
                (
                    btrbk(&format!("--format=raw --preserve-snapshots snapshot {f}")),
                    0,
                    tx_log(&["/s/a.1", "/s/b.1"], &[], true),
                ),
                (
                    btrbk(&format!("resume {f}")),
                    0,
                    ">>> /t/a.1 (1.0 KiB)\n".into(),
                ),
                listing_of(raw_row("/s/a.1", "/t1/a.1") + &raw_row("/s/b.1", "/t1/b.1")),
            ],
        );
        assert_eq!(
            calls,
            [
                btrbk(&format!("--format=raw --preserve-snapshots snapshot {f}")),
                btrbk(&format!("resume {f}")),
                btrbk(&format!("--format=raw list latest {f}")),
            ]
        );
        // The listing serves both steps: 2 snapshots, 2 target rows.
        assert_eq!(
            done,
            Pipeline {
                created: Some(2),
                sent: Some(2),
                cleaned: 0,
                bytes: 1024,
                errors: vec![]
            }
        );
        assert!(!calls.iter().any(|c| c.contains(RECOVERY)), "{calls:?}");
    }

    #[test]
    fn an_incremental_run_with_send_only_or_snapshot_only_takes_one_step() {
        let f = primary_filters();
        let script = || {
            vec![
                (
                    btrbk(&format!("--format=raw --preserve-snapshots snapshot {f}")),
                    0,
                    tx_log(&["/s/a.1"], &[], true),
                ),
                (btrbk(&format!("resume {f}")), 0, String::new()),
                listing_of(raw_row("/s/a.1", "/t1/a.1")),
            ]
        };
        let (done, calls, _) = pipeline(
            BackupOptions {
                steps: BtrbkSteps::SendOnly,
                ..Default::default()
            },
            BackupMode::Incremental,
            script(),
        );
        assert_eq!(calls[0], btrbk(&format!("resume {f}")));
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!((done.created, done.sent), (Some(0), Some(1)));

        let (done, calls, _) = pipeline(
            BackupOptions {
                steps: BtrbkSteps::SnapshotOnly,
                ..Default::default()
            },
            BackupMode::Incremental,
            script(),
        );
        assert_eq!(
            calls[0],
            btrbk(&format!("--format=raw --preserve-snapshots snapshot {f}"))
        );
        assert_eq!(calls.len(), 1, "no listing follows a snapshot: {calls:?}");
        assert_eq!((done.created, done.sent), (Some(1), Some(0)));
    }

    #[test]
    fn a_full_run_is_one_btrbk_run_and_its_snapshot_only_and_send_only_forms_are_not() {
        let f = primary_filters();
        let script = || {
            vec![
                (btrbk(&format!("run {f}")), 0, "--- /t/old\n".into()),
                (
                    btrbk(&format!("--format=raw --preserve-snapshots snapshot {f}")),
                    0,
                    tx_log(&["/s/a.1"], &[], true),
                ),
                (btrbk(&format!("resume {f}")), 0, String::new()),
                listing_of(raw_row("/s/a.1", "/t1/a.1")),
            ]
        };
        let (done, calls, _) = pipeline(BackupOptions::default(), BackupMode::Full, script());
        assert_eq!(calls[0], btrbk(&format!("run {f}")));
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(
            done,
            Pipeline {
                created: Some(1),
                sent: Some(1),
                cleaned: 1,
                bytes: 0,
                errors: vec![]
            }
        );
        let (done, calls, _) = pipeline(
            BackupOptions {
                steps: BtrbkSteps::SnapshotOnly,
                ..Default::default()
            },
            BackupMode::Full,
            script(),
        );
        assert_eq!(
            calls[0],
            btrbk(&format!("--format=raw --preserve-snapshots snapshot {f}"))
        );
        assert_eq!(
            (done.created, done.sent, done.cleaned),
            (Some(1), Some(0), 0)
        );
        let (done, calls, _) = pipeline(
            BackupOptions {
                steps: BtrbkSteps::SendOnly,
                ..Default::default()
            },
            BackupMode::Full,
            script(),
        );
        assert_eq!(calls[0], btrbk(&format!("resume {f}")));
        assert_eq!(
            (done.created, done.sent, done.cleaned),
            (Some(0), Some(1), 0)
        );
    }

    #[test]
    fn a_failed_step_is_recorded_and_the_next_one_still_runs() {
        let f = primary_filters();
        let (done, calls, progress) = pipeline(
            BackupOptions::default(),
            BackupMode::Incremental,
            vec![
                (
                    btrbk(&format!("--format=raw --preserve-snapshots snapshot {f}")),
                    10,
                    String::new(),
                ),
                (btrbk(&format!("resume {f}")), 0, String::new()),
                listing_of(raw_row("/s/a.1", "/t1/a.1")),
            ],
        );
        assert_eq!(
            done.errors,
            [
                "Snapshot step failed: btrbk snapshot command failed (exit status 10). \
              No snapshots can be assumed created."
            ]
        );
        assert_eq!(
            calls.len(),
            3,
            "snapshot, then resume and its listing: {calls:?}"
        );
        assert_eq!(
            (done.created, done.sent),
            (None, Some(1)),
            "the snapshot step failed, so its count is unknown, not 0; the send's is real"
        );
        assert!(logged(&progress, LogLevel::Error, &done.errors[0]));

        let (done, _, _) = pipeline(
            BackupOptions::default(),
            BackupMode::Incremental,
            vec![(
                btrbk(&format!("--format=raw --preserve-snapshots snapshot {f}")),
                0,
                tx_log(&[], &[], true),
            )],
        );
        assert_eq!(
            (done.created, done.sent),
            (Some(0), None),
            "the send step failed: its count is unknown, not 0 ({:?})",
            done.errors
        );
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert!(
            done.errors[0]
                .starts_with("Send step failed: btrbk resume command failed (exit status 1)"),
            "{:?}",
            done.errors
        );

        let (done, _, _) = pipeline(
            BackupOptions::default(),
            BackupMode::Full,
            vec![(btrbk(&format!("run {f}")), 2, String::new())],
        );
        assert_eq!(
            done.errors,
            [
                "Full backup pipeline failed: btrbk run command failed (exit status 2). \
              The backup may be incomplete."
            ]
        );
        assert_eq!(
            (done.created, done.sent),
            (None, None),
            "one btrbk run did both; nothing it did is known"
        );
    }

    // -- the guard before every write to a target (bd DAS-Backup-Manager-7tx, 9on) --
    //
    // `btrdasd backup send` and `backup boot-archive`, from the CLI and from the
    // helper, wrote to a target nobody had checked: only `backup run` verified.
    // The check is now inside the steps themselves, so every caller has it.

    /// `runner`, with the real `mount::verify_write_targets` as the check.
    fn env_verifying(runner: &dyn CommandRunner) -> StepEnv<'_> {
        env_for(runner, &mount::verify_write_targets)
    }

    /// The steps' config, its primary target's mount point a plain directory
    /// with nothing mounted on it.
    fn bare_dir_config(dir: &Path) -> Config {
        let mut config = steps_config();
        config.targets[0].mount = dir.to_string_lossy().into_owned();
        config
    }

    fn assert_refused_for_a_bare_dir(err: &str, dir: &Path) {
        assert!(err.contains("Refusing to run btrbk"), "{err}");
        assert!(err.contains("primary-22tb"), "{err}");
        assert!(err.contains("NOT a mount point"), "{err}");
        assert!(err.contains(&dir.to_string_lossy().to_string()), "{err}");
    }

    #[test]
    fn send_refuses_a_bare_mount_point_and_runs_no_btrbk() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Scripted::from_owned(vec![]);
        let err = send_snapshots_with(
            &bare_dir_config(dir.path()),
            None,
            &labels(&["primary-22tb"]),
            false,
            &TestProgress::new(),
            &env_verifying(&runner),
        )
        .unwrap_err()
        .to_string();
        assert_refused_for_a_bare_dir(&err, dir.path());
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());
    }

    #[test]
    fn a_full_run_refuses_a_bare_mount_point_and_runs_no_btrbk() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Scripted::from_owned(vec![]);
        let err = run_full_pipeline_with(
            &bare_dir_config(dir.path()),
            None,
            &labels(&["primary-22tb"]),
            &TestProgress::new(),
            &env_verifying(&runner),
        )
        .unwrap_err()
        .to_string();
        assert_refused_for_a_bare_dir(&err, dir.path());
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());
    }

    /// A mount point is not enough: it has to hold the filesystem the config
    /// names. `/proc` is one, and carries no UUID `findmnt` can report.
    #[test]
    fn send_refuses_a_mount_point_that_is_not_the_filesystem_expected() {
        let mut config = steps_config();
        config.targets[0].mount = "/proc".into();
        config.targets[0].mount_uuid = Some("00000000-0000-0000-0000-000000000000".into());
        let runner = Scripted::from_owned(vec![]);
        let err = send_snapshots_with(
            &config,
            None,
            &labels(&["primary-22tb"]),
            false,
            &TestProgress::new(),
            &env_verifying(&runner),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Refusing to run btrbk"), "{err}");
        assert!(err.contains("/proc"), "{err}");
        assert!(
            err.contains("could not determine the filesystem UUID")
                || err.contains("has filesystem UUID"),
            "{err}"
        );
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());
    }

    /// What `verify` was asked, as `(every target's label, the labels to be
    /// written)`.
    type Asked = Vec<(Vec<String>, Vec<String>)>;

    #[test]
    fn send_and_the_full_run_verify_exactly_the_targets_they_write_and_then_run_btrbk() {
        let asked = std::sync::Mutex::new(Asked::new());
        let verify = |targets: &[Target],
                      write: &[String],
                      _: &dyn ProgressCallback|
         -> Result<(), String> {
            asked.lock().unwrap().push((
                targets.iter().map(|t| t.label.clone()).collect(),
                write.to_vec(),
            ));
            Ok(())
        };
        let filters = primary_filters();
        let runner = Scripted::from_owned(vec![
            (btrbk(&format!("resume {filters}")), 0, String::new()),
            (btrbk(&format!("run {filters}")), 0, String::new()),
        ]);
        let env = env_for(&runner, &verify);
        let primary = labels(&["primary-22tb"]);
        let config = steps_config();
        send_snapshots_with(&config, None, &primary, false, &TestProgress::new(), &env).unwrap();
        run_full_pipeline_with(&config, None, &primary, &TestProgress::new(), &env).unwrap();
        let both = labels(&["primary-22tb", "recovery"]);
        assert_eq!(
            *asked.lock().unwrap(),
            [(both.clone(), primary.clone()), (both, primary)],
            "all the targets are passed, and the labels that will be written"
        );
        assert_eq!(runner.calls().len(), 4, "{:?}", runner.calls());
    }

    /// bd DAS-Backup-Manager-7tx (review I2): a verifier that fails only for
    /// the SECOND target. Verifying just the first target of two selected
    /// would pass every other test here; this one pins that every target
    /// written is verified, in send and in the full run.
    #[test]
    fn send_full_and_run_refuse_when_only_the_second_selected_target_fails_verification() {
        let verify =
            |_: &[Target], write: &[String], _: &dyn ProgressCallback| -> Result<(), String> {
                if write.iter().any(|l| l == "recovery") {
                    Err("recovery is not mounted".to_string())
                } else {
                    Ok(())
                }
            };
        let config = steps_config();
        let both = labels(&["primary-22tb", "recovery"]);
        let runner = Scripted::from_owned(vec![]);
        let env = env_for(&runner, &verify);
        let err = send_snapshots_with(&config, None, &both, false, &TestProgress::new(), &env)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "recovery is not mounted");
        let err = run_full_pipeline_with(&config, None, &both, &TestProgress::new(), &env)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "recovery is not mounted");
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());

        // `run` verifies every selected target too (a dry run reaches the check).
        let options = BackupOptions {
            dry_run: true,
            targets: Some(both.clone()),
            ..Default::default()
        };
        let err = run_backup_with(
            &live_config(),
            &options,
            &TestProgress::new(),
            &env_for(&runner, &verify),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "recovery is not mounted");
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());

        // The control: the same verifier lets a selection of the first target
        // alone through to btrbk.
        let filters = primary_filters();
        let runner = Scripted::from_owned(vec![
            (btrbk(&format!("resume {filters}")), 0, String::new()),
            (btrbk(&format!("run {filters}")), 0, String::new()),
        ]);
        let env = env_for(&runner, &verify);
        let primary = labels(&["primary-22tb"]);
        send_snapshots_with(&config, None, &primary, false, &TestProgress::new(), &env).unwrap();
        run_full_pipeline_with(&config, None, &primary, &TestProgress::new(), &env).unwrap();
        assert_eq!(runner.calls().len(), 4, "{:?}", runner.calls());
    }

    #[test]
    fn a_step_whose_verification_fails_runs_nothing_and_says_why() {
        let verify = |_: &[Target], _: &[String], _: &dyn ProgressCallback| -> Result<(), String> {
            Err("recovery is on the wrong disk".to_string())
        };
        let runner = Scripted::from_owned(vec![]);
        let env = env_for(&runner, &verify);
        let config = steps_config();
        let every = labels(&["primary-22tb", "recovery"]);
        let err = send_snapshots_with(&config, None, &every, false, &TestProgress::new(), &env)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "recovery is on the wrong disk");
        let err = run_full_pipeline_with(&config, None, &every, &TestProgress::new(), &env)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "recovery is on the wrong disk");
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());
    }

    /// The host's environment is the real thing: the real command runner, and
    /// the real check — which the wiring above rests on.
    #[test]
    fn the_host_environment_runs_real_commands_and_verifies_for_real() {
        let out = StepEnv::HOST
            .runner
            .output(Command::new("sh").args(["-c", "exit 3"]))
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        let dir = tempfile::tempdir().unwrap();
        let config = bare_dir_config(dir.path());
        let err = (StepEnv::HOST.verify)(
            &config.targets,
            &labels(&["primary-22tb"]),
            &TestProgress::new(),
        )
        .unwrap_err();
        assert_refused_for_a_bare_dir(&err, dir.path());
        // And the usage it reads is the real one: the root filesystem of the
        // host has bytes in use, no targets have none.
        let mut config = make_test_config();
        config.targets[0].mount = "/".into();
        let usage = (StepEnv::HOST.usage)(&config, &TestProgress::new());
        let label = config.targets[0].label.clone();
        assert!(
            matches!(usage.get(&label), Some(Some(n)) if *n > 0),
            "{usage:?}"
        );
        config.targets.clear();
        assert!((StepEnv::HOST.usage)(&config, &TestProgress::new()).is_empty());
    }

    #[test]
    fn a_run_verifies_its_targets_before_it_does_anything_else() {
        let asked = std::sync::Mutex::new(Asked::new());
        let verify = |targets: &[Target],
                      write: &[String],
                      _: &dyn ProgressCallback|
         -> Result<(), String> {
            asked.lock().unwrap().push((
                targets.iter().map(|t| t.label.clone()).collect(),
                write.to_vec(),
            ));
            Ok(())
        };
        let runner = Scripted::from_owned(vec![]);
        let options = BackupOptions {
            dry_run: true,
            targets: Some(labels(&["primary-22tb"])),
            ..Default::default()
        };
        let progress = TestProgress::new();
        run_backup_with(
            &make_test_config(),
            &options,
            &progress,
            &env_for(&runner, &verify),
        )
        .unwrap();
        assert_eq!(
            *asked.lock().unwrap(),
            [(labels(&["primary-22tb"]), labels(&["primary-22tb"]))]
        );

        // A target that fails the check ends the run before its first step.
        let refuse = |_: &[Target], _: &[String], _: &dyn ProgressCallback| -> Result<(), String> {
            Err("not the disk it should be".to_string())
        };
        let progress = TestProgress::new();
        let err = run_backup_with(
            &make_test_config(),
            &options,
            &progress,
            &env_for(&runner, &refuse),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "not the disk it should be");
        assert!(progress.stages.lock().unwrap().is_empty());
        assert!(runner.calls().is_empty());
    }

    // -- boot archival: guarded, and its btrfs through the runner ----------------

    /// A config with one live `@` under `mount`, a btrbk.conf naming `root-`,
    /// and a source that sends to `<mount>/nvme`. The conf file lives as long
    /// as the returned guard.
    fn archive_fixture(mount: &Path) -> (Config, tempfile::NamedTempFile) {
        let conf = write_btrbk_conf("@", "root-");
        let mut config = make_test_config();
        config.general.btrbk_conf = conf.path().to_string_lossy().into_owned();
        config.boot.subvolumes = vec!["@".into()];
        config.sources[0].subvolumes = vec![SubvolConfig {
            name: "@".into(),
            ..Default::default()
        }];
        config.sources[0].target_subdirs = vec!["nvme".into()];
        config.targets[0].mount = mount.to_string_lossy().into_owned();
        (config, conf)
    }

    fn another_target(config: &Config, label: &str, mount: &Path, role: TargetRole) -> Target {
        Target {
            label: label.into(),
            mount: mount.to_string_lossy().into_owned(),
            role,
            ..config.targets[0].clone()
        }
    }

    #[test]
    fn boot_archive_refuses_a_bare_mount_point_and_touches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("@");
        std::fs::create_dir(&live).unwrap();
        let (config, _conf) = archive_fixture(dir.path());
        let runner = Scripted::from_owned(vec![]);
        let step = archive_boot_with(
            &config,
            None,
            true,
            &TestProgress::new(),
            &env_verifying(&runner),
        );
        let BootStep::Ran(o) = &step else {
            panic!("{step:?}")
        };
        assert_eq!(o.status(), "FAIL", "{step:?}");
        let err = o.failures.join("\n");
        assert!(err.contains("Refusing to run btrbk"), "{err}");
        assert!(err.contains("NOT a mount point"), "{err}");
        assert!(
            err.contains(&dir.path().to_string_lossy().to_string()),
            "{err}"
        );
        assert!(
            runner.calls().is_empty(),
            "no btrfs command may run against it: {:?}",
            runner.calls()
        );
        assert!(live.exists());
    }

    #[test]
    fn boot_archive_verifies_only_the_targets_it_writes_under() {
        let primary = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let (mut config, _conf) = archive_fixture(primary.path());
        config.targets.push(another_target(
            &config,
            "recovery-mirror",
            mirror.path(),
            TargetRole::Mirror,
        ));
        config.targets.push(another_target(
            &config,
            "absent",
            Path::new("/nonexistent/das/absent"),
            TargetRole::Primary,
        ));
        let asked = std::sync::Mutex::new(Asked::new());
        let verify = |targets: &[Target],
                      write: &[String],
                      _: &dyn ProgressCallback|
         -> Result<(), String> {
            asked.lock().unwrap().push((
                targets.iter().map(|t| t.label.clone()).collect(),
                write.to_vec(),
            ));
            Ok(())
        };
        let runner = Scripted::from_owned(vec![]);
        archive_boot_with(
            &config,
            None,
            true,
            &TestProgress::new(),
            &env_for(&runner, &verify),
        );
        // A mirror carries its own OS and is never written; a target whose
        // mount point does not exist is not written either, and is left alone.
        assert_eq!(
            *asked.lock().unwrap(),
            [(
                labels(&["primary-22tb", "recovery-mirror", "absent"]),
                labels(&["primary-22tb"])
            )]
        );
    }

    /// Review M6: the loop walks the targets that were verified, not every
    /// selected one. A selected target whose mount point does not exist was
    /// never verified, so btrfs must not be asked anything about it.
    #[test]
    fn boot_archive_walks_only_the_verified_targets_not_every_selected_one() {
        let primary = tempfile::tempdir().unwrap();
        let (mut config, _conf) = archive_fixture(primary.path());
        config.targets.push(another_target(
            &config,
            "absent",
            Path::new("/nonexistent/das/absent"),
            TargetRole::Primary,
        ));
        let runner = Scripted::from_owned(vec![]);
        let progress = TestProgress::new();
        archive_boot_with(&config, None, true, &progress, &env(&runner));
        let calls = runner.calls();
        let on = |mount: &str| calls.iter().filter(|c| c.contains(mount)).count();
        assert!(
            on(&primary.path().to_string_lossy()) > 0,
            "the verified target is the one walked: {calls:?}"
        );
        assert_eq!(on("/nonexistent/das/absent"), 0, "{calls:?}");
        let logs = progress.logs.lock().unwrap();
        assert!(
            logs.iter().any(|(level, msg)| *level == LogLevel::Info
                && msg.contains("/nonexistent/das/absent")
                && msg.contains("Not mounted")),
            "{logs:?}"
        );
    }

    #[test]
    fn boot_archive_writes_only_under_the_targets_selected() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let (mut config, _conf) = archive_fixture(a.path());
        config.targets.push(another_target(
            &config,
            "second",
            b.path(),
            TargetRole::Primary,
        ));
        let asked = std::sync::Mutex::new(Asked::new());
        let verify =
            |_: &[Target], write: &[String], _: &dyn ProgressCallback| -> Result<(), String> {
                asked.lock().unwrap().push((vec![], write.to_vec()));
                Ok(())
            };
        let runner = Scripted::from_owned(vec![]);
        let env = env_for(&runner, &verify);
        let only_second = labels(&["second"]);
        archive_boot_with(
            &config,
            Some(&only_second),
            true,
            &TestProgress::new(),
            &env,
        );
        assert_eq!(*asked.lock().unwrap(), [(vec![], only_second)]);
        assert_eq!(
            runner.calls(),
            [format!("btrfs subvolume list {}", b.path().display())],
            "nothing is read or written under the target left out"
        );
        // Selecting nothing in particular is every target.
        let runner = Scripted::from_owned(vec![]);
        archive_boot_with(
            &config,
            None,
            true,
            &TestProgress::new(),
            &env_for(&runner, &verify),
        );
        assert_eq!(runner.calls().len(), 2, "{:?}", runner.calls());
    }

    /// `env` for a closure `verify` that is a variable of the test.
    fn env_for<'a>(runner: &'a dyn CommandRunner, verify: &'a VerifyTargets<'a>) -> StepEnv<'a> {
        StepEnv {
            runner,
            verify,
            is_mountpoint: &|_| true,
            usage: &|_, _| TargetUsage::new(),
            capacity: &|_| TargetUsage::new(),
            index: &|_, _| false,
            recovery_os: &|_, _| quiet_recording(),
            usb_link: &|_| UsbLinkStep::NotChecked,
            expire: &|_, _| ExpireRun::Unavailable("test".into()),
            // Never the real files: the test config names `/tmp/growth.log`.
            append_line: &|_, _| Ok(()),
            now: &|| 1_700_000_000,
        }
    }

    /// The whole sequence, in its safe order, against a real directory: the
    /// replacement is found first, the live subvolume is archived, the
    /// replacement is built alongside it, and only then is the live one
    /// removed and the replacement renamed into its place.
    #[test]
    fn boot_archive_replaces_the_live_subvolume_in_its_safe_order() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path().display().to_string();
        let live = dir.path().join("@");
        std::fs::create_dir(&live).unwrap();
        std::fs::write(live.join("old"), b"outgoing").unwrap();
        let (config, _conf) = archive_fixture(dir.path());
        let runner = Scripted::from_owned(vec![(
            format!("btrfs subvolume list {m}"),
            0,
            "ID 300 gen 3 top level 5 path nvme/root-.20261004T0100\n\
             ID 257 gen 9 top level 5 path nvme/root-.20261005T0100\n"
                .into(),
        )])
        .snapshotting()
        .deleting_too(vec![format!("{m}/@")]);
        let progress = TestProgress::new();
        let step = archive_boot_with(&config, None, true, &progress, &env(&runner));
        assert!(
            matches!(&step, BootStep::Ran(o) if o.updated == 1 && o.status() == "OK"),
            "{step:?}"
        );
        assert!(step.archived());

        let calls = runner.calls();
        assert_eq!(calls.len(), 4, "{calls:?}");
        assert_eq!(calls[0], format!("btrfs subvolume list {m}"));
        let archive_prefix = format!("btrfs subvolume snapshot -r {m}/@ {m}/@.archive.");
        assert!(calls[1].starts_with(&archive_prefix), "{calls:?}");
        assert_eq!(
            calls[2],
            format!("btrfs subvolume snapshot {m}/nvme/root-.20261005T0100 {m}/@.new"),
            "the NEWEST snapshot is built alongside the live subvolume"
        );
        assert_eq!(calls[3], format!("btrfs subvolume delete {m}/@"));

        // The live subvolume is now the replacement, not the outgoing one.
        assert!(live.is_dir());
        assert!(!live.join("old").exists(), "the outgoing contents are gone");
        assert!(!dir.path().join("@.new").exists());
        let archive = calls[1].rsplit(' ').next().unwrap();
        assert!(
            Path::new(archive).is_dir(),
            "the archive was made: {archive}"
        );
        let archive_name = Path::new(archive).file_name().unwrap().to_string_lossy();
        assert!(logged(
            &progress,
            LogLevel::Info,
            &format!(
                "Recreated {m}/@ from nvme/root-.20261005T0100 (archived old @ -> {archive_name})"
            )
        ));
        // One target: started at 0 of the 1 it names, done at 1.
        assert_eq!(
            *progress.steps.lock().unwrap(),
            [
                (0, 1, "Boot subvolumes on primary-22tb".to_string()),
                (1, 1, "Boot subvolumes done".to_string())
            ]
        );
    }

    /// bd 5ig: no failure path may leave the live subvolume absent. Each step
    /// that can fail is made to, and the live one survives, with what the
    /// run says about it.
    #[test]
    fn boot_archive_never_loses_the_live_subvolume_whichever_step_fails() {
        let list = |m: &str| {
            (
                format!("btrfs subvolume list {m}"),
                0,
                "ID 257 gen 9 top level 5 path nvme/root-.20261005T0100\n".to_string(),
            )
        };
        // (the step made to fail, what must be in the log, calls that must NOT happen)
        type Case = (&'static str, &'static str, &'static [&'static str]);
        let cases: [Case; 3] = [
            // The archive cannot be made: nothing else is done.
            (
                "archive",
                "Failed to archive",
                &["snapshot {m}/nvme", "delete {m}/@"],
            ),
            // The replacement cannot be built: the live one is not touched.
            ("staging", "Failed to create", &["delete {m}/@"]),
            // The live one cannot be removed: the replacement is discarded.
            ("delete", "Failed to delete", &[]),
        ];
        for (failing, said, never) in cases {
            let dir = tempfile::tempdir().unwrap();
            let m = dir.path().display().to_string();
            let live = dir.path().join("@");
            std::fs::create_dir(&live).unwrap();
            std::fs::write(live.join("marker"), b"live").unwrap();
            let (config, _conf) = archive_fixture(dir.path());
            let mut script = vec![list(&m)];
            let stage = format!("btrfs subvolume snapshot {m}/nvme/root-.20261005T0100 {m}/@.new");
            match failing {
                "archive" => {
                    // The archive's name has a timestamp: every snapshot of
                    // the live subvolume fails, the replacement's would not.
                    script.push((stage.clone(), 0, String::new()));
                }
                "staging" => script.push((stage.clone(), 1, String::new())),
                _ => {
                    script.push((format!("btrfs subvolume delete {m}/@"), 1, String::new()));
                    // The replacement's discard works.
                    script.push((
                        format!("btrfs subvolume delete {m}/@.new"),
                        0,
                        String::new(),
                    ));
                }
            }
            let mut runner = Scripted::from_owned(script).snapshotting();
            if failing == "archive" {
                runner = runner.failing_snapshots_of(&format!("{m}/@ "));
            }
            let progress = TestProgress::new();
            let step = archive_boot_with(&config, None, true, &progress, &env(&runner));
            assert!(
                matches!(&step, BootStep::Ran(o) if o.status() == "FAIL" && o.updated == 0),
                "{failing}: {step:?}"
            );
            assert!(
                live.join("marker").exists(),
                "{failing}: the live subvolume survives"
            );
            assert!(
                progress
                    .logs
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, msg)| msg.contains(said)),
                "{failing}: {:?}",
                progress.logs.lock().unwrap()
            );
            for call in runner.calls() {
                for pattern in never {
                    assert!(
                        !call.contains(&pattern.replace("{m}", &m)),
                        "{failing}: {call} must not run after the failure"
                    );
                }
            }
            if failing == "delete" {
                assert!(
                    runner
                        .calls()
                        .contains(&format!("btrfs subvolume delete {m}/@.new")),
                    "the replacement is discarded: {:?}",
                    runner.calls()
                );
                assert!(
                    !progress
                        .logs
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(_, msg)| msg.contains("could not be discarded")),
                    "a discard that worked is not reported as failed: {:?}",
                    progress.logs.lock().unwrap()
                );
            }
        }
    }

    #[test]
    fn a_replacement_that_cannot_be_discarded_after_a_failed_delete_is_warned_about() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path().display().to_string();
        std::fs::create_dir(dir.path().join("@")).unwrap();
        let (config, _conf) = archive_fixture(dir.path());
        let runner = Scripted::from_owned(vec![
            (
                format!("btrfs subvolume list {m}"),
                0,
                "ID 257 gen 9 top level 5 path nvme/root-.20261005T0100\n".to_string(),
            ),
            (format!("btrfs subvolume delete {m}/@"), 1, String::new()),
            (
                format!("btrfs subvolume delete {m}/@.new"),
                1,
                String::new(),
            ),
        ])
        .snapshotting();
        let progress = TestProgress::new();
        let step = archive_boot_with(&config, None, true, &progress, &env(&runner));
        assert!(
            matches!(&step, BootStep::Ran(o) if o.status() == "FAIL"),
            "{step:?}"
        );
        assert!(
            progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(_, msg)| msg.contains("could not be discarded")),
            "{:?}",
            progress.logs.lock().unwrap()
        );
    }

    #[test]
    fn boot_archive_removes_a_stale_staging_subvolume_first_and_stops_if_it_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path().display().to_string();
        std::fs::create_dir(dir.path().join("@")).unwrap();
        std::fs::create_dir(dir.path().join("@.new")).unwrap();
        let (config, _conf) = archive_fixture(dir.path());
        let list = (
            format!("btrfs subvolume list {m}"),
            0,
            "ID 257 gen 9 top level 5 path nvme/root-.20261005T0100\n".to_string(),
        );
        // It cannot be removed: the live subvolume is left as it is.
        let runner = Scripted::from_owned(vec![
            list.clone(),
            (
                format!("btrfs subvolume delete {m}/@.new"),
                1,
                String::new(),
            ),
        ])
        .snapshotting();
        let progress = TestProgress::new();
        let step = archive_boot_with(&config, None, true, &progress, &env(&runner));
        assert!(
            matches!(&step, BootStep::Ran(o) if o.status() == "FAIL"),
            "{step:?}"
        );
        assert!(
            runner
                .calls()
                .iter()
                .any(|c| c.as_str() == format!("btrfs subvolume delete {m}/@.new"))
        );
        assert!(
            !runner
                .calls()
                .iter()
                .any(|c| c.contains("nvme/root-") && c.starts_with("btrfs subvolume snapshot ")),
            "no replacement is built over a stale one: {:?}",
            runner.calls()
        );
        assert!(dir.path().join("@").is_dir());
        assert!(
            progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(_, msg)| msg.contains("Stale") && msg.contains("could not be removed"))
        );
    }

    #[test]
    fn boot_archive_reports_a_replacement_that_cannot_be_moved_into_place() {
        // The scripted delete does nothing, so `@` is still there and the
        // rename of `@.new` onto it fails: said, and the archive holds the old.
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path().display().to_string();
        let live = dir.path().join("@");
        std::fs::create_dir(&live).unwrap();
        std::fs::write(live.join("old"), b"x").unwrap();
        let (config, _conf) = archive_fixture(dir.path());
        let runner = Scripted::from_owned(vec![
            (
                format!("btrfs subvolume list {m}"),
                0,
                "ID 257 gen 9 top level 5 path nvme/root-.20261005T0100\n".into(),
            ),
            (format!("btrfs subvolume delete {m}/@"), 0, String::new()),
        ])
        .snapshotting();
        let progress = TestProgress::new();
        let step = archive_boot_with(&config, None, true, &progress, &env(&runner));
        assert!(
            matches!(&step, BootStep::Ran(o) if o.status() == "FAIL" && o.updated == 0),
            "{step:?}"
        );
        assert!(
            progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(l, msg)| *l == LogLevel::Error && msg.starts_with("Renamed nothing:"))
        );
        assert!(live.join("old").exists());
    }

    #[test]
    fn boot_outcome_status_and_detail_are_the_scripts_words() {
        let mut o = BootOutcome {
            updated: 1,
            skipped: 2,
            ..Default::default()
        };
        assert_eq!(
            (o.status(), o.detail()),
            ("OK", "1 updated, 2 skipped".to_string())
        );
        o.warnings.push("w".into());
        assert_eq!(
            (o.status(), o.detail()),
            ("WARN", "1 updated, 2 skipped, 1 warnings".to_string())
        );
        o.failures.push("f".into());
        assert_eq!(
            (o.status(), o.detail()),
            ("FAIL", "1 updated, 1 failed".to_string())
        );
    }

    #[test]
    fn an_incremental_run_creates_a_missing_boot_subvolume_and_never_replaces_one() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path().display().to_string();
        let (config, _conf) = archive_fixture(dir.path());
        let list = (
            format!("btrfs subvolume list {m}"),
            0,
            "ID 257 gen 9 top level 5 path nvme/root-.20261005T0100\n".to_string(),
        );
        // Absent: created from the newest snapshot.
        let runner = Scripted::from_owned(vec![list.clone()]).snapshotting();
        let step = archive_boot_with(&config, None, false, &TestProgress::new(), &env(&runner));
        assert_eq!(
            runner.calls(),
            [
                format!("btrfs subvolume list {m}"),
                format!("btrfs subvolume snapshot {m}/nvme/root-.20261005T0100 {m}/@")
            ]
        );
        assert!(
            matches!(&step, BootStep::Ran(o) if o.updated == 1 && o.failures.is_empty()),
            "{step:?}"
        );
        // Present: skipped, nothing archived, nothing deleted.
        std::fs::create_dir_all(dir.path().join("@")).unwrap();
        let runner = Scripted::from_owned(vec![list]).snapshotting();
        let step = archive_boot_with(&config, None, false, &TestProgress::new(), &env(&runner));
        assert_eq!(runner.calls(), [format!("btrfs subvolume list {m}")]);
        assert!(
            matches!(&step, BootStep::Ran(o) if o.skipped == 1 && o.updated == 0),
            "{step:?}"
        );
    }

    #[test]
    fn a_disabled_boot_step_runs_nothing_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, _conf) = archive_fixture(dir.path());
        config.boot.enabled = false;
        let runner = Scripted::from_owned(vec![]);
        assert_eq!(
            archive_boot_with(&config, None, true, &TestProgress::new(), &env(&runner)),
            BootStep::DisabledInConfig
        );
        assert!(runner.calls().is_empty());
        assert_eq!(BootStep::DisabledInConfig.row(), "OK  (disabled in config)");
        assert_eq!(BootStep::NotSelected.row(), "N/A  (not selected)");
    }

    /// btrbk always succeeds with no output (the boot step is under test, not
    /// the snapshot step); every other command goes to the script.
    /// With `.1` set, every `btrfs` other than the listing cannot be spawned.
    struct QuietBtrbk<'a>(&'a Scripted, bool);

    impl CommandRunner for QuietBtrbk<'_> {
        fn output(&self, cmd: &mut Command) -> std::io::Result<std::process::Output> {
            if cmd.get_program() == "btrbk" {
                return Command::new("true").output();
            }
            if self.1
                && cmd.get_program() == "btrfs"
                && cmd.get_args().next().is_some_and(|a| {
                    a != "subvolume" || cmd.get_args().nth(1).is_some_and(|b| b != "list")
                })
            {
                return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
            }
            self.0.output(cmd)
        }
        fn stream(
            &self,
            cmd: &mut Command,
            _: &mut dyn FnMut(&str),
        ) -> std::io::Result<std::process::Output> {
            self.output(cmd)
        }
    }

    /// The classification table of `.claude/docs/rules-reference/backup.md`
    /// §Boot Subvolume Archival (summarised in `.claude/rules/backup.md`), driven through `run_backup_with`: for every FAIL the run
    /// fails, for every WARN (an absence) it does not, and the counts are the
    /// script's. One row per situation; do not shorten.
    #[test]
    fn every_failure_of_the_boot_step_fails_the_run_and_every_absence_only_warns() {
        const SNAP: &str = "nvme/root-.20261005T0100";
        // (case, mode, status, updated, skipped)
        let cases: [(&str, BackupMode, &str, usize, usize); 17] = [
            ("conf-unreadable", BackupMode::Full, "FAIL", 0, 0),
            ("listing-unreadable", BackupMode::Full, "FAIL", 0, 0),
            ("archive-fails", BackupMode::Full, "FAIL", 0, 0),
            ("stale-staging-stuck", BackupMode::Full, "FAIL", 0, 0),
            ("staging-fails", BackupMode::Full, "FAIL", 0, 0),
            ("delete-fails", BackupMode::Full, "FAIL", 0, 0),
            ("rename-fails", BackupMode::Full, "FAIL", 0, 0),
            ("no-snapshot-name", BackupMode::Full, "WARN", 0, 0),
            // The directory is btrbk's (bd 5237.11): the first target_subdirs
            // entry, else the source label. No entry: the label's snapshot is
            // found and used; a later entry, which btrbk never writes, is not
            // searched; a boot subvolume no source lists is an absence.
            (
                "snapshot-only-under-later-subdir",
                BackupMode::Full,
                "WARN",
                0,
                0,
            ),
            ("no-target-subdirs-uses-label", BackupMode::Full, "OK", 1, 0),
            ("no-source-lists-subvol", BackupMode::Full, "WARN", 0, 0),
            ("no-snapshot-of-series", BackupMode::Full, "WARN", 0, 0),
            // Creating an absent one fails, in either mode.
            ("absent-create-fails-full", BackupMode::Full, "FAIL", 0, 0),
            (
                "absent-create-fails-incremental",
                BackupMode::Incremental,
                "FAIL",
                0,
                0,
            ),
            // `btrfs` cannot be run at all (after the listing was read).
            ("btrfs-unspawnable", BackupMode::Full, "FAIL", 0, 0),
            // An incremental run leaves an existing boot subvolume alone.
            ("incremental-exists", BackupMode::Incremental, "OK", 0, 1),
            // The control: nothing wrong, so nothing is flagged.
            ("replaced-cleanly", BackupMode::Full, "OK", 1, 0),
        ];
        for (case, mode, status, updated, skipped) in cases {
            let dir = tempfile::tempdir().unwrap();
            let m = dir.path().display().to_string();
            let live = dir.path().join("@");
            std::fs::create_dir(&live).unwrap();
            std::fs::write(live.join("marker"), b"live").unwrap();
            let (mut config, mut conf) = archive_fixture(dir.path());
            let mut script = vec![(
                format!("btrfs subvolume list {m}"),
                0,
                format!("ID 257 gen 9 top level 5 path {SNAP}\n"),
            )];
            let stage = format!("btrfs subvolume snapshot {m}/{SNAP} {m}/@.new");
            let mut failing = None;
            match case {
                "conf-unreadable" => {
                    config.general.btrbk_conf = "/nonexistent/btrbk.conf".into();
                }
                "listing-unreadable" => script[0].1 = 1,
                "archive-fails" => failing = Some(format!("{m}/@ ")),
                "stale-staging-stuck" => {
                    std::fs::create_dir(dir.path().join("@.new")).unwrap();
                    script.push((
                        format!("btrfs subvolume delete {m}/@.new"),
                        1,
                        String::new(),
                    ));
                }
                "staging-fails" => script.push((stage, 1, String::new())),
                "delete-fails" => {
                    script.push((format!("btrfs subvolume delete {m}/@"), 1, String::new()));
                }
                // The scripted delete removes nothing, so the live one is
                // still there and the rename onto it fails.
                "rename-fails" => {
                    script.push((format!("btrfs subvolume delete {m}/@"), 0, String::new()));
                }
                "no-snapshot-name" => conf = write_btrbk_conf("@home", "home"),
                "no-target-subdirs-uses-label" => {
                    config.sources[0].target_subdirs.clear();
                    let label_snap = format!("{}/root-.20261005T0100", config.sources[0].label);
                    script[0].2 = format!("ID 257 gen 9 top level 5 path {label_snap}\n");
                }
                "snapshot-only-under-later-subdir" => {
                    config.sources[0].target_subdirs = vec!["first".into(), "nvme".into()];
                }
                "no-source-lists-subvol" => config.sources[0].subvolumes[0].name = "@other".into(),
                "no-snapshot-of-series" => {
                    script[0].2 = "ID 9 gen 1 top level 5 path other/x\n".into()
                }
                "absent-create-fails-full" | "absent-create-fails-incremental" => {
                    std::fs::remove_dir_all(&live).unwrap();
                    script.push((
                        format!("btrfs subvolume snapshot {m}/{SNAP} {m}/@"),
                        1,
                        String::new(),
                    ));
                }
                "replaced-cleanly" | "incremental-exists" | "btrfs-unspawnable" => {}
                other => panic!("{other}"),
            }
            if case == "no-snapshot-name" {
                config.general.btrbk_conf = conf.path().to_string_lossy().into_owned();
            }
            let mut scripted = Scripted::from_owned(script).snapshotting();
            if let Some(f) = &failing {
                scripted = scripted.failing_snapshots_of(f);
            }
            let replaces = matches!(case, "replaced-cleanly" | "no-target-subdirs-uses-label");
            if replaces {
                scripted = scripted.deleting_too(vec![format!("{m}/@")]);
            }
            let runner = QuietBtrbk(&scripted, case == "btrfs-unspawnable");
            let host = env(&runner);
            let options = BackupOptions {
                mode: Some(mode),
                steps: BtrbkSteps::SnapshotOnly,
                boot_archive: true,
                targets: Some(labels(&["primary-22tb"])),
                ..Default::default()
            };
            let mut result =
                run_backup_with(&config, &options, &TestProgress::new(), &host).unwrap();
            // The target-directory step asks the host whether the target is a
            // mount point, and a tempdir is not one: that complaint is about the
            // fixture, not the boot step, so it is set aside.
            result
                .errors
                .retain(|e| !e.starts_with("Target directories missing"));
            result.success = result.errors.is_empty();
            let BootStep::Ran(o) = &result.boot else {
                panic!("{case}: {:?}", result.boot)
            };
            assert_eq!(
                (o.status(), o.updated, o.skipped),
                (status, updated, skipped),
                "{case}: {o:?}"
            );
            let boot_errors = result
                .errors
                .iter()
                .filter(|e| e.starts_with(BOOT_ERROR_PREFIX))
                .count();
            assert_eq!(boot_errors, o.failures.len(), "{case}: {:?}", result.errors);
            // The run fails exactly for a FAIL, and for nothing else here.
            assert_eq!(
                result.success,
                status != "FAIL",
                "{case}: {:?}",
                result.errors
            );
            if status != "FAIL" {
                assert!(result.errors.is_empty(), "{case}: {:?}", result.errors);
            }
            let absent = case.starts_with("absent-");
            // Whatever failed, the live subvolume (or its replacement, on a
            // clean run) is still there: nothing leaves `@` absent. (Where it
            // was absent to begin with, a failed create leaves it absent.)
            assert_eq!(
                live.is_dir(),
                !absent,
                "{case}: the live subvolume survives"
            );
            if !replaces && !absent {
                assert!(live.join("marker").exists(), "{case}: and it is untouched");
            }
            if case == "incremental-exists" {
                assert!(
                    !scripted
                        .calls()
                        .iter()
                        .any(|c| c.contains("archive") || c.starts_with("btrfs subvolume delete")),
                    "nothing archived or deleted: {:?}",
                    scripted.calls()
                );
            }
        }
    }

    /// A stat that fails is a FAIL and nothing is mutated — never "absent".
    /// Live: a subvolume name one byte over the 255-byte file-name limit, so
    /// its stat fails with ENAMETOOLONG — an error root cannot bypass (a
    /// mode-000 directory would pass as root, as CI's container runs).
    #[test]
    fn a_live_subvolume_that_cannot_be_statted_fails_and_nothing_runs_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path().display().to_string();
        let name = "v".repeat(256);
        let conf = write_btrbk_conf(&name, "root-");
        let (mut config, _unused) = archive_fixture(dir.path());
        config.general.btrbk_conf = conf.path().to_string_lossy().into_owned();
        config.boot.subvolumes = vec![name.clone()];
        config.sources[0].subvolumes = vec![SubvolConfig {
            name: name.clone(),
            ..Default::default()
        }];
        let runner = Scripted::from_owned(vec![(
            format!("btrfs subvolume list {m}"),
            0,
            "ID 257 gen 9 top level 5 path nvme/root-.20261005T0100\n".into(),
        )])
        .snapshotting();
        let step = archive_boot_with(&config, None, true, &TestProgress::new(), &env(&runner));
        assert!(
            matches!(&step, BootStep::Ran(o) if o.status() == "FAIL" && o.updated == 0
                && o.failures[0].contains("Cannot tell whether") && o.failures[0].contains(&name)),
            "{step:?}"
        );
        assert_eq!(runner.calls(), [format!("btrfs subvolume list {m}")]);
    }

    /// Staging: a subvolume name whose `.new` is one byte too long for a file
    /// name, so only the staging stat fails. Nothing is archived, built or
    /// deleted.
    #[test]
    fn a_staging_path_that_cannot_be_statted_fails_before_building_or_deleting() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path().display().to_string();
        let name = "v".repeat(252);
        std::fs::create_dir(dir.path().join(&name)).unwrap();
        let conf = write_btrbk_conf(&name, "root-");
        let (mut config, _unused) = archive_fixture(dir.path());
        config.general.btrbk_conf = conf.path().to_string_lossy().into_owned();
        config.boot.subvolumes = vec![name.clone()];
        config.sources[0].subvolumes = vec![SubvolConfig {
            name: name.clone(),
            ..Default::default()
        }];
        let runner = Scripted::from_owned(vec![(
            format!("btrfs subvolume list {m}"),
            0,
            "ID 257 gen 9 top level 5 path nvme/root-.20261005T0100\n".into(),
        )])
        .snapshotting();
        let step = archive_boot_with(&config, None, true, &TestProgress::new(), &env(&runner));
        assert!(
            matches!(&step, BootStep::Ran(o) if o.status() == "FAIL" && o.updated == 0
                && o.failures[0].contains("Cannot tell whether")),
            "{step:?}"
        );
        let calls = runner.calls();
        assert!(
            !calls
                .iter()
                .any(|c| c.contains(".new") || c.contains("delete")),
            "nothing built or deleted: {calls:?}"
        );
        assert_eq!(calls.len(), 1, "only the listing ran: {calls:?}");
        assert!(dir.path().join(&name).is_dir());
    }

    /// What the step does for one boot subvolume, called directly so the
    /// archive timestamp is the test's, not the clock's.
    fn one_boot_subvol(
        dir: &Path,
        runner: &dyn CommandRunner,
        replace: bool,
    ) -> (BootOutcome, TestProgress) {
        let (config, _conf) = archive_fixture(dir);
        let progress = TestProgress::new();
        let mut out = BootOutcome::default();
        let run = BootRun {
            runner,
            btrbk_conf: &config.general.btrbk_conf,
            replace,
            ts: "20261006T000000",
        };
        let item = BootPlanItem {
            subvol: "@".into(),
            snapshot_name: Some("root-".into()),
            subdirs: vec!["nvme".into()],
        };
        update_boot_subvol(
            &run,
            &config.targets[0],
            &item,
            "ID 257 gen 9 top level 5 path nvme/root-.20261005T0100\n",
            &mut out,
            &progress,
        );
        (out, progress)
    }

    /// bd tens: `btrfs subvolume snapshot -r <live> <existing directory>`
    /// nests inside it and succeeds, so an archive destination that exists —
    /// a directory, a file, or a symlink, dangling or not — is a FAIL before
    /// anything is written. Control: with it absent the same call archives.
    #[test]
    fn an_archive_destination_that_exists_fails_before_anything_is_written() {
        for kind in ["dir", "file", "dangling-symlink"] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("@")).unwrap();
            let archive = dir.path().join("@.archive.20261006T000000");
            match kind {
                "dir" => std::fs::create_dir(&archive).unwrap(),
                "file" => std::fs::write(&archive, b"x").unwrap(),
                _ => std::os::unix::fs::symlink("nowhere", &archive).unwrap(),
            }
            let runner = Scripted::from_owned(vec![]).snapshotting();
            let (out, _p) = one_boot_subvol(dir.path(), &runner, true);
            assert_eq!(out.status(), "FAIL", "{kind}: {out:?}");
            assert!(
                out.failures[0].contains("archive destination")
                    && out.failures[0].contains("already exists")
                    && out.failures[0].contains("leaving @ untouched"),
                "{kind}: {:?}",
                out.failures
            );
            assert!(runner.calls().is_empty(), "{kind}: {:?}", runner.calls());
            assert!(dir.path().join("@").is_dir(), "{kind}");
        }
        // The control: nothing at the archive path, so the step archives.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("@")).unwrap();
        let runner = Scripted::from_owned(vec![]).snapshotting();
        let (_out, _p) = one_boot_subvol(dir.path(), &runner, true);
        assert!(
            runner.calls()[0].starts_with("btrfs subvolume snapshot -r "),
            "{:?}",
            runner.calls()
        );
    }

    /// bd azvo (i): a symlink at the live path is not a subvolume. Dangling
    /// (`try_exists` read it as absent and would create through it) or not,
    /// in either mode: a FAIL for that subvolume and nothing is run.
    #[test]
    fn a_symlink_at_the_live_path_fails_in_either_mode_and_nothing_runs() {
        for (kind, target) in [("dangling", "nowhere"), ("to-a-directory", "real")] {
            for replace in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                std::fs::create_dir(dir.path().join("real")).unwrap();
                std::os::unix::fs::symlink(target, dir.path().join("@")).unwrap();
                let runner = Scripted::from_owned(vec![]).snapshotting();
                let (out, _p) = one_boot_subvol(dir.path(), &runner, replace);
                assert_eq!(out.status(), "FAIL", "{kind} {replace}: {out:?}");
                assert!(
                    out.failures[0].contains("is a symbolic link, not a subvolume"),
                    "{kind} {replace}: {:?}",
                    out.failures
                );
                assert_eq!((out.updated, out.skipped), (0, 0), "{kind} {replace}");
                assert!(
                    runner.calls().is_empty(),
                    "{kind} {replace}: {:?}",
                    runner.calls()
                );
                assert!(
                    std::fs::symlink_metadata(dir.path().join("@"))
                        .unwrap()
                        .file_type()
                        .is_symlink(),
                    "{kind} {replace}: the link is as it was"
                );
            }
        }
    }

    /// A symlink at `<subvol>.new` (dangling or not): `btrfs subvolume delete`
    /// would follow it, so it is a FAIL before the first write (archive
    /// included), not a "stale staging" to delete.
    #[test]
    fn a_symlink_at_the_staging_path_fails_before_any_write() {
        for (kind, target) in [("dangling", "nowhere"), ("to-a-directory", "real")] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("real")).unwrap();
            std::fs::create_dir(dir.path().join("@")).unwrap();
            std::os::unix::fs::symlink(target, dir.path().join("@.new")).unwrap();
            let runner = Scripted::from_owned(vec![]).snapshotting();
            let (out, _p) = one_boot_subvol(dir.path(), &runner, true);
            assert_eq!(out.status(), "FAIL", "{kind}: {out:?}");
            assert!(
                out.failures[0].contains("@.new is a symbolic link"),
                "{kind}: {:?}",
                out.failures
            );
            assert!(runner.calls().is_empty(), "{kind}: {:?}", runner.calls());
            assert!(
                std::fs::symlink_metadata(dir.path().join("@.new"))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{kind}: the link is as it was"
            );
        }
    }

    /// `Config::load` does not run `validate`: `archive_boot_with` itself
    /// refuses a repeated boot subvolume, a repeated target label or mount, and
    /// a `.`/`..` subvolume, as a whole-step FAIL before any btrfs call.
    #[test]
    fn archive_boot_refuses_an_invalid_boot_input_before_any_btrfs_call() {
        type Break = fn(&mut Config, &Path);
        let cases: [(&str, Break, &str); 4] = [
            (
                "repeated subvolume",
                |c, _| c.boot.subvolumes = vec!["@".into(), "@".into()],
                "more than once",
            ),
            (
                "dot subvolume",
                |c, _| c.boot.subvolumes = vec!["..".into()],
                "'.' or '..'",
            ),
            (
                "repeated label",
                |c, d| {
                    let t = another_target(c, "t-other", &d.join("x"), TargetRole::Primary);
                    c.targets.push(Target {
                        label: c.targets[0].label.clone(),
                        ..t
                    });
                },
                "labels must be unique",
            ),
            (
                "repeated mount",
                |c, _| {
                    let t = Target {
                        label: "other".into(),
                        ..c.targets[0].clone()
                    };
                    c.targets.push(t);
                },
                "mounts must be unique",
            ),
        ];
        for (name, brk, needle) in cases {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("@")).unwrap();
            let (mut config, _conf) = archive_fixture(dir.path());
            brk(&mut config, dir.path());
            let runner = Scripted::from_owned(vec![]).snapshotting();
            let step = archive_boot_with(&config, None, true, &TestProgress::new(), &env(&runner));
            let BootStep::Ran(o) = &step else {
                panic!("{name}: {step:?}")
            };
            assert_eq!(o.status(), "FAIL", "{name}: {step:?}");
            assert!(o.failures[0].contains(needle), "{name}: {:?}", o.failures);
            assert!(runner.calls().is_empty(), "{name}: {:?}", runner.calls());
        }
    }

    /// bd azvo (ii): no targets configured is a WARN, never a quiet OK.
    #[test]
    fn no_targets_configured_is_a_warn_and_nothing_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, _conf) = archive_fixture(dir.path());
        config.targets.clear();
        let runner = Scripted::from_owned(vec![]);
        let step = archive_boot_with(&config, None, true, &TestProgress::new(), &env(&runner));
        assert!(
            matches!(&step, BootStep::Ran(o) if o.status() == "WARN" && o.warnings.len() == 1),
            "{step:?}"
        );
        assert!(runner.calls().is_empty());
    }

    /// bd azvo (iv): the listing path is the last whitespace-delimited field,
    /// trailing whitespace and CR ignored — the script's rule, from the shared
    /// fixture's rows (the bash suite asserts the same answers).
    #[test]
    fn the_listing_path_ignores_trailing_whitespace_and_cr() {
        for (line, want) in [
            ("ID 1 gen 2 top level 5 path a/b", Some("a/b")),
            ("ID 1 gen 2 top level 5 path a/b ", Some("a/b")),
            ("ID 1 gen 2 top level 5 path a/b\t", Some("a/b")),
            ("ID 1 gen 2 top level 5 path a/b\r", Some("a/b")),
            ("ID 1 gen 2 top level 5 path a/b \t\r", Some("a/b")),
            ("ID 1 gen 2 top level 5 path a/b\x0B\x0C", Some("a/b")),
            ("   \t ", None),
            ("", None),
        ] {
            assert_eq!(listing_path(line), want, "{line:?}");
        }
    }

    #[test]
    fn the_dry_run_says_what_the_boot_step_would_do() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, _conf) = archive_fixture(dir.path());
        let say = |config: &Config, mode| {
            let runner = Scripted::from_owned(vec![]);
            let host = env(&runner);
            let options = BackupOptions {
                mode: Some(mode),
                dry_run: true,
                boot_archive: true,
                targets: Some(labels(&["primary-22tb"])),
                ..Default::default()
            };
            let progress = TestProgress::new();
            let result = run_backup_with(config, &options, &progress, &host).unwrap();
            assert!(runner.calls().is_empty(), "{:?}", runner.calls());
            // (Only the fixture's "not a mount point" complaint, as above.)
            assert!(
                result
                    .errors
                    .iter()
                    .all(|e| e.starts_with("Target directories missing")),
                "{:?}",
                result.errors
            );
            progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .map(|(_, m)| m.clone())
                .collect::<Vec<_>>()
        };
        let has = |logs: &[String], text: &str| logs.iter().any(|l| l.contains(text));
        let full = say(&config, BackupMode::Full);
        assert!(
            has(&full, "would archive and replace boot subvolumes"),
            "{full:?}"
        );
        let inc = say(&config, BackupMode::Incremental);
        assert!(
            has(
                &inc,
                "would create any missing boot subvolume (never replace one)"
            ),
            "{inc:?}"
        );
        assert!(!has(&inc, "would archive and replace"), "{inc:?}");
        config.boot.enabled = false;
        let off = say(&config, BackupMode::Full);
        assert!(has(&off, "boot subvolumes: disabled in config"), "{off:?}");
    }

    // -- a run mounts nothing itself (bd DAS-Backup-Manager-7tx 3, 8cf) ----------
    //
    // `run_backup` used to mount any source volume it did not find mounted, with
    // a raw `mount` after the guard that owns the job's mounts had finished,
    // and nothing ever unmounted it. The caller mounts (and gives back); the
    // run only checks.

    /// The run's config: `/proc` stands in for the one target that is
    /// mounted, a second one is absent, and of the two sources only
    /// `nvme-root`'s volume is mounted.
    fn live_config() -> Config {
        let mut config = make_test_config();
        config.targets.push(Target {
            label: "recovery".into(),
            mount: "/nonexistent/das/recovery".into(),
            ..config.targets[0].clone()
        });
        config
    }

    fn live_options() -> BackupOptions {
        BackupOptions {
            mode: Some(BackupMode::Incremental),
            sources: Some(labels(&["nvme-root"])),
            targets: Some(labels(&["primary-22tb"])),
            ..Default::default()
        }
    }

    #[test]
    fn a_live_run_goes_to_the_selected_target_only_and_mounts_nothing_itself() {
        // `other-src` is not selected, the absent `recovery` target
        // is not ticked: the run names `/proc/self/root` and `home` to btrbk.
        let f = "/proc/self/root /proc/self/home";
        let runner = Scripted::from_owned(vec![
            (
                btrbk_at(
                    "/nonexistent/btrbk.conf",
                    &format!("--format=raw --preserve-snapshots snapshot {f}"),
                ),
                0,
                tx_log(&["/s/a.1", "/s/b.1"], &[], true),
            ),
            (
                btrbk_at("/nonexistent/btrbk.conf", &format!("resume {f}")),
                0,
                ">>> /t/a.1\n".into(),
            ),
            (
                btrbk_at(
                    "/nonexistent/btrbk.conf",
                    &format!("--format=raw list latest {f}"),
                ),
                0,
                raw_row("/s/a.1", "/t/a.1") + &raw_row("/s/b.1", "/t/b.1"),
            ),
        ]);
        let progress = TestProgress::new();
        let nvme_mounted = |p: &Path| p == Path::new("/.btrfs-nvme");
        let host = StepEnv {
            is_mountpoint: &nvme_mounted,
            ..env(&runner)
        };
        let result = run_backup_with(&live_config(), &live_options(), &progress, &host).unwrap();
        assert!(result.success, "{:?}", result.errors);
        assert_eq!(
            (result.snapshots_created, result.snapshots_sent),
            (Some(2), Some(2))
        );
        let calls = runner.calls();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("mount ") || c.starts_with("mountpoint ")),
            "the run mounts nothing: {calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.contains("nonexistent/das/recovery")),
            "the unticked, absent target is not named to btrbk: {calls:?}"
        );
    }

    /// bd DAS-Backup-Manager-03j3: a run whose sync failed goes on (the
    /// configured subvolumes are still backed up), but btrbk reads the file,
    /// not config.toml. When the file is no longer what config.toml renders,
    /// btrbk would act on what it declares — unfiltered when everything is
    /// selected — so the run refuses before btrbk; when it is, it goes on.
    #[test]
    fn a_failed_sync_runs_btrbk_only_on_a_btrbk_conf_that_config_toml_renders() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("btrbk.conf");
        let mut config = live_config();
        config.general.btrbk_conf = conf.to_string_lossy().into_owned();
        let options = BackupOptions {
            subvolume_sync: Some(failed_sync()),
            ..live_options()
        };
        let nvme_mounted = |p: &Path| p == Path::new("/.btrfs-nvme");

        // Stale: an entry config.toml no longer has.
        std::fs::write(&conf, "volume /old\n  subvolume @gone\n").unwrap();
        let runner = Scripted::from_owned(vec![]);
        let host = StepEnv {
            is_mountpoint: &nvme_mounted,
            ..env(&runner)
        };
        let err = run_backup_with(&config, &options, &TestProgress::new(), &host)
            .expect_err("a stale btrbk.conf is refused")
            .to_string();
        assert!(err.contains("is not what config.toml renders"), "{err}");
        assert!(
            !runner.calls().iter().any(|c| c.contains("btrbk")),
            "btrbk never ran: {:?}",
            runner.calls()
        );

        // Current: the run goes on to btrbk.
        std::fs::write(
            &conf,
            crate::btrbk_conf::render_btrbk_conf(&config).unwrap(),
        )
        .unwrap();
        let runner = Scripted::from_owned(vec![]);
        let host = StepEnv {
            is_mountpoint: &nvme_mounted,
            ..env(&runner)
        };
        let _ = run_backup_with(&config, &options, &TestProgress::new(), &host);
        assert!(
            runner.calls().iter().any(|c| c.contains("btrbk")),
            "a current btrbk.conf reaches btrbk: {:?}",
            runner.calls()
        );
    }

    /// A live run's result, recorded and read back from the history the way
    /// the GUI reads it.
    fn recorded(result: &BackupResult) -> crate::report::BackupRun {
        let db = Database::open(":memory:").unwrap();
        crate::report::record_backup_run(&db, result).unwrap();
        crate::report::get_backup_history(&db, 1).unwrap().remove(0)
    }

    // -- bytes_sent: the growth of the targets, measured around the btrbk steps --
    //
    // btrbk reports no transfer size, so the run reads the targets' usage
    // before its steps and, when something was created or sent and the steps
    // themselves reported no size, again after: the difference is what was
    // sent. `readings` are what the usage reads in turn.

    /// A live run of `options` with btrbk answering `script`, the usage of
    /// its one target reading `readings` in turn (the last one repeats).
    /// Returns the result and how many readings were taken.
    fn live_run_measuring(
        options: BackupOptions,
        script: Vec<(String, i32, String)>,
        readings: &[u64],
    ) -> (BackupResult, usize) {
        let readings: Vec<TargetUsage> = readings
            .iter()
            .map(|&n| TargetUsage::from([("primary-22tb".to_string(), Some(n))]))
            .collect();
        live_run_reading(options, script, &readings)
    }

    /// [`live_run_measuring`] with whole readings: which targets were
    /// mounted, and which could be read.
    fn live_run_reading(
        options: BackupOptions,
        script: Vec<(String, i32, String)>,
        readings: &[TargetUsage],
    ) -> (BackupResult, usize) {
        let runner = Scripted::from_owned(script);
        let taken = std::cell::Cell::new(0usize);
        let usage = |_: &Config, _: &dyn ProgressCallback| {
            let n = taken.get();
            taken.set(n + 1);
            readings[n.min(readings.len() - 1)].clone()
        };
        let nvme_mounted = |p: &Path| p == Path::new("/.btrfs-nvme");
        let host = StepEnv {
            is_mountpoint: &nvme_mounted,
            usage: &usage,
            ..env(&runner)
        };
        let options = BackupOptions {
            sources: Some(labels(&["nvme-root"])),
            targets: Some(labels(&["primary-22tb"])),
            ..options
        };
        let result =
            run_backup_with(&live_config(), &options, &TestProgress::new(), &host).unwrap();
        (result, taken.get())
    }

    /// The scripted btrbk of a live run: `snapshot`, `resume` (printing
    /// `resume_out`, exiting `resume_status`) and the listing of `rows`.
    fn btrbk_script(
        resume_status: i32,
        resume_out: &str,
        rows: &str,
    ) -> Vec<(String, i32, String)> {
        let f = "/proc/self/root /proc/self/home";
        let at = |args: &str| btrbk_at("/nonexistent/btrbk.conf", args);
        vec![
            (
                at(&format!("--format=raw --preserve-snapshots snapshot {f}")),
                0,
                tx_log(&["/s/a.1"], &[], true),
            ),
            (at(&format!("resume {f}")), resume_status, resume_out.into()),
            (
                at(&format!("--format=raw list latest {f}")),
                0,
                rows.to_string(),
            ),
        ]
    }

    #[test]
    fn bytes_sent_is_the_growth_of_the_targets_when_something_was_created_and_sent() {
        let row = raw_row("/s/a.1", "/t/a.1");
        let (result, taken) = live_run_measuring(
            BackupOptions::default(),
            btrbk_script(0, ">>> /t/a.1\n", &row),
            &[1000, 5000],
        );
        assert!(result.success, "{:?}", result.errors);
        assert_eq!(
            (result.snapshots_created, result.snapshots_sent),
            (Some(1), Some(1))
        );
        assert_eq!(result.bytes_sent, Some(4000));
        assert_eq!(taken, 2, "before the steps and after them");
    }

    #[test]
    fn bytes_sent_is_measured_for_a_send_alone_and_for_a_snapshot_alone() {
        let row = raw_row("/s/a.1", "/t/a.1");
        let send_only = BackupOptions {
            steps: BtrbkSteps::SendOnly,
            ..Default::default()
        };
        let (result, taken) = live_run_measuring(
            send_only,
            btrbk_script(0, ">>> /t/a.1\n", &row),
            &[1000, 5000],
        );
        assert_eq!(
            (result.snapshots_created, result.snapshots_sent),
            (Some(0), Some(1))
        );
        assert_eq!((result.bytes_sent, taken), (Some(4000), 2));

        let snapshot_only = BackupOptions {
            steps: BtrbkSteps::SnapshotOnly,
            ..Default::default()
        };
        let (result, taken) =
            live_run_measuring(snapshot_only, btrbk_script(0, "", &row), &[1000, 5000]);
        assert_eq!(
            (result.snapshots_created, result.snapshots_sent),
            (Some(1), Some(0))
        );
        assert_eq!((result.bytes_sent, taken), (Some(4000), 2));
    }

    #[test]
    fn a_step_that_failed_still_leaves_what_the_other_one_sent_to_be_measured() {
        // The send fails (btrbk exit 10): its count is unknown, the snapshot
        // step created one, so the targets are read again.
        let row = raw_row("/s/a.1", "/t/a.1");
        let (result, taken) = live_run_measuring(
            BackupOptions::default(),
            btrbk_script(10, "", &row),
            &[1000, 5000],
        );
        assert!(!result.success);
        assert_eq!(
            (result.snapshots_created, result.snapshots_sent),
            (Some(1), None)
        );
        assert_eq!((result.bytes_sent, taken), (Some(4000), 2));
    }

    #[test]
    fn nothing_created_or_sent_sends_zero_bytes_whatever_the_second_reading_says() {
        let (result, taken) = live_run_measuring(
            BackupOptions {
                steps: BtrbkSteps::SendOnly,
                ..Default::default()
            },
            btrbk_script(0, "", ""),
            &[1000, 5000],
        );
        assert!(result.success, "{:?}", result.errors);
        assert_eq!(
            (result.snapshots_created, result.snapshots_sent),
            (Some(0), Some(0))
        );
        // The second reading is `growth.log`'s; the measurement is not
        // derived from it (5000 - 1000 would be 4000, not 0).
        assert_eq!((result.bytes_sent, taken), (Some(0), 2));
    }

    #[test]
    fn a_size_btrbk_reported_is_kept_and_not_replaced_by_the_second_reading() {
        let row = raw_row("/s/a.1", "/t/a.1");
        let (result, taken) = live_run_measuring(
            BackupOptions {
                steps: BtrbkSteps::SendOnly,
                ..Default::default()
            },
            btrbk_script(0, ">>> /t/a.1 (incremental, 2.0 MiB)\n", &row),
            &[1000, 5000],
        );
        assert_eq!(result.bytes_sent, Some(2 * 1_048_576));
        // The step's own figure is the answer; the second reading is
        // `growth.log`'s.
        assert_eq!(taken, 2);
    }

    #[test]
    fn a_run_whose_counts_are_unknown_reads_the_targets_again_and_never_assumes_zero() {
        // Both steps fail (btrbk exit 10): nothing is known about what was
        // created or sent, so it is measured, not read as "nothing was done"
        // (bd DAS-Backup-Manager-3lpr).
        let f = "/proc/self/root /proc/self/home";
        let at = |args: &str| btrbk_at("/nonexistent/btrbk.conf", args);
        let row = raw_row("/s/a.1", "/t/a.1");
        let script = vec![
            (
                at(&format!("--format=raw --preserve-snapshots snapshot {f}")),
                10,
                String::new(),
            ),
            (at(&format!("resume {f}")), 10, String::new()),
            (at(&format!("--format=raw list latest {f}")), 0, row),
        ];
        let (result, taken) = live_run_measuring(BackupOptions::default(), script, &[1000, 5000]);
        assert_eq!(
            (result.snapshots_created, result.snapshots_sent),
            (None, None)
        );
        assert_eq!((result.bytes_sent, taken), (Some(4000), 2));
    }

    #[test]
    fn a_target_read_before_the_steps_and_not_after_leaves_bytes_unknown() {
        let row = raw_row("/s/a.1", "/t/a.1");
        let read = |pairs: &[(&str, Option<u64>)]| -> TargetUsage {
            pairs.iter().map(|(l, n)| (l.to_string(), *n)).collect()
        };
        let both = read(&[("primary-22tb", Some(1000)), ("recovery-b", Some(500))]);
        for after in [
            read(&[("primary-22tb", Some(5000))]),
            read(&[("primary-22tb", Some(5000)), ("recovery-b", None)]),
        ] {
            let (result, taken) = live_run_reading(
                BackupOptions::default(),
                btrbk_script(0, ">>> /t/a.1\n", &row),
                &[both.clone(), after.clone()],
            );
            assert_eq!((result.bytes_sent, taken), (None, 2), "{after:?}");
            let history = recorded(&result);
            assert_eq!(history.bytes_sent, None, "stored as NULL, not 0");
        }
    }

    #[test]
    fn bytes_grown_sums_each_targets_own_growth() {
        let read = |pairs: &[(&str, Option<u64>)]| -> TargetUsage {
            pairs.iter().map(|(l, n)| (l.to_string(), *n)).collect()
        };
        let before = read(&[("a", Some(1000)), ("b", Some(500))]);
        // b shrank (retention cleanup): it grew by 0, and a's growth is not
        // eaten by b's shrinking.
        let after = read(&[("a", Some(5000)), ("b", Some(200))]);
        assert_eq!(bytes_grown(&before, &after), Some(4000));
        // A target mounted for neither reading sent nothing.
        assert_eq!(
            bytes_grown(&TargetUsage::new(), &TargetUsage::new()),
            Some(0)
        );
        // Read after and not before: unknown, never its whole used space.
        assert_eq!(bytes_grown(&read(&[("a", Some(1000))]), &after), None);
    }

    #[test]
    fn a_target_that_shrank_during_the_run_sent_zero_bytes_not_a_wrapped_number() {
        let row = raw_row("/s/a.1", "/t/a.1");
        let (result, taken) = live_run_measuring(
            BackupOptions::default(),
            btrbk_script(0, ">>> /t/a.1\n", &row),
            &[5000, 1000],
        );
        assert_eq!((result.bytes_sent, taken), (Some(0), 2));
    }

    #[test]
    fn a_failed_btrbk_step_leaves_its_count_unknown_and_the_history_says_null_not_zero() {
        // The snapshot step fails (exit 10); the send, which does not depend
        // on it, runs and counts one.
        let f = "/proc/self/root /proc/self/home";
        let runner = Scripted::from_owned(vec![
            (
                btrbk_at(
                    "/nonexistent/btrbk.conf",
                    &format!("--format=raw --preserve-snapshots snapshot {f}"),
                ),
                10,
                String::new(),
            ),
            (
                btrbk_at("/nonexistent/btrbk.conf", &format!("resume {f}")),
                0,
                ">>> /t/a.1\n".into(),
            ),
            (
                btrbk_at(
                    "/nonexistent/btrbk.conf",
                    &format!("--format=raw list latest {f}"),
                ),
                0,
                raw_row("/s/a.1", "/t/a.1"),
            ),
        ]);
        let nvme_mounted = |p: &Path| p == Path::new("/.btrfs-nvme");
        let host = StepEnv {
            is_mountpoint: &nvme_mounted,
            ..env(&runner)
        };
        let result =
            run_backup_with(&live_config(), &live_options(), &TestProgress::new(), &host).unwrap();
        assert!(!result.success);
        assert_eq!(
            (result.snapshots_created, result.snapshots_sent),
            (None, Some(1))
        );
        let row = recorded(&result);
        assert_eq!((row.snapshots_created, row.snapshots_sent), (None, Some(1)));
        let summary = backup_summary(&result, false);
        assert!(
            summary.contains("snapshots created: unknown, 1 sent"),
            "{summary}"
        );
    }

    #[test]
    fn a_run_that_counted_zero_records_zero_not_unknown() {
        // The counter-case: a measured zero is a count, and stays one.
        let f = "/proc/self/root /proc/self/home";
        let runner = Scripted::from_owned(vec![
            (
                btrbk_at(
                    "/nonexistent/btrbk.conf",
                    &format!("--format=raw --preserve-snapshots snapshot {f}"),
                ),
                0,
                tx_log(&[], &[], true),
            ),
            (
                btrbk_at("/nonexistent/btrbk.conf", &format!("resume {f}")),
                0,
                String::new(),
            ),
            (
                btrbk_at(
                    "/nonexistent/btrbk.conf",
                    &format!("--format=raw list latest {f}"),
                ),
                0,
                String::new(),
            ),
        ]);
        let nvme_mounted = |p: &Path| p == Path::new("/.btrfs-nvme");
        let host = StepEnv {
            is_mountpoint: &nvme_mounted,
            ..env(&runner)
        };
        let result =
            run_backup_with(&live_config(), &live_options(), &TestProgress::new(), &host).unwrap();
        assert!(result.success, "{:?}", result.errors);
        assert_eq!(
            (result.snapshots_created, result.snapshots_sent),
            (Some(0), Some(0))
        );
        let row = recorded(&result);
        assert_eq!(
            (row.snapshots_created, row.snapshots_sent),
            (Some(0), Some(0))
        );
        assert_eq!(
            backup_summary(&result, false),
            "Backup (incremental): nothing to do — all snapshots up to date"
        );
    }

    #[test]
    fn a_live_run_refuses_a_source_volume_that_is_not_mounted_and_runs_nothing() {
        let runner = Scripted::from_owned(vec![]);
        let nothing_mounted = |_: &Path| false;
        let host = StepEnv {
            is_mountpoint: &nothing_mounted,
            ..env(&runner)
        };
        let err = run_backup_with(&live_config(), &live_options(), &TestProgress::new(), &host)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Source volume not mounted: /.btrfs-nvme (source 'nvme-root') — refusing to run \
             btrbk on a bare directory"
        );
        assert!(
            runner.calls().is_empty(),
            "neither btrbk nor a mount: {:?}",
            runner.calls()
        );
    }

    #[test]
    fn only_the_volumes_of_the_sources_selected_have_to_be_mounted() {
        let runner = Scripted::from_owned(vec![]);
        // `other-src` is selected, its volume is not mounted.
        let options = BackupOptions {
            sources: Some(labels(&["other-src"])),
            ..live_options()
        };
        let nvme_mounted = |p: &Path| p == Path::new("/.btrfs-nvme");
        let host = StepEnv {
            is_mountpoint: &nvme_mounted,
            ..env(&runner)
        };
        let err = run_backup_with(&live_config(), &options, &TestProgress::new(), &host)
            .unwrap_err()
            .to_string();
        assert!(err.contains("/.btrfs-other (source 'other-src')"), "{err}");
        assert!(!err.contains("/.btrfs-nvme"), "{err}");
    }

    #[test]
    fn unmounted_volumes_are_listed_once_each_for_the_selected_sources_only() {
        let mut config = make_test_config();
        let mut twin = config.sources[0].clone();
        twin.label = "nvme-twin".into();
        config.sources.push(twin);
        let mounted = |_: &Path| false;
        // Two sources share /.btrfs-nvme: one entry, the first source's name.
        assert_eq!(
            unmounted_source_volumes(&config, &labels(&["nvme-root", "nvme-twin"]), &mounted),
            ["/.btrfs-nvme (source 'nvme-root')"]
        );
        // Only the sources named are looked at.
        assert_eq!(
            unmounted_source_volumes(&config, &labels(&["other-src"]), &mounted),
            ["/.btrfs-other (source 'other-src')"]
        );
        assert!(unmounted_source_volumes(&config, &[], &mounted).is_empty());
        // One that is mounted is not listed.
        assert_eq!(
            unmounted_source_volumes(&config, &labels(&["nvme-root", "other-src"]), &|p| {
                p == Path::new("/.btrfs-nvme")
            }),
            ["/.btrfs-other (source 'other-src')"]
        );
    }

    #[test]
    fn the_host_environment_asks_the_real_mount_table() {
        // `/proc` is a mount point wherever the tests run; a fresh directory is not.
        assert!((StepEnv::HOST.is_mountpoint)(Path::new("/proc")));
        let dir = tempfile::tempdir().unwrap();
        assert!(!(StepEnv::HOST.is_mountpoint)(dir.path()));
    }

    // -- the selection a run starts from ----------------------------------------

    /// bd DAS-Backup-Manager-9ry: `manual_only` is gone; a run naming no
    /// source backs up every one, as the nightly run always did.
    #[test]
    fn a_run_with_no_sources_named_backs_up_every_source() {
        let config = make_test_config();
        let options = BackupOptions::default();
        assert_eq!(
            effective_sources(&config, &options).unwrap(),
            ["nvme-root", "other-src"]
        );
    }

    #[test]
    fn the_sources_named_are_the_sources_backed_up() {
        let config = make_test_config();
        let options = BackupOptions {
            sources: Some(labels(&["other-src", "nvme-root"])),
            ..Default::default()
        };
        assert_eq!(
            effective_sources(&config, &options).unwrap(),
            ["other-src", "nvme-root"]
        );
    }

    #[test]
    fn a_run_with_no_targets_named_writes_to_those_mounted() {
        let mut config = make_test_config();
        let mut absent = config.targets[0].clone();
        absent.label = "absent".into();
        absent.mount = "/nonexistent/das/absent".into();
        config.targets.push(absent);
        assert_eq!(
            effective_targets(&config, &BackupOptions::default()).unwrap(),
            ["primary-22tb"],
            "/proc is mounted, the other mount point does not exist"
        );
    }

    #[test]
    fn targets_named_are_trusted_without_a_mount_check_and_an_unknown_label_is_refused() {
        let mut config = make_test_config();
        let mut absent = config.targets[0].clone();
        absent.label = "absent".into();
        absent.mount = "/nonexistent/das/absent".into();
        config.targets.push(absent);
        let options = BackupOptions {
            targets: Some(labels(&["absent"])),
            ..Default::default()
        };
        // Named, so a ticked target is passed on whether or not it is
        // mounted: the verification before btrbk is what refuses it.
        assert_eq!(effective_targets(&config, &options).unwrap(), ["absent"]);
        // An unknown label beside it is refused, not dropped (review M2):
        // the run would otherwise go on to the known one without a word.
        let options = BackupOptions {
            targets: Some(labels(&["absent", "no-such-target"])),
            ..Default::default()
        };
        let why = effective_targets(&config, &options).unwrap_err();
        assert!(why.contains("target 'no-such-target'"), "{why}");
        assert!(
            why.contains("absent") && why.contains("primary-22tb"),
            "{why}"
        );
    }

    #[test]
    fn an_unknown_label_in_a_partial_list_is_found_in_either_list() {
        let config = make_test_config();
        let known = BackupOptions {
            sources: Some(labels(&["nvme-root"])),
            targets: Some(labels(&["primary-22tb"])),
            ..Default::default()
        };
        assert_eq!(unknown_label(&config, &known), None);
        assert_eq!(unknown_label(&config, &BackupOptions::default()), None);
        let bad_target = BackupOptions {
            sources: Some(labels(&["nvme-root"])),
            targets: Some(labels(&["primary-22tb", "bogus"])),
            ..Default::default()
        };
        let why = unknown_label(&config, &bad_target).unwrap();
        assert!(
            why.starts_with("The target 'bogus' is not in the configuration"),
            "{why}"
        );
        let bad_source = BackupOptions {
            sources: Some(labels(&["nvme-root", "bogus"])),
            targets: Some(labels(&["primary-22tb"])),
            ..Default::default()
        };
        let why = unknown_label(&config, &bad_source).unwrap();
        assert!(
            why.starts_with("The source 'bogus' is not in the configuration"),
            "{why}"
        );
        assert!(effective_sources(&config, &bad_source).is_err());
    }

    // -- an empty selection is a refusal, never "all" (bd DAS-Backup-Manager-7tx) --

    #[test]
    fn targets_named_that_match_nothing_are_refused_not_widened_to_those_mounted() {
        let config = make_test_config();
        let options = BackupOptions {
            targets: Some(labels(&["stale-label"])),
            ..Default::default()
        };
        let why = effective_targets(&config, &options).unwrap_err();
        assert!(
            why.contains("stale-label") && why.contains("primary-22tb"),
            "{why}"
        );
    }

    #[test]
    fn every_target_unticked_is_a_refusal_not_every_mounted_target() {
        let config = make_test_config();
        let options = BackupOptions {
            targets: Some(Vec::new()),
            ..Default::default()
        };
        let why = effective_targets(&config, &options).unwrap_err();
        assert!(why.contains("No target selected"), "{why}");
        // The control: left unspecified, the same config selects what is mounted.
        assert_eq!(
            effective_targets(&config, &BackupOptions::default()).unwrap(),
            ["primary-22tb"]
        );
    }

    #[test]
    fn every_source_unticked_is_a_refusal_not_every_source() {
        let config = make_test_config();
        let options = BackupOptions {
            sources: Some(Vec::new()),
            ..Default::default()
        };
        let why = effective_sources(&config, &options).unwrap_err();
        assert!(why.contains("No source selected"), "{why}");
        assert_eq!(
            effective_sources(&config, &BackupOptions::default()).unwrap(),
            ["nvme-root", "other-src"]
        );
    }

    #[test]
    fn the_empty_selection_check_names_the_list_that_is_empty_and_passes_the_rest() {
        let empty_sources = BackupOptions {
            sources: Some(Vec::new()),
            targets: Some(labels(&["primary-22tb"])),
            ..Default::default()
        };
        assert!(
            empty_selection(&empty_sources)
                .unwrap()
                .starts_with("No source selected")
        );
        let empty_targets = BackupOptions {
            sources: Some(labels(&["nvme-root"])),
            targets: Some(Vec::new()),
            ..Default::default()
        };
        assert!(
            empty_selection(&empty_targets)
                .unwrap()
                .starts_with("No target selected")
        );
        let both = BackupOptions {
            sources: Some(labels(&["nvme-root"])),
            targets: Some(labels(&["primary-22tb"])),
            ..Default::default()
        };
        assert_eq!(empty_selection(&both), None);
        assert_eq!(empty_selection(&BackupOptions::default()), None);
    }

    #[test]
    fn the_d_bus_lists_are_checked_one_by_one() {
        assert!(refuse_empty_sources(&[]).unwrap().contains("No source"));
        assert!(refuse_empty_targets(&[]).unwrap().contains("No target"));
        assert_eq!(refuse_empty_sources(&labels(&["nvme-root"])), None);
        assert_eq!(refuse_empty_targets(&labels(&["primary-22tb"])), None);
    }

    #[test]
    fn a_live_run_with_every_target_unticked_is_refused_and_btrbk_is_never_run() {
        let config = live_config();
        let runner = Scripted::from_owned(vec![]);
        let options = BackupOptions {
            targets: Some(Vec::new()),
            ..live_options()
        };
        let err = run_backup_with(&config, &options, &TestProgress::new(), &env(&runner))
            .unwrap_err()
            .to_string();
        assert!(err.contains("No target selected"), "{err}");
        assert!(
            runner.calls().is_empty(),
            "nothing may run: {:?}",
            runner.calls()
        );
    }

    #[test]
    fn a_live_run_with_every_source_unticked_is_refused_and_btrbk_is_never_run() {
        let config = live_config();
        let runner = Scripted::from_owned(vec![]);
        let options = BackupOptions {
            sources: Some(Vec::new()),
            ..live_options()
        };
        let err = run_backup_with(&config, &options, &TestProgress::new(), &env(&runner))
            .unwrap_err()
            .to_string();
        assert!(err.contains("No source selected"), "{err}");
        assert!(
            runner.calls().is_empty(),
            "nothing may run: {:?}",
            runner.calls()
        );
    }

    /// bd DAS-Backup-Manager-7tx (review I1): a run naming no source that
    /// resolved to nothing used to be an empty list,
    /// which `btrbk_filters` read as "every declared pair". With no source
    /// configured, it is refused and btrbk never runs.
    #[test]
    fn a_run_naming_no_source_with_none_configured_is_refused_and_btrbk_never_runs() {
        let mut config = live_config();
        config.sources.clear();
        let none_named = BackupOptions {
            sources: None,
            ..live_options()
        };
        // The control: with the sources there, the same run selects them.
        assert!(effective_sources(&live_config(), &none_named).is_ok());
        let why = effective_sources(&config, &none_named).unwrap_err();
        assert!(why.contains("No source to back up"), "{why}");

        let runner = Scripted::from_owned(vec![]);
        let err = run_backup_with(&config, &none_named, &TestProgress::new(), &env(&runner))
            .unwrap_err()
            .to_string();
        assert!(err.contains("No source to back up"), "{err}");
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());
    }

    /// The same defect one level down: whoever hands a step a list that was
    /// given and is empty gets a refusal from the step itself, so "everything"
    /// is only ever `None`.
    #[test]
    fn a_step_given_an_empty_source_list_refuses_where_none_means_every_source() {
        let config = steps_config();
        let primary = labels(&["primary-22tb"]);
        let progress = TestProgress::new();
        let none: &[String] = &[];
        for (name, err) in [
            (
                "snapshot",
                create_snapshots_with(&config, Some(none), None, &progress, &Unspawnable)
                    .unwrap_err()
                    .to_string(),
            ),
            (
                "send",
                send_snapshots_with(
                    &config,
                    Some(none),
                    &primary,
                    false,
                    &progress,
                    &env(&Unspawnable),
                )
                .unwrap_err()
                .to_string(),
            ),
            (
                "full",
                run_full_pipeline_with(
                    &config,
                    Some(none),
                    &primary,
                    &progress,
                    &env(&Unspawnable),
                )
                .unwrap_err()
                .to_string(),
            ),
        ] {
            assert!(err.contains("No source selected"), "{name}: {err}");
        }
        // The control: "not specified" is every source, and gets as far as btrbk.
        let runner = Scripted::from_owned(vec![]);
        assert!(create_snapshots_with(&config, None, None, &progress, &runner).is_err());
        assert!(!runner.calls().is_empty(), "None must reach btrbk");
    }

    /// A minimal btrbk.conf declaring one subvolume and its snapshot_name.
    fn write_btrbk_conf(subvol: &str, snapshot_name: &str) -> tempfile::NamedTempFile {
        use std::io::Write;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            f,
            "volume /.btrfs-nvme\n  subvolume  {subvol}\n    snapshot_name  {snapshot_name}\n"
        )
        .unwrap();
        f
    }

    const SHARED_LISTING: &str = include_str!("../../tests/fixtures/boot-subvol-listing.txt");

    #[test]
    fn the_snapshot_match_rule_is_the_one_the_script_uses() {
        let cases: [(&[&str], &str, Option<&str>); 10] = [
            (&["nvme"], "root-", Some("nvme/root-.20261005T0100_1")),
            (&["/nvme/"], "root-", Some("nvme/root-.20261005T0100_1")),
            (&["nvme"], "home", Some("nvme/home.20261005T0100")),
            (&["nvme", "ssd"], "home", Some("ssd/home.20261007T0100")),
            (&["nvme", "ssd"], "var", Some("nvme/var.20261009T0100")),
            (&["nvme"], "a.b", Some("nvme/a.b.20261003T0100")),
            (&["nvme"], "log", None),
            // Trailing space, tab and CR on the listing line (bd azvo).
            (&["nvme"], "sp-", Some("nvme/sp-.20261001T0100")),
            (&["nvme"], "tb-", Some("nvme/tb-.20261001T0100")),
            (&["nvme"], "cr-", Some("nvme/cr-.20261001T0100")),
        ];
        for (subdirs, name, want) in cases {
            let subdirs: Vec<String> = subdirs.iter().map(|s| s.to_string()).collect();
            assert_eq!(
                latest_matching_snapshot(SHARED_LISTING, &subdirs, name),
                want,
                "{subdirs:?} {name}"
            );
        }
    }

    #[test]
    fn a_btrbk_timestamp_is_digits_t_digits_and_an_optional_numeric_collision() {
        for good in ["20261005T0100", "20261005T0100_1", "20261005T0100_12"] {
            assert!(is_btrbk_timestamp(good), "{good}");
        }
        for bad in [
            "",
            "20261005T010",
            "20261005X0100",
            "2026100aT0100",
            "20261005T01a0",
            "20261005T0100_",
            "20261005T0100_x",
            "20261005T0100_1x",
            "20261005T0100_1_2",
        ] {
            assert!(!is_btrbk_timestamp(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_boot_step_reports_archived_and_failed_only_when_it_ran_and_did() {
        let mut ran = BootOutcome::default();
        assert!(!BootStep::NotSelected.archived() && !BootStep::NotSelected.failed());
        assert!(!BootStep::DisabledInConfig.archived() && !BootStep::DisabledInConfig.failed());
        assert!(!BootStep::Ran(ran.clone()).archived() && !BootStep::Ran(ran.clone()).failed());
        ran.updated = 1;
        assert!(BootStep::Ran(ran.clone()).archived() && !BootStep::Ran(ran.clone()).failed());
        ran.failures.push("x".into());
        assert!(BootStep::Ran(ran).failed());
    }

    #[test]
    fn a_listing_that_cannot_be_read_is_an_error_not_an_empty_listing() {
        let failed =
            Scripted::from_owned(vec![("btrfs subvolume list /m".into(), 1, String::new())])
                .with_stderr("btrfs subvolume list /m", "ERROR: can't access '/m'\n");
        let why = subvolume_listing(&failed, "/m").unwrap_err();
        assert!(why.contains("can't access"), "{why}");
        let ok = Scripted::from_owned(vec![(
            "btrfs subvolume list /m".into(),
            0,
            "ID 1 path x\n".into(),
        )]);
        assert_eq!(subvolume_listing(&ok, "/m").unwrap(), "ID 1 path x\n");
    }

    #[test]
    fn boot_plan_line_formats_valid_items_and_refuses_each_unparsable_field() {
        let item = |s: &str, n: Option<&str>, d: &[&str]| BootPlanItem {
            subvol: s.into(),
            snapshot_name: n.map(Into::into),
            subdirs: d.iter().map(|x| x.to_string()).collect(),
        };
        assert_eq!(
            boot_plan_line(&item("@", Some("root-"), &["nvme", "ssd"])).unwrap(),
            "@\troot-\tnvme,ssd"
        );
        assert_eq!(boot_plan_line(&item("@", None, &[])).unwrap(), "@\t-\t-");
        for (bad, field) in [
            (item("", Some("r"), &[]), "subvolume name"),
            (item("a/b", Some("r"), &[]), "subvolume name"),
            (item("a b", Some("r"), &[]), "subvolume name"),
            (item("@", Some(""), &[]), "snapshot_name"),
            (item("@", Some("-"), &[]), "snapshot_name"),
            (item("@", Some("a b"), &[]), "snapshot_name"),
            (item("@", Some("r"), &[""]), "target subdirectory"),
            (item("@", Some("r"), &["-"]), "target subdirectory"),
            (item("@", Some("r"), &["a,b"]), "target subdirectory"),
            (item("@", Some("r"), &["a b"]), "target subdirectory"),
        ] {
            let why = boot_plan_line(&bad).unwrap_err();
            assert!(why.contains(field), "{why}");
            assert!(why.contains(&format!("{:?}", bad.subvol)), "{why}");
        }
    }

    #[test]
    fn the_boot_plan_names_come_from_btrbk_conf_and_an_unreadable_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, _conf) = archive_fixture(dir.path());
        config.boot.subvolumes = vec!["@".into(), "@home".into()];
        let plan = boot_plan(&config).unwrap();
        assert_eq!(
            plan[0],
            BootPlanItem {
                subvol: "@".into(),
                snapshot_name: Some("root-".into()),
                subdirs: vec!["nvme".into()]
            }
        );
        assert_eq!(plan[1].subvol, "@home");
        assert_eq!(
            plan[1].snapshot_name, None,
            "absent from btrbk.conf: never guessed"
        );
        config.general.btrbk_conf = "/nonexistent-c4x/btrbk.conf".into();
        assert!(
            boot_plan(&config)
                .unwrap_err()
                .contains("/nonexistent-c4x/btrbk.conf")
        );
    }

    #[test]
    fn the_boot_plan_names_include_those_in_the_state_conf() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, conf) = archive_fixture(dir.path());
        // Own directory, so no state conf lands in the shared temp dir.
        let own = dir.path().join("btrbk.conf");
        std::fs::copy(conf.path(), &own).unwrap();
        config.general.btrbk_conf = own.to_string_lossy().into_owned();
        std::fs::write(
            own.with_file_name("btrbk-state.conf"),
            "volume /v\n  subvolume @home\n    snapshot_name das-state\n",
        )
        .unwrap();
        config.boot.subvolumes = vec!["@home".into()];
        let plan = boot_plan(&config).unwrap();
        assert_eq!(plan[0].snapshot_name.as_deref(), Some("das-state"));
    }

    // --- bd DAS-Backup-Manager-5ig ---------------------------------------
    // The finder must resolve the name btrbk ACTUALLY writes. Production
    // btrbk.conf carries `snapshot_name root-` for a bare `@` (disambiguated
    // against `root-root`), so on-disk paths are `nvme/root-.<TS>`. The old
    // hardcoded prefix was `nvme/root.`, which never matched, and the caller
    // deleted the live subvolume before discovering that.
    #[test]
    fn finder_matches_the_real_disambiguated_snapshot_name() {
        let listing = "ID 256 gen 1 top level 5 path nvme/root-.20260827T2015\n\
                       ID 257 gen 1 top level 5 path nvme/home.20260827T2015\n";
        let subdirs = vec!["nvme".to_string()];
        assert_eq!(
            latest_matching_snapshot(listing, &subdirs, "root-"),
            Some("nvme/root-.20260827T2015"),
            "must find the hyphenated series btrbk really writes"
        );
        // Counter-test: the name the old code derived algorithmically finds
        // nothing at all against the same listing.
        assert_eq!(
            latest_matching_snapshot(listing, &subdirs, "root"),
            None,
            "the pre-5ig hardcoded name must be shown NOT to match"
        );
    }

    #[test]
    fn finder_picks_the_newest_of_several() {
        let listing = "path nvme/root-.20260101T0100\npath nvme/root-.20260827T2015\n\
                       path nvme/root-.20260501T0300\n";
        assert_eq!(
            latest_matching_snapshot(listing, &["nvme".to_string()], "root-"),
            Some("nvme/root-.20260827T2015")
        );
    }

    #[test]
    fn finder_is_scoped_to_the_declared_subdir() {
        let listing = "path ssd/root-.20260827T2015\n";
        assert_eq!(
            latest_matching_snapshot(listing, &["nvme".to_string()], "root-"),
            None,
            "a snapshot under another source's subdir must not be adopted"
        );
    }

    #[test]
    fn archive_boot_refuses_to_act_without_a_readable_btrbk_conf() {
        let target_dir = tempfile::tempdir().unwrap();
        let mut config = make_test_config();
        config.general.btrbk_conf = "/nonexistent/btrbk.conf".into();
        config.targets[0].mount = target_dir.path().to_string_lossy().to_string();

        let progress = TestProgress::new();
        let runner = Scripted::from_owned(vec![]);
        let result = archive_boot_with(&config, None, true, &progress, &env(&runner));
        assert!(
            matches!(&result, BootStep::Ran(o) if o.status() == "FAIL" && o.updated == 0),
            "nothing may be archived when names cannot be resolved: {result:?}"
        );
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());
        let logs = progress.logs.lock().unwrap();
        assert!(
            logs.iter().any(|(_, m)| m
                .contains("no boot subvolume is touched rather than a snapshot name guessed")),
            "must say why it declined, got: {logs:?}"
        );
    }

    #[test]
    fn archive_boot_leaves_the_subvolume_alone_when_no_snapshot_exists() {
        // The regression that motivated 5ig: with no matching snapshot on the
        // target, the OLD code had already deleted the live subvolume by the
        // time it found out. Nothing may be deleted now.
        let target_dir = tempfile::tempdir().unwrap();
        let live = target_dir.path().join("@");
        std::fs::create_dir(&live).unwrap();

        let conf = write_btrbk_conf("@", "root-");
        let mut config = make_test_config();
        config.general.btrbk_conf = conf.path().to_string_lossy().to_string();
        config.targets[0].mount = target_dir.path().to_string_lossy().to_string();

        let progress = TestProgress::new();
        let runner = Scripted::from_owned(vec![(
            format!("btrfs subvolume list {}", target_dir.path().display()),
            0,
            String::new(),
        )]);
        let step = archive_boot_with(&config, None, true, &progress, &env(&runner));
        assert!(
            matches!(&step, BootStep::Ran(o) if o.status() == "WARN" && o.updated == 0),
            "{step:?}"
        );
        assert!(
            live.exists(),
            "live subvolume must survive a failed snapshot lookup"
        );
    }

    #[test]
    fn test_archive_boot_skips_mirror_targets() {
        // Two targets: a primary (fair game for archive/replace) and a mirror
        // (independent OS — must be skipped entirely by archive_boot). Both
        // mount paths are real tempdirs so `Path::exists()` checks behave
        // like a real (if empty) target; neither has an "@"/"@home" subvolume
        // on disk, so no actual btrfs mutation is attempted against either —
        // this test only asserts *target selection*, not btrfs plumbing.
        let primary_dir = tempfile::tempdir().unwrap();
        let mirror_dir = tempfile::tempdir().unwrap();

        let mut config = make_test_config();
        // archive_boot resolves snapshot names from the live btrbk.conf and
        // refuses to act at all if it cannot read it, so the fixture needs one.
        let conf = write_btrbk_conf("@", "root-");
        config.general.btrbk_conf = conf.path().to_string_lossy().to_string();
        // The source must declare @ and a target subdir, or archive_boot
        // correctly declines before it ever reaches the target loop.
        config.boot.subvolumes = vec!["@".to_string()];
        config.sources[0].subvolumes = vec![SubvolConfig {
            name: "@".into(),
            snapshot_name: None,
            ..Default::default()
        }];
        config.sources[0].target_subdirs = vec!["nvme".into()];
        config.targets[0].mount = primary_dir.path().to_string_lossy().to_string();
        config.targets[0].label = "primary-22tb".into();
        config.targets.push(Target {
            label: "system-recovery-A-2tb".into(),
            serial: "MIRRORSERIAL".into(),
            serials: vec!["MIRRORSERIAL".into()],
            mount_uuid: None,
            mount: mirror_dir.path().to_string_lossy().to_string(),
            role: TargetRole::Mirror,
            retention: Retention {
                weekly: 4,
                monthly: 2,
                daily: 7,
                yearly: 0,
            },
            display_name: "Recovery A (independent OS)".into(),
            esp_partuuid: None,
        });

        let progress = TestProgress::new();
        let result = archive_boot_with(
            &config,
            None,
            true,
            &progress,
            &env(&Scripted::from_owned(vec![])),
        );
        assert!(
            matches!(&result, BootStep::Ran(o) if o.skipped == 1),
            "the mirror is skipped, once: {result:?}"
        );

        let logs = progress.logs.lock().unwrap();

        // The mirror target must be explicitly skipped, with wording mirroring
        // scripts/backup-run.sh's update_boot_subvolumes().
        let mirror_mount = mirror_dir.path().to_string_lossy().to_string();
        assert!(
            logs.iter().any(|(_, msg)| msg.contains(&mirror_mount)
                && msg.contains("Skipping mirror target (independent OS)")),
            "expected a 'Skipping mirror target (independent OS)' log mentioning {mirror_mount}, got: {logs:?}"
        );

        // No archive/create/delete/snapshot log line may ever reference the
        // mirror's mount path — the skip must happen before any btrfs
        // subvolume operation is attempted against it.
        assert!(
            !logs.iter().any(|(_, msg)| {
                (msg.contains("Archived") || msg.contains("Created") || msg.contains("delete"))
                    && msg.contains(&mirror_mount)
            }),
            "no archive/create/delete operation may reference the mirror mount, got: {logs:?}"
        );
    }

    /// A primary and a mirror target on the given mount paths, with a
    /// readable btrbk.conf (kept alive by the returned handle).
    fn primary_and_mirror(primary: &str, mirror: &str) -> (Config, tempfile::NamedTempFile) {
        let mut config = make_test_config();
        let conf = write_btrbk_conf("@", "root-");
        config.general.btrbk_conf = conf.path().to_string_lossy().to_string();
        config.boot.subvolumes = vec!["@".to_string()];
        config.sources[0].subvolumes = vec![SubvolConfig {
            name: "@".into(),
            snapshot_name: None,
            ..Default::default()
        }];
        config.sources[0].target_subdirs = vec!["nvme".into()];
        config.targets[0].mount = primary.to_string();
        config.targets[0].label = "primary-22tb".into();
        config.targets.push(Target {
            label: "system-recovery-A-2tb".into(),
            serial: "MIRRORSERIAL".into(),
            serials: vec!["MIRRORSERIAL".into()],
            mount_uuid: None,
            mount: mirror.to_string(),
            role: TargetRole::Mirror,
            retention: Retention {
                weekly: 4,
                monthly: 2,
                daily: 7,
                yearly: 0,
            },
            display_name: "Recovery A (independent OS)".into(),
            esp_partuuid: None,
        });
        (config, conf)
    }

    #[test]
    fn a_mount_point_that_cannot_be_statted_fails_the_whole_step() {
        // bd 4za8: `exists()` read a failed stat as "not mounted", so the step
        // reported OK with nothing done. The mount path lies under a regular
        // file (ENOTDIR), which root cannot bypass, unlike a mode-000 directory.
        let primary_dir = tempfile::tempdir().unwrap();
        let file = primary_dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        let unreadable = file.join("mnt");
        assert!(
            Path::new(&unreadable).try_exists().is_err(),
            "fixture: the stat must fail"
        );
        let (config, _conf) = primary_and_mirror(
            &primary_dir.path().to_string_lossy(),
            &unreadable.to_string_lossy(),
        );
        let progress = TestProgress::new();
        let runner = Scripted::from_owned(vec![]);
        let step = archive_boot_with(&config, None, true, &progress, &env(&runner));
        assert!(
            matches!(&step, BootStep::Ran(o) if o.status() == "FAIL"
                && o.failures.iter().any(|f| f.contains("cannot tell whether")
                    && f.contains(&*unreadable.to_string_lossy()))),
            "{step:?}"
        );
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());
        assert!(step.failed());
    }

    #[test]
    fn an_unmounted_mirror_is_not_counted_as_skipped_and_a_mounted_one_is() {
        let primary_dir = tempfile::tempdir().unwrap();
        let mirror_dir = tempfile::tempdir().unwrap();
        let absent = mirror_dir.path().join("absent");

        let (config, _conf) = primary_and_mirror(
            &primary_dir.path().to_string_lossy(),
            &absent.to_string_lossy(),
        );
        let step = archive_boot_with(
            &config,
            None,
            true,
            &TestProgress::new(),
            &env(&Scripted::from_owned(vec![])),
        );
        assert!(
            matches!(&step, BootStep::Ran(o) if o.skipped == 0),
            "an unmounted mirror is not a skip: {step:?}"
        );

        let (config, _conf) = primary_and_mirror(
            &primary_dir.path().to_string_lossy(),
            &mirror_dir.path().to_string_lossy(),
        );
        let step = archive_boot_with(
            &config,
            None,
            true,
            &TestProgress::new(),
            &env(&Scripted::from_owned(vec![])),
        );
        assert!(
            matches!(&step, BootStep::Ran(o) if o.skipped == 1),
            "a mounted mirror is skipped, once: {step:?}"
        );
    }

    #[test]
    fn boot_archive_exits_3_when_the_step_or_the_release_failed() {
        let ok = BootStep::Ran(BootOutcome::default());
        let mut failed_outcome = BootOutcome::default();
        failed_outcome.fail(&TestProgress::new(), "x".into());
        let failed = BootStep::Ran(failed_outcome);
        assert_eq!(ok.exit_code(true), None);
        assert_eq!(
            failed.exit_code(true),
            Some(3),
            "step failed, mounts released"
        );
        assert_eq!(ok.exit_code(false), Some(3), "step fine, unmount failed");
        assert_eq!(failed.exit_code(false), Some(3), "both");
        assert_eq!(BootStep::DisabledInConfig.exit_code(true), None);
    }

    /// bd azvo note 4: targets that will not mount once the locks are held is
    /// the target's state, 3 — the same code `backup run` gives `Aborted` — and
    /// not 1, which `CouldNotStart` keeps.
    #[test]
    fn boot_archive_targets_that_will_not_mount_exit_3_as_an_aborted_run_does() {
        assert_eq!(BootStep::mount_failure_exit_code(), 3);
        assert_eq!(
            BootStep::mount_failure_exit_code(),
            BackupJobOutcome::Aborted("x".into()).exit_code()
        );
        assert_ne!(
            BootStep::mount_failure_exit_code(),
            BackupJobOutcome::CouldNotStart("x".into()).exit_code()
        );
    }

    // --- the sync that starts every backup, from the CLI and the GUI alike ---

    /// A config on disk: one source on `/ssd` holding `@srv`, one primary
    /// target, btrbk.conf beside it. Returns the config path.
    fn sync_fixture(dir: &Path) -> std::path::PathBuf {
        let mut config = make_test_config();
        config.sources.truncate(1);
        config.sources[0].volume = "/ssd".into();
        config.sources[0].device = "UUID=abc".into();
        config.sources[0].subvolumes.truncate(1);
        config.sources[0].subvolumes[0].name = "@srv".into();
        config.general.btrbk_conf = dir.join("btrbk.conf").to_string_lossy().into_owned();
        let path = dir.join("config.toml");
        config.save(&path).unwrap();
        path
    }

    fn listing(paths: &[&str]) -> crate::fsutil::testing::Scripted {
        let list: String = paths
            .iter()
            .map(|p| format!("ID 1 gen 1 top level 5 path {p}\n"))
            .collect();
        crate::fsutil::testing::Scripted::from_owned(vec![
            (
                "findmnt -n -o UUID,FSROOT --target /ssd".into(),
                0,
                "abc /\n".into(),
            ),
            ("btrfs subvolume list -u /ssd".into(), 0, list),
        ])
    }

    #[test]
    fn sync_before_backup_adopts_reloads_and_logs_the_report() {
        let dir = tempfile::tempdir().unwrap();
        let path = sync_fixture(dir.path());
        let progress = TestProgress::new();
        let (config, sync) = sync_before_backup(
            &path,
            &make_test_config(),
            false,
            "2026-10-02",
            &listing(&["@srv", "@new"]),
            &|_| true,
            crate::adopt::CoverageMode::Compare {
                db: &dir.path().join("index.db"),
            },
            &progress,
        );
        assert!(!sync.failed, "{}", sync.report);
        assert!(
            sync.report.starts_with("SUBVOLUME SYNC\n"),
            "{}",
            sync.report
        );
        assert!(sync.report.contains("@new"), "{}", sync.report);
        // The returned config is the one sync wrote, not the one before it.
        assert!(
            config
                .sources
                .iter()
                .flat_map(|s| &s.subvolumes)
                .any(|e| e.name == "@new"),
            "the run must use the config sync wrote"
        );
        let logs = progress.logs.lock().unwrap();
        for line in sync.report.lines() {
            assert!(
                logs.iter()
                    .any(|(level, msg)| *level == LogLevel::Info && msg == line),
                "report line {line:?} missing from the progress log: {logs:?}"
            );
        }
    }

    #[test]
    fn sync_before_backup_marks_a_failed_sync_and_logs_it_as_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = sync_fixture(dir.path());
        let progress = TestProgress::new();
        // The volume is not mounted: nothing may be read, the run must fail.
        let (_, sync) = sync_before_backup(
            &path,
            &make_test_config(),
            false,
            "2026-10-02",
            &listing(&["@srv"]),
            &|_| false,
            crate::adopt::CoverageMode::Compare {
                db: &dir.path().join("index.db"),
            },
            &progress,
        );
        assert!(sync.failed, "{}", sync.report);
        assert!(sync.report.contains("VOLUMES NOT READ"), "{}", sync.report);
        let logs = progress.logs.lock().unwrap();
        assert!(
            logs.iter()
                .any(|(level, msg)| *level == LogLevel::Error && msg.contains("VOLUMES NOT READ")),
            "{logs:?}"
        );
    }

    /// Review M5: `backup snapshot` / `send` sync first, as `run` does, and
    /// work from the config sync wrote — not the one they loaded.
    #[test]
    fn a_manual_step_syncs_first_and_runs_on_the_config_sync_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = sync_fixture(dir.path());
        let progress = TestProgress::new();
        let config = sync_for_manual_step_with(
            &path,
            &make_test_config(),
            "2026-10-02",
            &listing(&["@srv", "@new"]),
            &|_| true,
            &dir.path().join("index.db"),
            &progress,
        )
        .unwrap();
        assert!(
            config
                .sources
                .iter()
                .flat_map(|s| &s.subvolumes)
                .any(|e| e.name == "@new"),
            "the step must use the config sync wrote"
        );
    }

    #[test]
    fn a_manual_step_whose_sync_failed_is_refused_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = sync_fixture(dir.path());
        let progress = TestProgress::new();
        // The volume is not mounted: sync reads nothing and fails.
        let err = sync_for_manual_step_with(
            &path,
            &make_test_config(),
            "2026-10-02",
            &listing(&["@srv"]),
            &|_| false,
            &dir.path().join("index.db"),
            &progress,
        )
        .unwrap_err();
        assert!(err.contains("nothing was run"), "{err}");
        // The reason is in the log, at error level, for the operator.
        let logs = progress.logs.lock().unwrap();
        assert!(
            logs.iter()
                .any(|(level, msg)| *level == LogLevel::Error && msg.contains("VOLUMES NOT READ")),
            "{logs:?}"
        );
    }

    /// The binding to the host's runner, reached without touching the host: a
    /// config path that does not exist fails sync at its first step (loading
    /// the config), before any command or mount test, so the binding must
    /// refuse. Its whole-body mutant (`Ok(Default::default())`) fails here.
    #[test]
    fn the_host_binding_refuses_when_sync_cannot_even_load_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-dir").join("config.toml");
        let progress = TestProgress::new();
        let err = sync_for_manual_step(&missing, &make_test_config(), &progress).unwrap_err();
        assert!(err.contains("nothing was run"), "{err}");
    }

    /// Before: a config that could not be loaded after sync was an `Err`,
    /// and the run stopped before anything was recorded. Now the run goes on
    /// with the config it had, and the sync section is failed and says why.
    #[test]
    fn a_config_that_cannot_be_reloaded_after_sync_fails_the_section_not_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let progress = TestProgress::new();
        let mut before = make_test_config();
        before.general.version = "loaded-before-sync".into();
        let (config, sync) = sync_before_backup(
            &dir.path().join("absent.toml"),
            &before,
            false,
            "2026-10-02",
            &listing(&["@srv"]),
            &|_| true,
            crate::adopt::CoverageMode::Compare {
                db: &dir.path().join("index.db"),
            },
            &progress,
        );
        assert_eq!(config.general.version, "loaded-before-sync");
        assert!(sync.failed);
        assert!(
            sync.report.contains("  CONFIG NOT RELOADED after sync ("),
            "{}",
            sync.report
        );
        assert!(
            sync.report.contains("absent.toml")
                && sync
                    .report
                    .contains("— this run uses the config loaded before sync"),
            "{}",
            sync.report
        );
        // The reason reaches the progress log, as an error.
        let logs = progress.logs.lock().unwrap();
        assert!(
            logs.iter().any(
                |(level, msg)| *level == LogLevel::Error && msg.contains("CONFIG NOT RELOADED")
            ),
            "{logs:?}"
        );
    }

    #[test]
    fn a_reloaded_config_is_the_one_on_disk_not_the_one_from_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = sync_fixture(dir.path());
        let mut before = make_test_config();
        before.general.version = "loaded-before-sync".into();
        let (config, sync) = sync_before_backup(
            &path,
            &before,
            true,
            "2026-10-02",
            &listing(&["@srv"]),
            &|_| true,
            crate::adopt::CoverageMode::Compare {
                db: &dir.path().join("index.db"),
            },
            &TestProgress::new(),
        );
        assert!(!sync.failed, "{}", sync.report);
        assert!(
            !sync.report.contains("CONFIG NOT RELOADED"),
            "{}",
            sync.report
        );
        assert_ne!(config.general.version, "loaded-before-sync");
    }

    // --- a failed sync is a failed run, in the record and in the report ---

    fn failed_sync() -> SyncSection {
        SyncSection {
            report: "SUBVOLUME SYNC\n  VOLUMES NOT READ (nothing adopted or retired there):\n    /ssd: not mounted\n".into(),
            failed: true,
            coverage: None,
        }
    }

    #[test]
    fn a_failed_sync_makes_the_run_fail_and_is_recorded_as_a_failure() {
        let config = make_test_config();
        let options = BackupOptions {
            dry_run: true,
            subvolume_sync: Some(failed_sync()),
            ..Default::default()
        };
        let progress = TestProgress::new();
        let result = run_backup_with(
            &config,
            &options,
            &progress,
            &env(&Scripted::from_owned(vec![])),
        )
        .unwrap();
        assert!(!result.success, "a failed sync must fail the run");
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.contains("Subvolume sync failed")),
            "{:?}",
            result.errors
        );
        assert!(progress.completed.lock().unwrap().is_none());

        let db = Database::open(":memory:").unwrap();
        crate::report::record_backup_run(&db, &result).unwrap();
        let history = crate::report::get_backup_history(&db, 1).unwrap();
        assert!(!history[0].success, "backup_runs.success must be 0");
        assert!(
            history[0]
                .errors
                .iter()
                .any(|e| e.contains("SUBVOLUME SYNC")),
            "{:?}",
            history[0].errors
        );
    }

    /// The run makes the directories btrbk receives into, after verifying the
    /// targets, and a directory it cannot make fails the run (procfs refuses
    /// every mkdir, so nothing is ever written here).
    #[test]
    fn a_target_directory_that_cannot_be_made_fails_the_run() {
        let mut config = make_test_config();
        config.sources[0].target_subdirs = vec!["das-test-cannot-exist".into()];
        let options = BackupOptions {
            dry_run: true,
            ..Default::default()
        };
        let progress = TestProgress::new();
        let result = run_backup_with(
            &config,
            &options,
            &progress,
            &env(&Scripted::from_owned(vec![])),
        )
        .unwrap();
        assert!(!result.success);
        assert!(
            result.errors[0].starts_with("Target directories missing"),
            "{:?}",
            result.errors
        );
        assert!(result.errors[0].contains("das-test-cannot-exist"));
    }

    #[test]
    fn a_clean_sync_leaves_the_run_successful() {
        let config = make_test_config();
        let options = BackupOptions {
            dry_run: true,
            subvolume_sync: Some(SyncSection {
                report: "SUBVOLUME SYNC\n  No new, vanished or returning subvolumes.\n".into(),
                failed: false,
                coverage: None,
            }),
            ..Default::default()
        };
        let result = run_backup_with(
            &config,
            &options,
            &TestProgress::new(),
            &env(&Scripted::from_owned(vec![])),
        )
        .unwrap();
        assert!(result.success, "{:?}", result.errors);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn the_report_is_emailed_only_when_asked_for_and_email_is_enabled() {
        let mut config = make_test_config();
        for (send, enabled, want) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
            (false, false, false),
        ] {
            config.email.enabled = enabled;
            let options = BackupOptions {
                email_report: send,
                ..Default::default()
            };
            assert_eq!(emails_report(&options, &config), want, "{send} {enabled}");
        }
    }

    // --- run_backup_job: one job for the CLI and the GUI ------------------

    /// A scripted host. Every step it is asked to do is appended to `steps`.
    struct FakeHost {
        steps: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        locks: Result<bool, String>,
        sync_failed: bool,
        targets: Result<Vec<String>, String>,
        sources_left: Vec<String>,
        run: Result<(), String>,
        recorded: std::sync::Mutex<Vec<BackupResult>>,
        reported: std::sync::Mutex<Vec<BackupResult>>,
        report_texts: std::sync::Mutex<Vec<String>>,
        record_fails: bool,
        /// What `report` says became of the report.
        report_saved: Result<(), String>,
        report_emailed: bool,
        /// Only the first report is mailed.
        only_first_emailed: bool,
        /// The step during which the GUI's Cancel arrives (bd yq2).
        cancel_during: Option<&'static str>,
        /// The coverage check the fake sync reports (clean by default).
        sync_coverage: Option<crate::coverage::CoverageOutcome>,
        /// The synced config also has a second target, `recovery-a`.
        second_target: bool,
        /// The target labels each `mount_targets` call was asked to mount.
        mounted: std::sync::Mutex<Vec<Vec<String>>>,
        /// The dry_run flag of each mount_targets call (bd su1b.12).
        mount_dry: std::sync::Mutex<Vec<bool>>,
        /// The btrbk filters each `capture_report` call was given.
        captured_filters: std::sync::Mutex<Vec<Vec<String>>>,
        /// What the manual steps do (bd r1tr).
        manual_sync: Result<(), String>,
        snapshot_step: Result<Option<usize>, String>,
        send_step: Result<(usize, u64), String>,
        static_step: Result<(), String>,
        /// What clearing other programs' processes did to mount the targets
        /// (bd su1b.31).
        clear_notes: Vec<mount::ClearNote>,
    }

    /// A clean coverage check, as a recorded backup run with nothing dropped
    /// reports it.
    fn clean_coverage() -> crate::coverage::CoverageOutcome {
        crate::coverage::CoverageOutcome {
            kind: crate::coverage::CoverageKind::Compared,
            pairs: 3,
            compared_with: Some(crate::db::CoverageState {
                first_recorded: "2026-10-01".into(),
                last_recorded: "2026-10-01".into(),
                checks: 1,
            }),
            drops: Vec::new(),
            restored: Vec::new(),
            renamed_targets: Vec::new(),
            gone: 0,
            new_pairs: 0,
            recording: crate::coverage::Recording::Recorded,
            accept_db: None,
        }
    }

    /// [`clean_coverage`] with one pair no longer backed up.
    fn dropped_coverage() -> crate::coverage::CoverageOutcome {
        crate::coverage::CoverageOutcome {
            drops: vec![crate::coverage::DropBlock {
                volume: "/ssd".into(),
                subvolume: "@data".into(),
                targets: vec!["primary-22tb".into()],
                why: "excluded by pattern '@d*' ([subvolumes].exclude); no config entry names it"
                    .into(),
                since: "2026-10-01".into(),
                runs: 1,
            }],
            ..clean_coverage()
        }
    }

    impl Default for FakeHost {
        fn default() -> Self {
            Self {
                steps: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                locks: Ok(true),
                sync_failed: false,
                targets: Ok(Vec::new()),
                sources_left: Vec::new(),
                run: Ok(()),
                recorded: std::sync::Mutex::new(Vec::new()),
                reported: std::sync::Mutex::new(Vec::new()),
                report_texts: std::sync::Mutex::new(Vec::new()),
                record_fails: false,
                report_saved: Ok(()),
                report_emailed: true,
                only_first_emailed: false,
                cancel_during: None,
                sync_coverage: Some(clean_coverage()),
                second_target: false,
                mounted: std::sync::Mutex::new(Vec::new()),
                mount_dry: std::sync::Mutex::new(Vec::new()),
                captured_filters: std::sync::Mutex::new(Vec::new()),
                manual_sync: Ok(()),
                snapshot_step: Ok(Some(3)),
                send_step: Ok((2, 10)),
                static_step: Ok(()),
                clear_notes: Vec::new(),
            }
        }
    }

    impl FakeHost {
        fn step(&self, s: &str) {
            self.steps.lock().unwrap().push(s.to_string());
        }
        fn steps(&self) -> Vec<String> {
            self.steps.lock().unwrap().clone()
        }
        /// Cancel the job if this is the step the Cancel arrives during.
        fn maybe_cancel(&self, step: &str, progress: &dyn ProgressCallback) {
            if self.cancel_during == Some(step)
                && let Some(token) = progress.cancel_token()
            {
                token.cancel();
            }
        }
    }

    /// What a fake mount leaves behind when released; logs its release.
    struct FakeMounts {
        name: &'static str,
        left: Vec<String>,
        steps: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        notes: Vec<mount::ClearNote>,
    }

    impl Release for FakeMounts {
        fn clear_notes(&self) -> Vec<mount::ClearNote> {
            self.notes.clone()
        }
        fn release(&mut self, _: &dyn ProgressCallback) -> Vec<String> {
            self.steps
                .lock()
                .unwrap()
                .push(format!("release {}", self.name));
            std::mem::take(&mut self.left)
        }
    }

    fn copy_result(r: &BackupResult) -> BackupResult {
        BackupResult {
            success: r.success,
            mode: r.mode,
            snapshots_created: r.snapshots_created,
            snapshots_sent: r.snapshots_sent,
            snapshots_cleaned: r.snapshots_cleaned,
            bytes_sent: r.bytes_sent,
            boot: r.boot.clone(),
            recovery_os: r.recovery_os.clone(),
            usb_link: r.usb_link.clone(),
            expiry: r.expiry.clone(),
            static_subvolumes: r.static_subvolumes.clone(),
            indexed: r.indexed,
            report_sent: r.report_sent,
            errors: r.errors.clone(),
            duration_secs: r.duration_secs,
            coverage_message: r.coverage_message.clone(),
        }
    }

    impl BackupJobHost for FakeHost {
        fn acquire_locks(
            &self,
            _: &dyn ProgressCallback,
        ) -> Result<Option<Box<dyn HoldsMaintenance>>, String> {
            self.step("locks");
            self.locks.clone().map(|got| {
                got.then(|| Box::new(MaintenanceHeld::assumed()) as Box<dyn HoldsMaintenance>)
            })
        }
        fn declined_line(&self) -> String {
            "declined by the fake holder".into()
        }
        fn mount_sources(&self, _: &Config, progress: &dyn ProgressCallback) -> Box<dyn Release> {
            self.step("mount sources");
            self.maybe_cancel("mount sources", progress);
            Box::new(FakeMounts {
                name: "sources",
                left: self.sources_left.clone(),
                steps: self.steps.clone(),
                notes: Vec::new(),
            })
        }
        fn sync(
            &self,
            before: &Config,
            dry_run: bool,
            progress: &dyn ProgressCallback,
        ) -> (Config, SyncSection) {
            self.maybe_cancel("sync", progress);
            self.step(&format!(
                "sync dry_run={dry_run} before={}",
                before.general.version
            ));
            let mut config = make_test_config();
            config.general.version = "after-sync".into();
            if self.second_target {
                let mut recovery = config.targets[0].clone();
                recovery.label = "recovery-a".into();
                recovery.mount = "/proc/recovery".into();
                recovery.role = TargetRole::Mirror;
                config.targets.push(recovery);
            }
            (
                config,
                SyncSection {
                    report: "SUBVOLUME SYNC\n".into(),
                    failed: self.sync_failed,
                    coverage: self.sync_coverage.clone(),
                },
            )
        }
        fn mount_targets(
            &self,
            config: &Config,
            dry_run: bool,
            progress: &dyn ProgressCallback,
            _: &MaintenanceHeld,
        ) -> Result<Box<dyn Release>, String> {
            self.mount_dry.lock().unwrap().push(dry_run);
            self.maybe_cancel("mount targets", progress);
            self.step(&format!("mount targets ({})", config.general.version));
            self.mounted
                .lock()
                .unwrap()
                .push(config.targets.iter().map(|t| t.label.clone()).collect());
            self.targets.clone().map(|left| {
                Box::new(FakeMounts {
                    name: "targets",
                    left,
                    steps: self.steps.clone(),
                    notes: self.clear_notes.clone(),
                }) as Box<dyn Release>
            })
        }
        fn run(
            &self,
            config: &Config,
            options: &BackupOptions,
            progress: &dyn ProgressCallback,
        ) -> Result<BackupResult, String> {
            self.maybe_cancel("run", progress);
            self.step(&format!(
                "run ({}, sync failed={:?})",
                config.general.version,
                options.subvolume_sync.as_ref().map(|s| s.failed)
            ));
            self.run.clone()?;
            let mut errors = Vec::new();
            if options.subvolume_sync.as_ref().is_some_and(|s| s.failed) {
                errors.push("Subvolume sync failed".to_string());
            }
            Ok(BackupResult {
                success: errors.is_empty(),
                mode: BackupMode::Incremental,
                snapshots_created: Some(2),
                snapshots_sent: Some(2),
                snapshots_cleaned: 0,
                bytes_sent: Some(10),
                boot: BootStep::NotSelected,
                recovery_os: RecoveryOsStep::NotSelected,
                usb_link: UsbLinkStep::NotChecked,
                expiry: ExpiryStep::NotRun,
                static_subvolumes: StaticStep::NotRun,
                indexed: true,
                report_sent: false,
                errors,
                duration_secs: 1,
                coverage_message: String::new(),
            })
        }
        fn capture_report(&self, _: &Config, filters: &[String]) -> crate::report::ReportData {
            self.captured_filters.lock().unwrap().push(filters.to_vec());
            self.step("capture report");
            crate::report::ReportData {
                raid_rows: Vec::new(),
                clear_rows: Vec::new(),
                capacity_and_smart: "\nDISK CAPACITY\n  primary-loop  1 GiB\n".into(),
                latest_snapshots: "\nLATEST SNAPSHOTS\n  root-.20261002\n".into(),
            }
        }
        fn report(
            &self,
            _: &Config,
            options: &BackupOptions,
            result: &BackupResult,
            data: &crate::report::ReportData,
            _: &dyn ProgressCallback,
        ) -> ReportDelivery {
            self.step("report");
            let first = self.reported.lock().unwrap().is_empty();
            self.reported.lock().unwrap().push(copy_result(result));
            self.report_texts
                .lock()
                .unwrap()
                .push(crate::report::format_report_from(
                    result,
                    options.subvolume_sync.as_ref(),
                    data,
                ));
            ReportDelivery {
                saved: self.report_saved.clone(),
                emailed: self.report_emailed && (first || !self.only_first_emailed),
            }
        }
        fn record(&self, _: &Config, result: &BackupResult) -> Result<(), String> {
            self.step("record");
            self.recorded.lock().unwrap().push(copy_result(result));
            if self.record_fails {
                Err("disk full".into())
            } else {
                Ok(())
            }
        }
        fn sync_manual(&self, before: &Config, _: &dyn ProgressCallback) -> Result<Config, String> {
            self.step(&format!("sync manual before={}", before.general.version));
            self.manual_sync.clone()?;
            let mut config = make_test_config();
            config.general.version = "after-sync".into();
            if self.second_target {
                let mut recovery = config.targets[0].clone();
                recovery.label = "recovery-a".into();
                recovery.mount = "/proc/recovery".into();
                recovery.role = TargetRole::Mirror;
                config.targets.push(recovery);
            }
            Ok(config)
        }
        fn snapshot(
            &self,
            config: &Config,
            sources: Option<&[String]>,
            _: &dyn ProgressCallback,
        ) -> Result<Option<usize>, String> {
            self.step(&format!(
                "snapshot ({}, {sources:?})",
                config.general.version
            ));
            self.snapshot_step.clone()
        }
        fn send(
            &self,
            config: &Config,
            targets: &[String],
            _: &dyn ProgressCallback,
        ) -> Result<(usize, u64), String> {
            self.step(&format!("send ({}, {targets:?})", config.general.version));
            self.send_step.clone()
        }
        fn static_send(
            &self,
            config: &Config,
            dry_run: bool,
            _: &dyn ProgressCallback,
        ) -> Result<(), String> {
            self.step(&format!(
                "static ({}, dry {dry_run})",
                config.general.version
            ));
            self.static_step.clone()
        }
    }

    fn job(host: &FakeHost, dry_run: bool) -> (BackupJobOutcome, TestProgress) {
        let progress = TestProgress::new();
        let options = BackupOptions {
            dry_run,
            ..Default::default()
        };
        let outcome = run_backup_job(host, make_test_config(), options, &progress);
        (outcome, progress)
    }

    #[test]
    fn only_the_ticked_targets_are_mounted() {
        // An unticked target gets no btrbk write, so it gets no mount either:
        // no spin-up, no USB traffic, no mount on a drive the operator left
        // out (bd DAS-Backup-Manager-u8kk). Targets not specified: all of them.
        for (targets, mounted) in [
            (Some(vec!["primary-22tb".to_string()]), vec!["primary-22tb"]),
            (None, vec!["primary-22tb", "recovery-a"]),
        ] {
            let host = FakeHost {
                second_target: true,
                ..Default::default()
            };
            let options = BackupOptions {
                targets: targets.clone(),
                ..Default::default()
            };
            let outcome = run_backup_job(&host, make_test_config(), options, &TestProgress::new());
            assert!(outcome.success(), "{targets:?}: {outcome:?}");
            assert_eq!(*host.mounted.lock().unwrap(), vec![mounted], "{targets:?}");
        }
    }

    #[test]
    fn the_report_listing_reads_only_the_selected_targets() {
        // A run to a subset of targets must not have its LATEST SNAPSHOTS read
        // the unselected, unmounted ones (bd s5jv.6): the listing is given the
        // run's own btrbk filters. Selection is everything: no filter.
        let primary_dir = |f: &String| !f.contains("/proc/recovery");
        let host = FakeHost {
            second_target: true,
            ..Default::default()
        };
        let options = BackupOptions {
            targets: Some(vec!["primary-22tb".to_string()]),
            ..Default::default()
        };
        let outcome = run_backup_job(&host, make_test_config(), options, &TestProgress::new());
        assert!(outcome.success(), "{outcome:?}");
        let seen = host.captured_filters.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(!seen[0].is_empty(), "a subset is named: {seen:?}");
        assert!(
            seen[0].iter().all(primary_dir),
            "the recovery target is not read: {seen:?}"
        );

        let host = FakeHost {
            second_target: true,
            ..Default::default()
        };
        let outcome = run_backup_job(
            &host,
            make_test_config(),
            BackupOptions::default(),
            &TestProgress::new(),
        );
        assert!(outcome.success(), "{outcome:?}");
        assert_eq!(
            *host.captured_filters.lock().unwrap(),
            [Vec::<String>::new()]
        );
    }

    // --- Cancel stops the work at the next safe boundary (bd yq2) -----------

    fn cancellable_job(host: &FakeHost) -> (BackupJobOutcome, TestProgress) {
        let progress = TestProgress::cancellable();
        let outcome = run_backup_job(
            host,
            make_test_config(),
            BackupOptions::default(),
            &progress,
        );
        (outcome, progress)
    }

    #[test]
    fn a_cancel_between_stages_stops_before_the_next_and_still_cleans_up() {
        // Cancel arrives while each stage runs: that stage finishes, the next
        // never starts, what was mounted is given back and the run is
        // recorded as cancelled, every count unknown.
        for (during, done_steps, said) in [
            (
                "mount sources",
                vec!["locks", "mount sources", "release sources", "record"],
                "cancelled after mounting the sources; not done: subvolume sync, \
                 target mount, btrbk, report",
            ),
            (
                "sync",
                vec![
                    "locks",
                    "mount sources",
                    "sync dry_run=false before=0.6.0",
                    "release sources",
                    "record",
                ],
                "cancelled after the subvolume sync; not done: target mount, btrbk, report",
            ),
            (
                "mount targets",
                vec![
                    "locks",
                    "mount sources",
                    "sync dry_run=false before=0.6.0",
                    "mount targets (after-sync)",
                    "release targets",
                    "release sources",
                    "record",
                ],
                "cancelled after mounting the targets; not done: btrbk, report",
            ),
        ] {
            let host = FakeHost {
                cancel_during: Some(during),
                ..Default::default()
            };
            let (outcome, progress) = cancellable_job(&host);
            assert_eq!(host.steps(), done_steps, "cancelled during {during}");
            match &outcome {
                BackupJobOutcome::Aborted(why) => assert_eq!(why, said, "{during}"),
                other => panic!("{during}: a cancelled job is cut short, got {other:?}"),
            }
            assert!(!outcome.success());
            assert!(crate::progress::cut_short(&progress), "{during}");
            let recorded = host.recorded.lock().unwrap();
            assert_eq!(recorded.len(), 1, "{during}: one truthful row");
            let row = &recorded[0];
            assert!(!row.success);
            assert_eq!(
                (row.snapshots_created, row.snapshots_sent),
                (None, None),
                "{during}: unfinished counts are unknown, never 0"
            );
            assert_eq!(row.errors, vec![said.to_string()], "{during}");
        }
    }

    #[test]
    fn a_cancel_during_the_last_stage_reports_the_real_outcome() {
        // btrbk runs to its end, and nothing selected comes after it: the
        // cancel stopped nothing, so the job is what it was.
        let host = FakeHost {
            cancel_during: Some("run"),
            ..Default::default()
        };
        let (outcome, progress) = cancellable_job(&host);
        assert!(outcome.success(), "{outcome:?}");
        assert!(!crate::progress::cut_short(&progress));
        assert!(progress.cancel.as_ref().unwrap().is_requested());
        assert!(host.steps().contains(&"record".to_string()));
        assert!(host.recorded.lock().unwrap()[0].success);
    }

    #[test]
    fn a_job_that_cannot_be_cancelled_runs_every_stage() {
        // The CLI's job carries no token: nothing about it changes.
        let host = FakeHost {
            cancel_during: Some("mount sources"),
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert!(outcome.success());
        assert_eq!(host.steps().len(), 10, "{:?}", host.steps());
    }

    /// A runner that receives the GUI's Cancel while btrbk's snapshot step
    /// runs, then answers as `inner` does.
    struct CancelDuringSnapshot<'a> {
        inner: &'a dyn CommandRunner,
        token: &'a crate::progress::CancelToken,
    }

    impl CancelDuringSnapshot<'_> {
        fn see(&self, cmd: &Command) {
            if cmd.get_args().any(|a| a == "snapshot") {
                self.token.cancel();
            }
        }
    }

    impl CommandRunner for CancelDuringSnapshot<'_> {
        fn output(&self, cmd: &mut Command) -> std::io::Result<std::process::Output> {
            self.see(cmd);
            self.inner.output(cmd)
        }
        fn stream(
            &self,
            cmd: &mut Command,
            on_line: &mut dyn FnMut(&str),
        ) -> std::io::Result<std::process::Output> {
            self.see(cmd);
            self.inner.stream(cmd, on_line)
        }
    }

    #[test]
    fn a_cancel_during_the_snapshot_step_lets_it_finish_and_sends_nothing() {
        let f = primary_filters();
        let snap = btrbk(&format!("--format=raw --preserve-snapshots snapshot {f}"));
        let resume = btrbk(&format!("resume {f}"));
        let scripted = Scripted::from_owned(vec![
            (snap.clone(), 0, tx_log(&["/s/a.1"], &[], true)),
            (resume.clone(), 0, String::new()),
            listing_of(raw_row("/s/a.1", "/t1/a.1")),
        ]);
        let progress = TestProgress::cancellable();
        let runner = CancelDuringSnapshot {
            inner: &scripted,
            token: progress.cancel.as_ref().unwrap(),
        };
        let options = BackupOptions {
            boot_archive: true,
            index_after: true,
            ..Default::default()
        };
        let done = run_pipeline(
            &steps_config(),
            &options,
            BackupMode::Incremental,
            &labels(&["nvme-root", "nvme-vm", "hdd"]),
            &labels(&["primary-22tb"]),
            &progress,
            &env(&runner),
        );
        let calls: Vec<_> = scripted
            .calls()
            .into_iter()
            .filter(|c| !c.contains(" list "))
            .collect();
        assert_eq!(calls, vec![snap], "the send never started");
        assert_eq!(done.created, Some(1), "the snapshot step finished");
        assert_eq!(done.sent, None, "not sent is unknown, never 0");
        assert_eq!(
            done.errors,
            vec!["cancelled after the snapshot step; not done: send, boot subvolumes, index"]
        );
        assert!(crate::progress::cut_short(&progress));
    }

    #[test]
    fn a_cancel_after_btrbk_skips_the_boot_step_and_the_index() {
        let runner = Scripted::from_owned(vec![]);
        let progress = TestProgress::cancellable();
        progress.cancel.as_ref().unwrap().cancel();
        let indexed = std::cell::Cell::new(false);
        let index = |_: &Config, _: &dyn ProgressCallback| {
            indexed.set(true);
            true
        };
        let env = StepEnv {
            index: &index,
            ..env(&runner)
        };
        let options = BackupOptions {
            steps: BtrbkSteps::SendOnly,
            boot_archive: true,
            index_after: true,
            ..live_options()
        };
        let result = run_backup_with(&live_config(), &options, &progress, &env).unwrap();
        assert_eq!(result.boot, BootStep::Cancelled);
        assert_eq!(result.boot.row(), "N/A  (cancelled — not run)");
        assert!(!indexed.get(), "the index never started");
        assert!(!result.success);
        assert!(
            result
                .errors
                .contains(&"cancelled after btrbk; not done: boot subvolumes, index".to_string()),
            "{:?}",
            result.errors
        );
    }

    #[test]
    fn a_cancel_after_btrbk_skips_the_index_when_no_boot_step_is_selected() {
        let runner = Scripted::from_owned(vec![]);
        let progress = TestProgress::cancellable();
        progress.cancel.as_ref().unwrap().cancel();
        let indexed = std::cell::Cell::new(false);
        let index = |_: &Config, _: &dyn ProgressCallback| {
            indexed.set(true);
            true
        };
        let env = StepEnv {
            index: &index,
            ..env(&runner)
        };
        let options = BackupOptions {
            steps: BtrbkSteps::SendOnly,
            index_after: true,
            ..live_options()
        };
        let result = run_backup_with(&live_config(), &options, &progress, &env).unwrap();
        assert!(!indexed.get(), "the index never started");
        assert_eq!(result.boot, BootStep::NotSelected);
        assert!(
            result
                .errors
                .contains(&"cancelled after btrbk; not done: index".to_string()),
            "{:?}",
            result.errors
        );
    }

    #[test]
    fn a_cancel_during_the_boot_step_lets_it_finish_and_skips_the_index() {
        let runner = Scripted::from_owned(vec![]);
        let progress = TestProgress::cancellable();
        let token = progress.cancel.as_ref().unwrap();
        // The run verifies its targets before btrbk and the send verifies
        // again; the boot step's own verification is the third — the Cancel
        // arrives then, while the boot step runs.
        let verified = std::cell::Cell::new(0);
        let verify = |_: &[Target], _: &[String], _: &dyn ProgressCallback| {
            verified.set(verified.get() + 1);
            if verified.get() == 3 {
                token.cancel();
            }
            Ok(())
        };
        let indexed = std::cell::Cell::new(false);
        let index = |_: &Config, _: &dyn ProgressCallback| {
            indexed.set(true);
            true
        };
        let env = StepEnv {
            index: &index,
            ..env_for(&runner, &verify)
        };
        let mut config = live_config();
        config.boot.enabled = true;
        let options = BackupOptions {
            steps: BtrbkSteps::SendOnly,
            boot_archive: true,
            index_after: true,
            ..live_options()
        };
        let result = run_backup_with(&config, &options, &progress, &env).unwrap();
        assert!(matches!(result.boot, BootStep::Ran(_)), "{:?}", result.boot);
        assert!(!indexed.get(), "the index never started");
        assert!(
            result
                .errors
                .contains(&"cancelled after the boot subvolume step; not done: index".to_string()),
            "{:?}",
            result.errors
        );
    }

    #[test]
    fn a_cancel_while_waiting_for_the_maintenance_lock_stops_at_once_holding_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let host = SystemBackupHost {
            config_path: dir.path().join("config.toml"),
            singleton_lock: dir.path().join("backup.lock"),
            maintenance_lock: dir.path().join("maintenance.lock"),
            claim: ClaimSite {
                path: dir.path().join("claim.lock"),
                answer_within: std::time::Duration::from_secs(180),
            },
            job: "btrdasd-helper BackupRun job".into(),
            mailer: std::sync::Arc::new(crate::report::RecordingMailer::accepting()),
        };
        let scrub = scrub::FileLock::try_acquire(&host.maintenance_lock)
            .unwrap()
            .expect("the fixture holds the maintenance lock");
        let progress = std::sync::Arc::new(TestProgress::cancellable());
        let (tx, rx) = std::sync::mpsc::channel();
        let (job_progress, singleton, maintenance) = (
            progress.clone(),
            host.singleton_lock.clone(),
            host.maintenance_lock.clone(),
        );
        let waiter = std::thread::spawn(move || {
            let host = SystemBackupHost {
                singleton_lock: singleton,
                maintenance_lock: maintenance,
                ..host
            };
            let outcome = run_backup_job(
                &host,
                make_test_config(),
                BackupOptions::default(),
                &*job_progress,
            );
            tx.send(outcome).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(600))
                .is_err(),
            "still waiting while the lock is held"
        );
        // While it waits it holds the singleton, as a backup should.
        assert!(
            scrub::FileLock::try_acquire(dir.path().join("backup.lock"))
                .unwrap()
                .is_none()
        );
        let asked = std::time::Instant::now();
        progress.cancel.as_ref().unwrap().cancel();
        let outcome = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("a cancel stops the wait promptly");
        assert!(asked.elapsed() < std::time::Duration::from_secs(1));
        waiter.join().unwrap();
        match outcome {
            BackupJobOutcome::CouldNotStart(why) => assert_eq!(why, CANCELLED_WAITING),
            other => panic!("expected CouldNotStart, got {other:?}"),
        }
        assert!(crate::progress::cut_short(&*progress));
        // It holds no lock: the singleton is free, and the maintenance lock
        // is free the moment the scrub lets go.
        assert!(
            scrub::FileLock::try_acquire(dir.path().join("backup.lock"))
                .unwrap()
                .is_some()
        );
        drop(scrub);
        assert!(
            scrub::FileLock::try_acquire(dir.path().join("maintenance.lock"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_clean_job_runs_every_step_in_order_and_records_success() {
        let host = FakeHost::default();
        let (outcome, progress) = job(&host, false);
        assert!(outcome.success(), "{outcome:?}");
        assert_eq!(
            host.steps(),
            vec![
                "locks",
                "mount sources",
                "sync dry_run=false before=0.6.0",
                "mount targets (after-sync)",
                "run (after-sync, sync failed=Some(false))",
                "capture report",
                "release targets",
                "release sources",
                "report",
                "record",
            ]
        );
        let BackupJobOutcome::Ran(result) = outcome else {
            panic!()
        };
        assert!(result.report_sent, "what report() returned");
        assert!(host.recorded.lock().unwrap()[0].success);
        assert!(
            progress.completed.lock().unwrap().is_none(),
            "the caller ends the job"
        );
    }

    #[test]
    fn a_target_left_mounted_fails_the_job_its_record_and_its_report() {
        let host = FakeHost {
            targets: Ok(vec!["/mnt/backup-22tb".into()]),
            ..Default::default()
        };
        let (outcome, progress) = job(&host, false);
        assert!(!outcome.success());
        let (ok, line) = outcome.finish_line(false);
        assert!(!ok);
        assert!(line.contains("still mounted: /mnt/backup-22tb"), "{line}");
        for (what, results) in [("record", &host.recorded), ("report", &host.reported)] {
            let results = results.lock().unwrap();
            assert!(!results[0].success, "{what}");
            assert!(
                results[0]
                    .errors
                    .contains(&"still mounted: /mnt/backup-22tb".to_string()),
                "{what}: {:?}",
                results[0].errors
            );
        }
        // The report comes after the unmount, so it can say so.
        let steps = host.steps();
        let pos = |s: &str| steps.iter().position(|x| x == s).unwrap();
        assert!(pos("release targets") < pos("report"), "{steps:?}");
        assert!(
            progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(l, m)| *l == LogLevel::Error && m == "still mounted: /mnt/backup-22tb")
        );
    }

    /// The report is built after the unmount from what was captured BEFORE
    /// it: a cleanly unmounted run's report carries the capacity rows and
    /// the latest snapshots, and a still-mounted failure reaches the same
    /// report (bd DAS-Backup-Manager-h4t review).
    #[test]
    fn the_report_carries_what_was_captured_while_mounted_and_the_unmount_result() {
        let host = FakeHost::default();
        let _ = job(&host, false);
        let steps = host.steps();
        let pos = |s: &str| steps.iter().position(|x| x == s).unwrap();
        assert!(pos("capture report") < pos("release targets"), "{steps:?}");
        assert!(pos("release sources") < pos("report"), "{steps:?}");
        let text = host.report_texts.lock().unwrap()[0].clone();
        assert!(
            text.contains("DISK CAPACITY\n  primary-loop  1 GiB"),
            "{text}"
        );
        assert!(
            text.contains("LATEST SNAPSHOTS\n  root-.20261002"),
            "{text}"
        );
        assert!(text.contains("ALL OPERATIONS SUCCESSFUL"), "{text}");

        let left = FakeHost {
            targets: Ok(vec!["/mnt/backup-22tb".into()]),
            ..Default::default()
        };
        let _ = job(&left, false);
        let text = left.report_texts.lock().unwrap()[0].clone();
        assert!(text.contains("FAILURES DETECTED"), "{text}");
        assert!(
            text.contains("  FAILED  still mounted: /mnt/backup-22tb"),
            "{text}"
        );
        assert!(
            text.contains("DISK CAPACITY\n  primary-loop  1 GiB"),
            "{text}"
        );
    }

    #[test]
    fn nothing_is_captured_for_a_dry_run_or_a_run_that_could_not_start() {
        let host = FakeHost::default();
        let _ = job(&host, true);
        assert!(!host.steps().contains(&"capture report".to_string()));
        let failed = FakeHost {
            run: Err("Refusing to run btrbk".into()),
            ..Default::default()
        };
        let _ = job(&failed, false);
        assert!(!failed.steps().contains(&"capture report".to_string()));
    }

    #[test]
    fn a_source_left_mounted_fails_the_job_too() {
        let host = FakeHost {
            sources_left: vec!["/.btrfs-nvme".into()],
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        let BackupJobOutcome::Ran(result) = outcome else {
            panic!("{outcome:?}")
        };
        assert!(!result.success);
        assert_eq!(
            result.errors,
            vec!["still mounted: /.btrfs-nvme".to_string()]
        );
    }

    #[test]
    fn a_dry_run_left_mounted_fails_but_records_and_reports_nothing() {
        // The incident: a dry run from the GUI left the 22 TB target mounted
        // and reported success.
        let host = FakeHost {
            targets: Ok(vec!["/mnt/backup-22tb".into()]),
            ..Default::default()
        };
        let (outcome, _) = job(&host, true);
        let (ok, line) = outcome.finish_line(true);
        assert!(!ok);
        assert!(line.starts_with("DRY RUN (incremental) FAILED"), "{line}");
        assert!(line.contains("still mounted: /mnt/backup-22tb"), "{line}");
        assert!(host.recorded.lock().unwrap().is_empty());
        assert!(host.reported.lock().unwrap().is_empty());
        assert!(
            host.steps()
                .contains(&"sync dry_run=true before=0.6.0".to_string())
        );
    }

    #[test]
    fn a_failed_sync_runs_the_backup_and_fails_it() {
        let host = FakeHost {
            sync_failed: true,
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert!(!outcome.success());
        assert!(
            host.steps()
                .contains(&"run (after-sync, sync failed=Some(true))".to_string())
        );
        assert!(!host.recorded.lock().unwrap()[0].success);
    }

    fn stopped_note(label: &str) -> mount::ClearNote {
        mount::ClearNote {
            label: label.into(),
            outcome: mount::ClearOutcome::Stopped,
            detail: "stopped what held it: SIGTERM to pid 300 (dolphin; user bosco, unit \
                     app-dolphin.scope)"
                .into(),
        }
    }

    /// The processes a clearing stopped reach the report, as the script's
    /// `CLEAR_NOTES` row does: the target's row is WARN naming each, and the
    /// run reads COMPLETED WITH WARNINGS, never ALL OPERATIONS SUCCESSFUL
    /// (bd su1b.31).
    #[test]
    fn processes_a_clearing_stopped_are_named_in_the_report_as_a_warn_row() {
        let host = FakeHost {
            clear_notes: vec![stopped_note("primary-22tb")],
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert!(outcome.success(), "a stop is a warning, not a failure");
        let texts = host.report_texts.lock().unwrap();
        let text = &texts[0];
        assert!(
            text.contains(
                "  Target primary-22tb   WARN  (before the mount: stopped what held it: \
                 SIGTERM to pid 300 (dolphin; user bosco, unit app-dolphin.scope))"
            ),
            "{text}"
        );
        assert!(text.contains("COMPLETED WITH WARNINGS"), "{text}");
    }

    /// A target skipped because a writer holds it is a FAIL row naming the
    /// writer, and fails the run (the script's FAIL row, exit 3).
    #[test]
    fn a_target_skipped_for_a_writer_is_a_fail_row_naming_it_and_fails_the_run() {
        let host = FakeHost {
            clear_notes: vec![mount::ClearNote {
                label: "primary-22tb".into(),
                outcome: mount::ClearOutcome::Refused,
                detail: "it is held open for writing by pid 301 (rsync: fd 4 /run/media/u/das/big \
                         (write))"
                    .into(),
            }],
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert!(!outcome.success());
        let texts = host.report_texts.lock().unwrap();
        let text = &texts[0];
        assert!(
            text.contains("  Target primary-22tb   FAIL  (not used this run: it is held open for writing by pid 301 (rsync"),
            "{text}"
        );
        assert!(text.contains("FAILURES DETECTED"), "{text}");
        assert!(!host.recorded.lock().unwrap()[0].success);
    }

    #[test]
    fn another_backup_running_declines_before_touching_anything() {
        let host = FakeHost {
            locks: Ok(false),
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert!(matches!(outcome, BackupJobOutcome::Declined(_)));
        assert_eq!(host.steps(), vec!["locks"]);
        assert_eq!(
            outcome.finish_line(false),
            (false, "declined by the fake holder".to_string())
        );
    }

    #[test]
    fn a_job_with_nothing_selected_is_refused_before_any_lock_mount_or_record() {
        for (sources, targets, says) in [
            (None, Some(Vec::new()), "No target selected"),
            (Some(Vec::new()), None, "No source selected"),
            (Some(Vec::new()), Some(Vec::new()), "No source selected"),
        ] {
            let host = FakeHost::default();
            let options = BackupOptions {
                sources,
                targets,
                ..Default::default()
            };
            let outcome = run_backup_job(&host, make_test_config(), options, &TestProgress::new());
            let (ok, line) = outcome.finish_line(false);
            assert!(!ok, "{outcome:?}");
            assert!(line.contains(says), "{line}");
            assert_eq!(outcome.exit_code(), 1, "it never began: {outcome:?}");
            assert!(
                host.steps().is_empty(),
                "the host was touched: {:?}",
                host.steps()
            );
        }
    }

    /// Review M3: a label list the configuration does not know is refused
    /// before the first lock, sync or mount, as an empty one is: it never
    /// began, so exit 1 and nothing recorded (the script's rule for a run that
    /// "could not start"), not an abort with a failed history row.
    #[test]
    fn a_job_naming_a_label_the_configuration_lacks_is_refused_before_any_lock_mount_or_record() {
        for (sources, targets, says) in [
            (
                None,
                Some(labels(&["primary-22tb", "bogus"])),
                "target 'bogus'",
            ),
            (
                Some(labels(&["nvme-root", "bogus"])),
                None,
                "source 'bogus'",
            ),
            (None, Some(labels(&["bogus"])), "target 'bogus'"),
        ] {
            let host = FakeHost::default();
            let options = BackupOptions {
                sources,
                targets,
                ..Default::default()
            };
            let outcome = run_backup_job(&host, make_test_config(), options, &TestProgress::new());
            let (ok, line) = outcome.finish_line(false);
            assert!(!ok, "{outcome:?}");
            assert!(line.contains(says), "{line}");
            assert_eq!(outcome.exit_code(), 1, "it never began: {outcome:?}");
            assert!(
                host.steps().is_empty(),
                "the host was touched: {:?}",
                host.steps()
            );
        }
    }

    #[test]
    fn a_job_with_a_selection_made_proceeds_exactly_as_one_without() {
        let host = FakeHost::default();
        let options = BackupOptions {
            sources: Some(labels(&["nvme-root"])),
            targets: Some(labels(&["primary-22tb"])),
            ..Default::default()
        };
        let outcome = run_backup_job(&host, make_test_config(), options, &TestProgress::new());
        assert!(outcome.success(), "{outcome:?}");
        assert!(host.steps().contains(&"locks".to_string()));
        assert!(host.steps().contains(&"record".to_string()));
    }

    // -- the exit rule of `backup run`: 0 / 3 / 1 (bd DAS-Backup-Manager-vzsu) --

    #[test]
    fn the_exit_status_follows_the_doctors_rule_for_every_way_a_job_ends() {
        let ran = |success| BackupJobOutcome::Ran(result_with(success, 1, 1, 0));
        // 0: ran clean, or another backup was running and this one declined.
        assert_eq!(ran(true).exit_code(), 0);
        assert_eq!(BackupJobOutcome::Declined(String::new()).exit_code(), 0);
        // 3: began and something failed, or aborted on a target's or a source's state.
        assert_eq!(ran(false).exit_code(), 3);
        assert_eq!(BackupJobOutcome::Aborted("x".into()).exit_code(), 3);
        // 1: could not start.
        assert_eq!(BackupJobOutcome::CouldNotStart("x".into()).exit_code(), 1);
    }

    #[test]
    fn an_absent_ticked_target_that_stops_the_run_exits_3_not_1() {
        // The refusal run_backup gives for a ticked target that is not what it
        // must be ("Refusing to run btrbk ...") used to exit 1 here.
        let host = FakeHost {
            run: Err("Refusing to run btrbk on a bare directory".into()),
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert_eq!(outcome.exit_code(), 3, "{outcome:?}");
        assert!(host.steps().contains(&"locks".to_string()));
    }

    #[test]
    fn an_abort_is_recorded_as_a_failed_run_with_unknown_counts() {
        let host = FakeHost {
            run: Err("Refusing to run btrbk".into()),
            ..Default::default()
        };
        let options = BackupOptions {
            mode: Some(BackupMode::Full),
            ..Default::default()
        };
        let outcome = run_backup_job(&host, make_test_config(), options, &TestProgress::new());
        assert_eq!(outcome.exit_code(), 3);
        let recorded = host.recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        let row = &recorded[0];
        assert!(!row.success);
        assert_eq!(row.mode, BackupMode::Full);
        assert_eq!((row.snapshots_created, row.snapshots_sent), (None, None));
        assert_eq!(row.errors, ["Backup failed: Refusing to run btrbk"]);
    }

    #[test]
    fn an_aborted_dry_run_records_nothing() {
        let host = FakeHost {
            run: Err("Refusing to run btrbk".into()),
            ..Default::default()
        };
        let (outcome, _) = job(&host, true);
        assert_eq!(outcome.exit_code(), 3);
        assert!(host.recorded.lock().unwrap().is_empty());
        assert!(!host.steps().contains(&"record".to_string()));
    }

    #[test]
    fn an_abort_whose_row_cannot_be_written_says_so_and_still_exits_3() {
        let host = FakeHost {
            run: Err("Refusing to run btrbk".into()),
            record_fails: true,
            ..Default::default()
        };
        let (outcome, progress) = job(&host, false);
        assert_eq!(outcome.exit_code(), 3);
        let (ok, line) = outcome.finish_line(false);
        assert!(!ok);
        assert_eq!(
            line,
            "Backup failed: Refusing to run btrbk; history not recorded: disk full"
        );
        assert!(
            progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(l, m)| *l == LogLevel::Error && m == "history not recorded: disk full")
        );
    }

    #[test]
    fn a_job_that_could_not_start_records_nothing_and_exits_1() {
        let host = FakeHost {
            locks: Err("permission denied".into()),
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert_eq!(outcome.exit_code(), 1);
        assert_eq!(host.steps(), vec!["locks"]);
        assert!(host.recorded.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_run_that_did_begin_exits_3_and_a_clean_one_0() {
        let host = FakeHost::default();
        let (clean, _) = job(&host, false);
        assert_eq!(clean.exit_code(), 0, "{clean:?}");
        let host = FakeHost {
            sync_failed: true,
            ..Default::default()
        };
        let (failed, _) = job(&host, false);
        assert_eq!(failed.exit_code(), 3, "{failed:?}");
    }

    // -- a report that exists nowhere fails the run, and the row says why --

    #[test]
    fn a_report_that_is_neither_saved_nor_mailed_fails_the_run_before_it_is_recorded() {
        let host = FakeHost {
            report_saved: Err(
                "Failed to save report to /x/last-report.txt: Not a directory".into(),
            ),
            report_emailed: false,
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert!(!outcome.success(), "{outcome:?}");
        assert_eq!(outcome.exit_code(), 3);
        let recorded = host.recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert!(!recorded[0].success, "the row is written after the report");
        assert_eq!(
            recorded[0].errors,
            ["report: Failed to save report to /x/last-report.txt: Not a directory"]
        );
        let steps = host.steps();
        let at = |s: &str| steps.iter().position(|x| x == s).unwrap();
        assert!(at("report") < at("record"), "{steps:?}");
    }

    #[test]
    fn a_report_that_exists_somewhere_does_not_fail_the_run() {
        // Mailed but not saved: the report exists.
        let host = FakeHost {
            report_saved: Err("disk full".into()),
            report_emailed: true,
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert!(outcome.success(), "{outcome:?}");
        // Saved but not mailed: the report exists, the email is non-fatal.
        let host = FakeHost {
            report_saved: Ok(()),
            report_emailed: false,
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert!(outcome.success(), "{outcome:?}");
        let BackupJobOutcome::Ran(result) = &outcome else {
            panic!("{outcome:?}")
        };
        assert!(!result.report_sent);
    }

    #[test]
    fn a_report_is_lost_only_when_it_was_neither_written_nor_mailed() {
        let lost = |saved: Result<(), String>, emailed| {
            ReportDelivery { saved, emailed }.lost().map(str::to_string)
        };
        assert_eq!(lost(Err("e".into()), false), Some("e".to_string()));
        assert_eq!(lost(Err("e".into()), true), None);
        assert_eq!(lost(Ok(()), false), None);
        assert_eq!(lost(Ok(()), true), None);
    }

    #[test]
    fn a_lock_error_does_not_run() {
        let host = FakeHost {
            locks: Err("permission denied".into()),
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        let BackupJobOutcome::CouldNotStart(why) = &outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(why, "Could not acquire backup locks: permission denied");
        assert_eq!(outcome.exit_code(), 1);
        assert!(!host.steps().contains(&"record".to_string()));
        assert_eq!(host.steps(), vec!["locks"]);
    }

    #[test]
    fn no_target_mounted_is_not_run_and_the_sources_are_released() {
        let host = FakeHost {
            targets: Err("No DAS drives found".into()),
            sources_left: vec!["/.btrfs-nvme".into()],
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        let BackupJobOutcome::Aborted(why) = &outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(
            why,
            "Mount failed: No DAS drives found; still mounted: /.btrfs-nvme"
        );
        assert_eq!(outcome.finish_line(false), (false, why.clone()));
        assert_eq!(outcome.exit_code(), 3);
        assert!(host.steps().contains(&"release sources".to_string()));
        // Began, and stopped on a target's state: recorded as a failed run.
        let recorded = host.recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert!(!recorded[0].success);
        assert_eq!(recorded[0].errors, std::slice::from_ref(why));
    }

    #[test]
    fn a_backup_that_cannot_start_is_not_run_and_releases_everything() {
        let host = FakeHost {
            run: Err("Refusing to run btrbk".into()),
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        let BackupJobOutcome::Aborted(why) = &outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(why, "Backup failed: Refusing to run btrbk");
        assert_eq!(outcome.exit_code(), 3);
        let steps = host.steps();
        assert!(steps.contains(&"release targets".to_string()), "{steps:?}");
        assert!(steps.contains(&"release sources".to_string()), "{steps:?}");
        let recorded = host.recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1, "an abort is a failed row: {steps:?}");
        assert!(!recorded[0].success);
    }

    #[test]
    fn a_record_that_fails_fails_the_run_and_says_so() {
        let host = FakeHost {
            record_fails: true,
            ..Default::default()
        };
        let (outcome, progress) = job(&host, false);
        assert!(
            !outcome.success(),
            "a run missing from the history is not a success: {outcome:?}"
        );
        let (ok, line) = outcome.finish_line(false);
        assert!(!ok);
        assert!(line.contains("history not recorded: disk full"), "{line}");
        let BackupJobOutcome::Ran(result) = &outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(result.errors, ["history not recorded: disk full"]);
        assert!(
            progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(l, m)| *l == LogLevel::Error && m == "history not recorded: disk full")
        );
    }

    /// The report was mailed once, before the row failed: a second copy that
    /// could not be mailed does not take that back (bd s5jv.11).
    #[test]
    fn a_first_report_that_was_mailed_counts_when_the_second_is_not() {
        for (emailed, only_first, want) in [(true, true, true), (false, false, false)] {
            let host = FakeHost {
                record_fails: true,
                report_emailed: emailed,
                only_first_emailed: only_first,
                ..Default::default()
            };
            let (outcome, _) = job(&host, false);
            assert_eq!(host.reported.lock().unwrap().len(), 2);
            let BackupJobOutcome::Ran(result) = &outcome else {
                panic!("{outcome:?}")
            };
            assert_eq!(result.report_sent, want);
        }
    }

    // --- run_manual_step: `backup snapshot` / `send` (bd r1tr) --------------

    fn manual(host: &FakeHost, step: ManualStep) -> ManualStepOutcome {
        run_manual_step(host, &make_test_config(), &step, &TestProgress::new())
    }

    fn snapshot_step() -> ManualStep {
        ManualStep::Snapshot {
            sources: Some(vec!["root".into()]),
        }
    }

    fn send_step() -> ManualStep {
        ManualStep::Send {
            targets: vec!["primary-22tb".into()],
        }
    }

    fn static_manual(dry_run: bool) -> ManualStep {
        ManualStep::Static { dry_run }
    }

    #[test]
    fn a_static_step_syncs_mounts_the_primary_targets_only_and_gives_everything_back() {
        let host = FakeHost {
            second_target: true,
            ..Default::default()
        };
        let outcome = manual(&host, static_manual(false));
        assert_eq!(outcome, ManualStepOutcome::Done(ManualStepDone::Static));
        assert_eq!(
            host.steps(),
            [
                "locks",
                "mount sources",
                "sync manual before=0.6.0",
                "mount targets (after-sync)",
                "static (after-sync, dry false)",
                "release targets",
                "release sources",
            ]
        );
        // A target that is not primary is not mounted for it.
        let mounted = host.mounted.lock().unwrap().clone();
        assert!(
            mounted.iter().flatten().all(|l| l == "primary-22tb"),
            "{mounted:?}"
        );
    }

    #[test]
    fn a_dry_run_static_step_does_not_sync_btrbk_conf() {
        let host = FakeHost::default();
        let outcome = manual(&host, static_manual(true));
        assert_eq!(outcome, ManualStepOutcome::Done(ManualStepDone::Static));
        assert!(
            host.steps().iter().all(|s| !s.starts_with("sync manual")),
            "{:?}",
            host.steps()
        );
        assert!(
            host.steps()
                .iter()
                .any(|s| s.starts_with("static (") && s.ends_with("dry true)")),
            "{:?}",
            host.steps()
        );
    }

    #[test]
    fn a_failed_static_pass_fails_the_step_and_still_gives_the_mounts_back() {
        let host = FakeHost {
            static_step: Err("Static subvolumes: boom".into()),
            ..Default::default()
        };
        let ManualStepOutcome::Failed { why, .. } = manual(&host, static_manual(false)) else {
            panic!("a failed static pass must fail the step");
        };
        assert!(why.contains("boom"), "{why}");
        assert!(
            host.steps()
                .ends_with(&["release targets".to_string(), "release sources".to_string()])
        );
    }

    #[test]
    fn a_snapshot_step_syncs_after_the_mount_and_before_the_step() {
        let host = FakeHost::default();
        let outcome = manual(&host, snapshot_step());
        assert_eq!(
            outcome,
            ManualStepOutcome::Done(ManualStepDone::Snapshots(Some(3)))
        );
        assert_eq!(
            host.steps(),
            [
                "locks",
                "mount sources",
                "sync manual before=0.6.0",
                "snapshot (after-sync, Some([\"root\"]))",
                "release sources",
            ]
        );
    }

    #[test]
    fn a_send_step_syncs_before_the_targets_are_mounted_and_before_the_step() {
        let host = FakeHost::default();
        let outcome = manual(&host, send_step());
        assert_eq!(
            outcome,
            ManualStepOutcome::Done(ManualStepDone::Sent {
                snapshots: 2,
                bytes: 10
            })
        );
        assert_eq!(
            host.steps(),
            [
                "locks",
                "mount sources",
                "sync manual before=0.6.0",
                "mount targets (after-sync)",
                "send (after-sync, [\"primary-22tb\"])",
                "release targets",
                "release sources",
            ]
        );
    }

    #[test]
    fn a_send_step_mounts_only_the_targets_it_names() {
        // An unnamed target gets no send, so it gets no mount either (bd
        // DAS-Backup-Manager-s5jv.10, the rule of u8kk). None named: all.
        for (named, mounted) in [
            (vec!["primary-22tb".to_string()], vec!["primary-22tb"]),
            (vec![], vec!["primary-22tb", "recovery-a"]),
        ] {
            let host = FakeHost {
                second_target: true,
                ..Default::default()
            };
            let step = ManualStep::Send {
                targets: named.clone(),
            };
            let outcome = manual(&host, step);
            assert!(
                matches!(outcome, ManualStepOutcome::Done(_)),
                "{named:?}: {outcome:?}"
            );
            assert_eq!(*host.mounted.lock().unwrap(), vec![mounted], "{named:?}");
        }
    }

    #[test]
    fn a_failed_sync_reaches_no_step_and_still_gives_the_sources_back() {
        for step in [snapshot_step(), send_step()] {
            let host = FakeHost {
                manual_sync: Err("sync broke".into()),
                ..Default::default()
            };
            let outcome = manual(&host, step.clone());
            assert_eq!(
                outcome,
                ManualStepOutcome::Failed {
                    done: None,
                    why: "sync broke".into()
                },
                "{step:?}"
            );
            assert_eq!(
                host.steps(),
                [
                    "locks",
                    "mount sources",
                    "sync manual before=0.6.0",
                    "release sources"
                ],
                "{step:?}"
            );
        }
    }

    #[test]
    fn a_failed_sync_and_a_source_left_mounted_are_both_said() {
        let host = FakeHost {
            manual_sync: Err("sync broke".into()),
            sources_left: vec!["/mnt/src".into()],
            ..Default::default()
        };
        let ManualStepOutcome::Failed { done, why } = manual(&host, send_step()) else {
            panic!("a failed sync is a failure")
        };
        assert_eq!(done, None);
        assert_eq!(why, "sync broke; still mounted: /mnt/src");
    }

    #[test]
    fn a_step_error_and_a_source_left_mounted_are_both_said() {
        let host = FakeHost {
            snapshot_step: Err("btrbk failed".into()),
            sources_left: vec!["/mnt/src".into()],
            ..Default::default()
        };
        let ManualStepOutcome::Failed { done, why } = manual(&host, snapshot_step()) else {
            panic!("a step error is a failure")
        };
        assert_eq!(done, None);
        assert_eq!(why, "btrbk failed; still mounted: /mnt/src");
        let host = FakeHost {
            send_step: Err("send failed".into()),
            targets: Ok(vec!["/mnt/t".into()]),
            sources_left: vec!["/mnt/src".into()],
            ..Default::default()
        };
        let ManualStepOutcome::Failed { why, .. } = manual(&host, send_step()) else {
            panic!("a step error is a failure")
        };
        assert_eq!(why, "send failed; still mounted: /mnt/t, /mnt/src");
    }

    #[test]
    fn a_step_that_worked_beside_a_mount_left_behind_keeps_what_it_did() {
        let host = FakeHost {
            sources_left: vec!["/mnt/src".into()],
            ..Default::default()
        };
        assert_eq!(
            manual(&host, snapshot_step()),
            ManualStepOutcome::Failed {
                done: Some(ManualStepDone::Snapshots(Some(3))),
                why: "still mounted: /mnt/src".into()
            }
        );
    }

    #[test]
    fn a_target_that_will_not_mount_stops_the_send_and_gives_the_sources_back() {
        let host = FakeHost {
            targets: Err("no such drive".into()),
            ..Default::default()
        };
        let ManualStepOutcome::Failed { done, why } = manual(&host, send_step()) else {
            panic!("a mount failure is a failure")
        };
        assert_eq!(done, None);
        assert!(why.contains("no such drive"), "{why}");
        let steps = host.steps();
        assert!(!steps.iter().any(|s| s.starts_with("send ")), "{steps:?}");
        assert_eq!(steps.last().unwrap(), "release sources", "{steps:?}");
    }

    #[test]
    fn a_declined_lock_does_nothing_and_a_lock_error_is_a_failure() {
        let host = FakeHost {
            locks: Ok(false),
            ..Default::default()
        };
        assert_eq!(manual(&host, snapshot_step()), ManualStepOutcome::Declined);
        assert_eq!(host.steps(), ["locks"]);
        let host = FakeHost {
            locks: Err("permission denied".into()),
            ..Default::default()
        };
        assert_eq!(
            manual(&host, send_step()),
            ManualStepOutcome::Failed {
                done: None,
                why: "permission denied".into()
            }
        );
        assert_eq!(host.steps(), ["locks"]);
    }

    #[test]
    fn a_record_that_fails_is_in_the_saved_report_too() {
        // The report is written before the row, as in the script; a row that
        // then fails is said in a second copy, as `report_unrecorded_run` does
        // (bd DAS-Backup-Manager-4cww).
        let host = FakeHost {
            record_fails: true,
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert!(!outcome.success(), "{outcome:?}");
        let texts = host.report_texts.lock().unwrap();
        assert_eq!(texts.len(), 2, "{:?}", host.steps());
        assert!(!texts[0].contains("history not recorded"), "{}", texts[0]);
        assert!(
            texts[1].contains("history not recorded: disk full"),
            "{}",
            texts[1]
        );
        assert_eq!(
            host.steps()
                .iter()
                .filter(|s| ["report", "record"].contains(&s.as_str()))
                .cloned()
                .collect::<Vec<_>>(),
            ["report", "record", "report"]
        );
    }

    #[test]
    fn a_record_that_works_writes_the_report_once() {
        let host = FakeHost::default();
        let (outcome, _) = job(&host, false);
        assert!(outcome.success(), "{outcome:?}");
        assert_eq!(host.report_texts.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_record_that_works_leaves_the_run_a_success() {
        // The counter-case to the one above.
        let host = FakeHost::default();
        let (outcome, _) = job(&host, false);
        assert!(outcome.success(), "{outcome:?}");
        let BackupJobOutcome::Ran(result) = &outcome else {
            panic!("{outcome:?}")
        };
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(host.recorded.lock().unwrap().len(), 1);
    }

    fn result_with(success: bool, created: usize, sent: usize, cleaned: usize) -> BackupResult {
        BackupResult {
            success,
            mode: BackupMode::Full,
            snapshots_created: Some(created),
            snapshots_sent: Some(sent),
            snapshots_cleaned: cleaned,
            bytes_sent: Some(0),
            boot: BootStep::Ran(BootOutcome {
                updated: 1,
                ..Default::default()
            }),
            recovery_os: RecoveryOsStep::NotSelected,
            usb_link: UsbLinkStep::NotChecked,
            expiry: ExpiryStep::NotRun,
            static_subvolumes: StaticStep::NotRun,
            indexed: false,
            report_sent: false,
            errors: if success {
                Vec::new()
            } else {
                vec!["a".into(), "b".into()]
            },
            duration_secs: 0,
            coverage_message: String::new(),
        }
    }

    fn quiet_boot(mut r: BackupResult) -> BackupResult {
        r.boot = BootStep::Ran(BootOutcome::default());
        r
    }

    fn with_boot(boot: BootStep) -> BackupResult {
        let mut r = result_with(true, 0, 0, 0);
        r.boot = boot;
        r
    }

    #[test]
    fn a_boot_step_that_did_something_is_never_nothing_to_do() {
        let nothing = "Backup (full): nothing to do — all snapshots up to date";
        for boot in [BootStep::NotSelected, BootStep::DisabledInConfig] {
            assert_eq!(backup_summary(&with_boot(boot), false), nothing);
        }
        assert_eq!(
            backup_summary(&with_boot(BootStep::Ran(BootOutcome::default())), false),
            nothing,
            "ran OK, 0 updated"
        );
        assert_eq!(
            backup_summary(
                &with_boot(BootStep::Ran(BootOutcome {
                    updated: 1,
                    ..Default::default()
                })),
                false
            ),
            "Backup succeeded (full): 0 snapshots created, 0 sent, boot subvolumes: OK  (1 updated, 0 skipped)"
        );
        assert_eq!(
            backup_summary(
                &with_boot(BootStep::Ran(BootOutcome {
                    warnings: vec!["w".into()],
                    ..Default::default()
                })),
                false
            ),
            "Backup succeeded (full): 0 snapshots created, 0 sent, boot subvolumes: WARN  (0 updated, 0 skipped, 1 warnings)"
        );
        assert_eq!(
            backup_summary(
                &with_boot(BootStep::Ran(BootOutcome {
                    failures: vec!["f".into()],
                    ..Default::default()
                })),
                false
            ),
            "Backup succeeded (full): 0 snapshots created, 0 sent, boot subvolumes: FAIL  (0 updated, 1 failed)"
        );
    }

    #[test]
    fn the_job_end_text_carries_boot_warnings_and_failures_failures_first() {
        let ran = |o: BootOutcome| {
            BackupJobOutcome::Ran(with_boot(BootStep::Ran(o)))
                .finish_line(false)
                .1
        };
        assert_eq!(
            ran(BootOutcome {
                warnings: vec!["w1".into()],
                ..Default::default()
            }),
            "Backup succeeded (full): 0 snapshots created, 0 sent, boot subvolumes: WARN  (0 updated, 0 skipped, 1 warnings)\nboot WARN: w1"
        );
        let many = ran(BootOutcome {
            warnings: (0..6).map(|i| format!("w{i}")).collect(),
            failures: vec!["f0".into()],
            ..Default::default()
        });
        let lines: Vec<&str> = many.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "boot FAIL: f0",
                "boot WARN: w0",
                "boot WARN: w1",
                "boot WARN: w2",
                "boot WARN: w3",
                "and 2 more"
            ]
        );
        // Exactly the cap: every message shown, and no "and K more".
        let five = ran(BootOutcome {
            warnings: (0..5).map(|i| format!("w{i}")).collect(),
            ..Default::default()
        });
        assert_eq!(five.lines().skip(1).count(), 5);
        assert!(!five.contains("more"));
        // A clean or absent boot step adds nothing, and neither does a dry run.
        assert!(!ran(BootOutcome::default()).contains('\n'));
        assert!(
            !BackupJobOutcome::Ran(with_boot(BootStep::Ran(BootOutcome {
                warnings: vec!["w".into()],
                ..Default::default()
            })))
            .finish_line(true)
            .1
            .contains('\n')
        );
    }

    #[test]
    fn a_summary_never_prints_an_unknown_count_as_a_number() {
        let mut result = result_with(false, 0, 0, 0);
        result.snapshots_created = None;
        result.snapshots_sent = None;
        assert_eq!(
            backup_summary(&result, false),
            "Backup completed with errors (full): snapshots created: unknown, sent: unknown, \
             boot subvolumes: OK  (1 updated, 0 skipped) — a; b"
        );
        // A run whose counts are unknown is never "nothing to do", even clean
        // and even when the other count is a measured zero.
        result.success = true;
        result.errors.clear();
        for (created, sent) in [(None, None), (None, Some(0)), (Some(0), None)] {
            result.snapshots_created = created;
            result.snapshots_sent = sent;
            let line = backup_summary(&result, false);
            assert!(
                line.contains("unknown") && !line.contains("nothing to do"),
                "{created:?} {sent:?}: {line}"
            );
        }
    }

    #[test]
    fn backup_summary_says_what_happened() {
        assert_eq!(
            backup_summary(&result_with(true, 0, 0, 0), true),
            "DRY RUN (full) completed — no changes made"
        );
        assert_eq!(
            backup_summary(&result_with(false, 0, 0, 0), true),
            "DRY RUN (full) FAILED — no changes made: a; b"
        );
        assert_eq!(
            backup_summary(&quiet_boot(result_with(true, 0, 0, 0)), false),
            "Backup (full): nothing to do — all snapshots up to date"
        );
        assert_eq!(
            backup_summary(&result_with(true, 2, 0, 0), false),
            "Backup succeeded (full): 2 snapshots created, 0 sent, boot subvolumes: OK  (1 updated, 0 skipped)"
        );
        assert_eq!(
            backup_summary(&result_with(true, 0, 3, 0), false),
            "Backup succeeded (full): 0 snapshots created, 3 sent, boot subvolumes: OK  (1 updated, 0 skipped)"
        );
        assert_eq!(
            backup_summary(&result_with(true, 0, 0, 4), false),
            "Backup succeeded (full): 0 snapshots created, 0 sent, 4 cleaned up, boot subvolumes: OK  (1 updated, 0 skipped)"
        );
        assert_eq!(
            backup_summary(&result_with(false, 0, 0, 0), false),
            "Backup completed with errors (full): 0 snapshots created, 0 sent, boot subvolumes: OK  (1 updated, 0 skipped) — a; b"
        );
    }

    // --- SystemBackupHost: the steps that need no root ----------------------

    fn system_host(dir: &Path) -> SystemBackupHost {
        system_host_mailing(
            dir,
            std::sync::Arc::new(crate::report::RecordingMailer::accepting()),
        )
    }

    /// [`system_host`] whose reports go to `mailer`.
    fn system_host_mailing(
        dir: &Path,
        mailer: std::sync::Arc<crate::report::RecordingMailer>,
    ) -> SystemBackupHost {
        SystemBackupHost {
            config_path: dir.join("config.toml"),
            singleton_lock: dir.join("backup.lock"),
            maintenance_lock: dir.join("maintenance.lock"),
            claim: ClaimSite {
                path: dir.join("claim.lock"),
                answer_within: std::time::Duration::from_secs(180),
            },
            job: "btrdasd backup run".into(),
            mailer,
        }
    }

    #[test]
    fn system_host_uses_the_production_locks_by_default() {
        let host = SystemBackupHost::new(
            Path::new("/etc/das-backup/config.toml"),
            "btrdasd-helper BackupRun job",
        );
        assert_eq!(host.config_path, Path::new("/etc/das-backup/config.toml"));
        assert_eq!(host.singleton_lock, Path::new(BACKUP_LOCK_PATH));
        assert_eq!(
            host.maintenance_lock,
            Path::new(scrub::MAINTENANCE_LOCK_PATH)
        );
        assert_eq!(host.job, "btrdasd-helper BackupRun job");
        // Its mailer is the production one — told by what it is, never by
        // sending through it: a test that sent through MAILX would reach the
        // system's mailx whenever the test-build guard broke.
        let mailer: &dyn std::any::Any = &*host.mailer;
        assert_eq!(
            mailer.downcast_ref::<crate::report::Mailx>(),
            Some(&crate::report::MAILX),
            "SystemBackupHost::new mails through report::MAILX"
        );
    }

    #[test]
    fn system_host_takes_the_locks_and_declines_while_they_are_held() {
        let dir = tempfile::tempdir().unwrap();
        let host = system_host(dir.path());
        let progress = TestProgress::new();
        let held = host.acquire_locks(&progress).unwrap();
        assert!(held.is_some(), "free locks are taken");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("maintenance.lock")).unwrap(),
            format!("btrdasd backup run pid {}\n", std::process::id()),
            "the job is recorded as the maintenance lock's holder"
        );
        assert_eq!(
            held.as_ref().unwrap().maintenance().path(),
            dir.path().join("maintenance.lock"),
            "the proof mount_targets gets is the maintenance lock this host took"
        );
        assert!(
            host.acquire_locks(&progress).unwrap().is_none(),
            "a second backup declines"
        );
        drop(held);
        assert!(host.acquire_locks(&progress).unwrap().is_some());
        let bad = SystemBackupHost {
            // A directory cannot be opened as a lock file.
            singleton_lock: dir.path().to_path_buf(),
            ..system_host(dir.path())
        };
        assert!(bad.acquire_locks(&progress).is_err());
    }

    #[test]
    fn system_host_static_send_is_ok_with_nothing_configured_and_an_error_when_a_table_fails() {
        let dir = tempfile::tempdir().unwrap();
        let host = system_host(dir.path());
        // No static table: nothing runs, nothing fails.
        let progress = TestProgress::new();
        let config = make_test_config();
        assert_eq!(host.static_send(&config, true, &progress), Ok(()));
        assert!(progress.logs.lock().unwrap().is_empty());

        // A table whose source volume is not mounted (a path that does not
        // exist: the pass stops at "not mounted" before any `btrfs` runs):
        // the step is an error carrying the prefix and the failure.
        let mut config = make_test_config();
        config.sources[0].volume = dir
            .path()
            .join("no-such-volume")
            .to_string_lossy()
            .into_owned();
        config.sources[0].static_subvolumes = vec![crate::config::StaticSubvolumes {
            dir: ".snapshots".into(),
            pattern: "*.pristine-*".into(),
            target_subdir: "static/vm".into(),
        }];
        let progress = TestProgress::new();
        let err = host.static_send(&config, false, &progress).unwrap_err();
        assert!(err.starts_with(static_send::ERROR_PREFIX), "{err}");
        assert!(err.contains("could not be read"), "{err}");
        assert!(err.contains("is not mounted"), "{err}");
        assert!(
            progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(_, m)| m.contains("STATIC SUBVOLUMES")),
            "the section is logged"
        );
    }

    #[test]
    fn system_host_records_the_run_in_backup_runs() {
        let dir = tempfile::tempdir().unwrap();
        let host = system_host(dir.path());
        let mut config = make_test_config();
        config.general.db_path = dir.path().join("index.db").to_string_lossy().into_owned();
        host.record(&config, &result_with(false, 1, 1, 0)).unwrap();
        let db = Database::open(&config.general.db_path).unwrap();
        let history = crate::report::get_backup_history(&db, 5).unwrap();
        assert_eq!(history.len(), 1);
        assert!(!history[0].success);

        config.general.db_path = dir
            .path()
            .join("no/such/dir/index.db")
            .to_string_lossy()
            .into_owned();
        assert!(host.record(&config, &result_with(true, 0, 0, 0)).is_err());
    }

    #[test]
    fn system_host_writes_the_report_when_asked_and_mails_it_only_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let mailer = std::sync::Arc::new(crate::report::RecordingMailer::accepting());
        let host = system_host_mailing(dir.path(), mailer.clone());
        let mut config = make_test_config();
        // In a directory that does not exist yet: it is created.
        let report = dir.path().join("reports/last-report.txt");
        config.general.last_report = report.to_string_lossy().into_owned();
        let progress = TestProgress::new();
        let result = result_with(false, 1, 1, 0);

        let data = crate::report::ReportData {
            raid_rows: Vec::new(),
            clear_rows: Vec::new(),
            capacity_and_smart: "\nDISK CAPACITY\n  t  CAPTURED\n".into(),
            latest_snapshots: "\nLATEST SNAPSHOTS\n  CAPTURED-SNAP\n".into(),
        };
        // Email not ticked: written, not mailed, even with [email] enabled.
        config.email.enabled = true;
        let not_asked = BackupOptions::default();
        assert!(
            !host
                .report(&config, &not_asked, &result, &data, &progress)
                .emailed
        );
        assert!(report.exists(), "email not ticked: still written");
        std::fs::remove_file(&report).unwrap();

        // Asked for, email disabled: written (as backup-run.sh does), not mailed.
        config.email.enabled = false;
        let ask = BackupOptions {
            email_report: true,
            ..Default::default()
        };
        assert!(
            !host
                .report(&config, &ask, &result, &data, &progress)
                .emailed
        );
        let text = std::fs::read_to_string(&report).unwrap();
        assert!(
            text.contains("CAPTURED-SNAP") && text.contains("t  CAPTURED"),
            "{text}"
        );
        std::fs::remove_file(&report).unwrap();
        let tried_to_mail = |p: &TestProgress| {
            p.logs
                .lock()
                .unwrap()
                .iter()
                .any(|(_, m)| m.starts_with("Failed to send email report"))
        };
        assert!(
            !tried_to_mail(&progress),
            "email disabled: no send is tried"
        );

        assert!(
            mailer.sent().is_empty(),
            "not ticked, or email disabled: nothing is handed to the mailer"
        );

        // Ticked and enabled: the report is written, then mailed — exactly
        // the text written, to the configured recipient, through the relay.
        config.email.enabled = true;
        config.email.to = "ops@example.org".into();
        config.email.from = "das@example.org".into();
        config.email.smtp_host = "127.0.0.1".into();
        config.email.smtp_port = 2525;
        let delivery = host.report(&config, &ask, &result, &data, &progress);
        assert!(delivery.emailed, "a mailer that takes it: emailed");
        assert_eq!(delivery.saved, Ok(()));
        let text = std::fs::read_to_string(&report).unwrap();
        let sent = mailer.sent();
        assert_eq!(sent.len(), 1, "one report, one message");
        let message = &sent[0];
        assert_eq!(message.body, text, "the message is the report written");
        assert_eq!(message.to, "ops@example.org");
        assert_eq!(message.mta, "smtp://127.0.0.1:2525");
        // In the mailer's context (test_mail_context), whatever the
        // environment's DAS_REPORT_TO / DAS_REPORT_FROM say.
        assert_eq!(message.from, "DAS Backup (nas) <das@example.org>");
        assert_eq!(
            message.subject, "[DAS Backup] nas.example.org — FAILURE — 2026-11-01 01:02",
            "a failed run's subject says FAILURE"
        );
        assert!(
            progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(l, m)| *l == LogLevel::Info && m == "Email report sent successfully"),
            "a send that went through is logged"
        );
        assert!(!tried_to_mail(&progress));
        std::fs::remove_file(&report).unwrap();

        // A mailer that cannot hand it over: the report is still written
        // first, the failure is a warning, and the run is not failed for it.
        let refusing = std::sync::Arc::new(crate::report::RecordingMailer::refusing("relay down"));
        let host = system_host_mailing(dir.path(), refusing.clone());
        let delivery = host.report(&config, &ask, &result, &data, &progress);
        assert!(!delivery.emailed);
        assert_eq!(delivery.saved, Ok(()));
        assert!(delivery.lost().is_none(), "written, so not lost");
        assert_eq!(refusing.sent().len(), 1, "the send is tried");
        assert!(report.exists(), "written although not mailed");
        assert!(
            progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(l, m)| *l == LogLevel::Warning
                    && m == "Failed to send email report (non-fatal): relay down"),
            "the failure is a warning, with why"
        );
    }

    #[test]
    fn the_report_is_written_whether_or_not_it_is_emailed() {
        for email_report in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = make_test_config();
            config.general.last_report = dir.path().join("last-report.txt").display().to_string();
            config.email.enabled = false; // nothing is mailed in a test
            let options = BackupOptions {
                email_report,
                ..Default::default()
            };
            let data = crate::report::ReportData {
                raid_rows: Vec::new(),
                clear_rows: Vec::new(),
                capacity_and_smart: String::new(),
                latest_snapshots: String::new(),
            };
            let mailer = crate::report::RecordingMailer::accepting();
            let delivery = deliver_report(
                &config,
                &options,
                &result_with(true, 1, 1, 0),
                &data,
                &TestProgress::new(),
                &mailer,
            );
            assert!(
                mailer.sent().is_empty(),
                "email disabled: nothing handed over"
            );
            assert_eq!(delivery.saved, Ok(()), "email_report={email_report}");
            assert!(
                Path::new(&config.general.last_report).is_file(),
                "email_report={email_report}: written"
            );
            assert!(!delivery.emailed);
        }
    }

    #[test]
    fn an_unticked_email_is_not_mailed_even_with_email_enabled() {
        let mut config = make_test_config();
        config.email.enabled = true;
        let options = BackupOptions {
            email_report: false,
            ..Default::default()
        };
        assert!(!emails_report(&options, &config));
        let options = BackupOptions {
            email_report: true,
            ..Default::default()
        };
        assert!(emails_report(&options, &config));
    }

    #[test]
    fn a_report_that_cannot_be_written_is_lost_when_nothing_mails_it_and_says_where() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = make_test_config();
        // A file where the report's directory should be.
        std::fs::write(dir.path().join("blocker"), b"x").unwrap();
        let path = dir.path().join("blocker/last-report.txt");
        config.general.last_report = path.to_string_lossy().into_owned();
        config.email.enabled = false;
        let options = BackupOptions {
            email_report: true,
            ..Default::default()
        };
        let data = crate::report::ReportData {
            raid_rows: Vec::new(),
            clear_rows: Vec::new(),
            capacity_and_smart: String::new(),
            latest_snapshots: String::new(),
        };
        let progress = TestProgress::new();
        let delivery = deliver_report(
            &config,
            &options,
            &result_with(true, 1, 1, 0),
            &data,
            &progress,
            &crate::report::RecordingMailer::accepting(),
        );
        assert!(!delivery.emailed);
        let why = delivery.lost().expect("email off and unwritable: lost");
        assert!(
            why.starts_with(&format!("Failed to save report to {}", path.display())),
            "{why}"
        );
        let logs = progress.logs.lock().unwrap();
        assert!(
            logs.iter().any(|(l, m)| *l == LogLevel::Warning
                && m.starts_with(&format!("Failed to save report to {}", path.display()))),
            "{logs:?}"
        );
    }

    #[test]
    fn an_existing_report_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("last-report.txt");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let mut config = make_test_config();
        config.general.last_report = path.to_string_lossy().into_owned();
        config.email.enabled = false;
        let options = BackupOptions {
            email_report: true,
            ..Default::default()
        };
        let data = crate::report::ReportData {
            raid_rows: Vec::new(),
            clear_rows: Vec::new(),
            capacity_and_smart: String::new(),
            latest_snapshots: String::new(),
        };
        deliver_report(
            &config,
            &options,
            &result_with(true, 1, 1, 0),
            &data,
            &TestProgress::new(),
            &crate::report::RecordingMailer::accepting(),
        );
        assert_ne!(std::fs::read_to_string(&path).unwrap(), "old");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    /// A dry run mounts its targets the dry-run way: another program's
    /// mount and its holders are only said (bd su1b.12 review).
    #[test]
    fn a_dry_run_backup_mounts_its_targets_as_a_dry_run() {
        for dry in [true, false] {
            let host = FakeHost::default();
            let _ = job(&host, dry);
            assert_eq!(*host.mount_dry.lock().unwrap(), vec![dry]);
        }
    }

    #[test]
    fn system_host_mounts_nothing_for_a_config_without_targets_and_runs_a_dry_run() {
        let dir = tempfile::tempdir().unwrap();
        let host = system_host(dir.path());
        let mut config = make_test_config();
        config.targets.clear();
        let progress = TestProgress::new();
        let mut targets = host
            .mount_targets(&config, true, &progress, &MaintenanceHeld::assumed())
            .unwrap();
        assert!(targets.release(&progress).is_empty());

        let options = BackupOptions {
            dry_run: true,
            ..Default::default()
        };
        // With no target there is nothing to verify (a legacy target would be
        // checked by its drive's serial, which no test host can supply).
        // The run also shows what it would expire, from the host's own config
        // file: a valid one, with nothing retired in it.
        sync_fixture(dir.path());
        let result = host.run(&config, &options, &progress).unwrap();
        assert!(result.success, "{:?}", result.errors);
        assert_eq!(result.expiry.row(), "OK  (n/a)");
        let mut nothing = make_test_config();
        nothing.targets[0].mount = "/nonexistent/das/mount".into();
        assert!(
            host.run(&nothing, &BackupOptions::default(), &progress)
                .is_err()
        );
    }

    #[test]
    fn system_host_syncs_the_config_at_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let host = system_host(dir.path());
        let progress = TestProgress::new();
        let mut before = make_test_config();
        before.general.version = "before".into();
        // Its own index database, which a dry run must never create.
        let db = dir.path().join("index.db");
        before.general.db_path = db.to_string_lossy().into_owned();
        // No config there: the run keeps the config it had, and fails sync.
        let (config, sync) = host.sync(&before, true, &progress);
        assert_eq!(config.general.version, "before");
        assert!(sync.failed);
        assert_eq!(sync_fixture(dir.path()), host.config_path);
        // A dry run of sync against this host's real volumes: whatever it
        // finds, it loads the config back from the file, and records nothing.
        let (config, _) = host.sync(&before, true, &progress);
        assert_ne!(config.general.version, "before");
        assert_eq!(config.sources[0].volume, "/ssd");
        assert!(!db.exists(), "a dry run recorded coverage");
    }

    /// No test may share an index database: the one the test config names
    /// sits in a directory that does not exist, so nothing can open, create
    /// or record into it (review round 1: `/tmp/test.db` was shared by every
    /// run and agent, and a dry-run mutant recorded into it).
    #[test]
    fn the_test_config_names_an_index_database_no_test_can_reach() {
        let db = make_test_config().general.db_path;
        let parent = Path::new(&db).parent().expect("a directory");
        assert!(
            !parent.exists(),
            "{} exists: a test could open {db}",
            parent.display()
        );
        assert!(Database::open(&db).is_err(), "{db} opened");
    }

    // -- the recovery-OS step and `recovery-os record` (bd 58c8) ------------

    /// A recording with nothing in it: what [`env_for`]'s step returns.
    fn quiet_recording() -> recovery_os::Recording {
        recording(RecordStatus::Ok, "nothing inspected")
    }

    fn recording(status: RecordStatus, detail: &str) -> recovery_os::Recording {
        recovery_os::Recording {
            status,
            detail: detail.into(),
            section: format!("RECOVERY OS\n  marker-{}\n", status.word()),
            entries: Vec::new(),
        }
    }

    /// `live_config` with its `recovery` target a recovery drive mounted at
    /// `/proc`, as the primary is, so its target directory exists.
    fn mirror_live_config() -> Config {
        let mut config = live_config();
        let recovery = config.targets.last_mut().unwrap();
        recovery.role = TargetRole::Mirror;
        recovery.mount = "/proc".into();
        config
    }

    /// The btrbk script of a clean incremental run of `options` over `config`.
    fn clean_run_script(config: &Config, options: &BackupOptions) -> Vec<(String, i32, String)> {
        let sources = effective_sources(config, options).unwrap();
        let targets = effective_targets(config, options).unwrap();
        let f = btrbk_filters(config, Some(&sources), Some(&targets), &TestProgress::new())
            .unwrap()
            .join(" ");
        let conf = &config.general.btrbk_conf;
        vec![
            (
                btrbk_at(
                    conf,
                    format!("--format=raw --preserve-snapshots snapshot {f}").trim_end(),
                ),
                0,
                String::new(),
            ),
            (
                btrbk_at(conf, format!("resume {f}").trim_end()),
                0,
                ">>> /t/a.1\n".into(),
            ),
            (
                btrbk_at(conf, format!("--format=raw list latest {f}").trim_end()),
                0,
                raw_row("/s/a.1", "/t/a.1"),
            ),
        ]
    }

    fn both_targets() -> BackupOptions {
        BackupOptions {
            targets: Some(labels(&["primary-22tb", "recovery"])),
            ..live_options()
        }
    }

    // -- the steps backup-run.sh does around btrbk (bd 7qe) ------------------

    /// Everything selected: every source, every target.
    fn whole_selection() -> BackupOptions {
        BackupOptions {
            sources: Some(labels(&["nvme-root", "other-src"])),
            ..both_targets()
        }
    }

    /// What a live run of `options` over `mirror_live_config` (its growth log
    /// at `/gl/growth.log`, a file no test touches) did through the seams that
    /// reach the host: the result, every line appended and where, every
    /// expiry asked for (`dry_run`), and the order of expiry and the
    /// recovery-OS step.
    struct StepsRun {
        result: BackupResult,
        appended: Vec<(std::path::PathBuf, String)>,
        expiries: Vec<bool>,
        order: Vec<&'static str>,
        progress: TestProgress,
    }

    fn run_steps_with(
        config: &Config,
        options: &BackupOptions,
        usb: UsbLinkStep,
        usage: (TargetUsage, TargetUsage),
        expire: ExpireRun,
        append_fails: bool,
    ) -> StepsRun {
        let mut config = config.clone();
        config.general.growth_log = "/gl/growth.log".into();
        let runner = Scripted::from_owned(clean_run_script(&config, options));
        let appended = std::sync::Mutex::new(Vec::new());
        let expiries = std::sync::Mutex::new(Vec::new());
        let order = std::sync::Mutex::new(Vec::new());
        let reads = std::cell::Cell::new(0);
        let usage_of = |_: &Config, _: &dyn ProgressCallback| {
            reads.set(reads.get() + 1);
            if reads.get() == 1 {
                usage.0.clone()
            } else {
                usage.1.clone()
            }
        };
        let append = |p: &Path, l: &str| {
            appended
                .lock()
                .unwrap()
                .push((p.to_path_buf(), l.to_string()));
            if append_fails {
                Err(std::io::Error::other("disk full"))
            } else {
                Ok(())
            }
        };
        let expire_step = |_: &Config, dry: bool| {
            expiries.lock().unwrap().push(dry);
            order.lock().unwrap().push("expiry");
            expire.clone()
        };
        let ros = |_: &Config, _: &dyn ProgressCallback| {
            order.lock().unwrap().push("recovery-os");
            quiet_recording()
        };
        // The first reading starts btrbk, every later one is 100 s on.
        let clock = std::cell::Cell::new(0);
        let now = || {
            clock.set(clock.get() + 1);
            1_700_000_000 + if clock.get() == 1 { 0 } else { 100 }
        };
        let usb_step = |_: &Config| usb.clone();
        // The primary's capacity reads, the recovery drive's does not.
        let capacity =
            |_: &Config| usage_of_labels(&[("primary-22tb", Some(20_000)), ("recovery", None)]);
        let env = StepEnv {
            is_mountpoint: &|_| true,
            usage: &usage_of,
            capacity: &capacity,
            usb_link: &usb_step,
            expire: &expire_step,
            append_line: &append,
            recovery_os: &ros,
            now: &now,
            ..env(&runner)
        };
        let progress = TestProgress::new();
        let result = run_backup_with(&config, options, &progress, &env).unwrap();
        StepsRun {
            result,
            appended: appended.into_inner().unwrap(),
            expiries: expiries.into_inner().unwrap(),
            order: order.into_inner().unwrap(),
            progress,
        }
    }

    fn usage_of_labels(readings: &[(&str, Option<u64>)]) -> TargetUsage {
        readings.iter().map(|(l, u)| (l.to_string(), *u)).collect()
    }

    fn link(status: RecordStatus, speed: Option<u64>, detail: &str) -> UsbLinkStep {
        UsbLinkStep::Checked(run_steps::UsbLinkCheck {
            status,
            detail: detail.into(),
            speed,
        })
    }

    fn quiet_expiry() -> ExpireRun {
        ExpireRun::Performed {
            section: String::new(),
            failure: None,
        }
    }

    fn unchanged() -> (TargetUsage, TargetUsage) {
        let u = usage_of_labels(&[("primary-22tb", Some(100)), ("recovery", Some(100))]);
        (u.clone(), u)
    }

    #[test]
    fn a_usb_link_below_expected_fails_the_run_naming_the_speed() {
        let run = run_steps_with(
            &mirror_live_config(),
            &both_targets(),
            link(
                RecordStatus::Fail,
                Some(5000),
                "negotiated 5000 Mbit/s, expected 10000",
            ),
            unchanged(),
            quiet_expiry(),
            false,
        );
        assert!(!run.result.success);
        assert!(run.result.usb_link.failed());
        assert!(
            run.result
                .errors
                .contains(&"USB link: negotiated 5000 Mbit/s, expected 10000".to_string()),
            "{:?}",
            run.result.errors
        );
        // Nothing was written, and the link was read all the same.
        assert_eq!(run.result.bytes_sent, Some(0));
    }

    #[test]
    fn a_usb_link_that_went_unread_only_warns_and_a_dry_run_reads_nothing() {
        let warn = link(
            RecordStatus::Warn,
            None,
            "no USB device's product contains 'X'",
        );
        let run = run_steps_with(
            &mirror_live_config(),
            &both_targets(),
            warn.clone(),
            unchanged(),
            quiet_expiry(),
            false,
        );
        assert!(run.result.success, "{:?}", run.result.errors);
        assert_eq!(run.result.usb_link, warn);
        let dry = BackupOptions {
            dry_run: true,
            ..both_targets()
        };
        let run = run_steps_with(
            &mirror_live_config(),
            &dry,
            warn,
            unchanged(),
            quiet_expiry(),
            false,
        );
        assert_eq!(run.result.usb_link, UsbLinkStep::NotChecked);
    }

    #[test]
    fn a_run_that_wrote_something_appends_its_throughput_line_beside_the_growth_log() {
        let run = run_steps_with(
            &mirror_live_config(),
            &both_targets(),
            link(RecordStatus::Ok, Some(10000), "negotiated 10000 Mbit/s"),
            (
                usage_of_labels(&[("primary-22tb", Some(100)), ("recovery", Some(100))]),
                usage_of_labels(&[("primary-22tb", Some(1100)), ("recovery", Some(100))]),
            ),
            quiet_expiry(),
            false,
        );
        let throughput: Vec<&str> = run
            .appended
            .iter()
            .filter(|(p, _)| p == Path::new("/gl/throughput.jsonl"))
            .map(|(_, l)| l.as_str())
            .collect();
        let ts = run_steps::iso_local(1_700_000_100);
        assert_eq!(
            throughput,
            vec![format!(
                r#"{{"ts":"{ts}","elapsed_s":100,"bytes":1000,"bytes_per_s":10,"usb_link_mbit_s":"10000"}}"#
            )],
            "{:?}",
            run.appended
        );
    }

    #[test]
    fn a_run_that_wrote_nothing_appends_no_throughput_line() {
        let run = run_steps_with(
            &mirror_live_config(),
            &both_targets(),
            UsbLinkStep::NotChecked,
            unchanged(),
            quiet_expiry(),
            false,
        );
        assert!(
            !run.appended
                .iter()
                .any(|(p, _)| p == Path::new("/gl/throughput.jsonl")),
            "{:?}",
            run.appended
        );
    }

    #[test]
    fn the_growth_log_gets_a_line_per_read_target_and_none_for_an_unread_one() {
        let run = run_steps_with(
            &mirror_live_config(),
            &both_targets(),
            UsbLinkStep::NotChecked,
            (
                unchanged().0,
                usage_of_labels(&[("primary-22tb", Some(1100)), ("recovery", None)]),
            ),
            quiet_expiry(),
            false,
        );
        let stamp = run_steps::growth_stamp(1_700_000_100);
        let growth: Vec<String> = run
            .appended
            .iter()
            .filter(|(p, _)| p == Path::new("/gl/growth.log"))
            .map(|(_, l)| l.clone())
            .collect();
        // Both targets are mounted at `/proc` in this config; only the read
        // one has a line, and its values are the readings: used, capacity.
        assert_eq!(growth, vec![format!("{stamp} /proc 1100 20000")]);
    }

    #[test]
    fn a_growth_line_whose_capacity_could_not_be_read_has_three_fields_never_a_zero() {
        let run = run_steps_with(
            &mirror_live_config(),
            &both_targets(),
            UsbLinkStep::NotChecked,
            (
                unchanged().0,
                usage_of_labels(&[("primary-22tb", None), ("recovery", Some(300))]),
            ),
            quiet_expiry(),
            false,
        );
        let stamp = run_steps::growth_stamp(1_700_000_100);
        let growth: Vec<String> = run
            .appended
            .iter()
            .filter(|(p, _)| p == Path::new("/gl/growth.log"))
            .map(|(_, l)| l.clone())
            .collect();
        assert_eq!(growth, vec![format!("{stamp} /proc 300")]);
    }

    #[test]
    fn a_log_that_cannot_be_appended_to_warns_and_never_fails_the_run() {
        let run = run_steps_with(
            &mirror_live_config(),
            &both_targets(),
            UsbLinkStep::NotChecked,
            (
                unchanged().0,
                usage_of_labels(&[("primary-22tb", Some(1100)), ("recovery", Some(100))]),
            ),
            quiet_expiry(),
            true,
        );
        assert!(run.result.success, "{:?}", run.result.errors);
        let logs = run.progress.logs.lock().unwrap();
        for what in ["growth log", "throughput log"] {
            assert!(
                logs.iter().any(|(l, m)| *l == LogLevel::Warning
                    && m.contains(what)
                    && m.contains("disk full")),
                "{what}: {logs:?}"
            );
        }
    }

    #[test]
    fn a_run_of_everything_expires_retired_subvolumes_after_btrbk_and_before_the_recovery_os() {
        let run = run_steps_with(
            &mirror_live_config(),
            &whole_selection(),
            UsbLinkStep::NotChecked,
            unchanged(),
            ExpireRun::Performed {
                section: "RETIRED SUBVOLUMES\n  x\n".into(),
                failure: None,
            },
            false,
        );
        assert_eq!(run.expiries, vec![false]);
        assert_eq!(run.order, vec!["expiry", "recovery-os"]);
        assert_eq!(run.result.expiry.row(), "OK  (n/a)");
        assert!(run.result.success, "{:?}", run.result.errors);
    }

    #[test]
    fn a_run_of_a_selection_never_expires_and_says_why() {
        let run = run_steps_with(
            &mirror_live_config(),
            &both_targets(),
            UsbLinkStep::NotChecked,
            unchanged(),
            quiet_expiry(),
            false,
        );
        assert!(run.expiries.is_empty());
        assert_eq!(run.result.expiry, ExpiryStep::skipped_for_selection());
        assert!(run.result.success);
    }

    /// Expiry deletes on the targets, so a run that writes nothing there does
    /// not do it, however wide its selection (bd DAS-Backup-Manager-s5jv.7).
    #[test]
    fn a_snapshot_only_run_of_everything_never_expires_and_a_send_only_one_does() {
        for (steps, asked) in [
            (BtrbkSteps::SnapshotOnly, vec![]),
            (BtrbkSteps::SendOnly, vec![false]),
        ] {
            let run = run_steps_with(
                &mirror_live_config(),
                &BackupOptions {
                    steps,
                    ..whole_selection()
                },
                UsbLinkStep::NotChecked,
                unchanged(),
                quiet_expiry(),
                false,
            );
            assert_eq!(run.expiries, asked, "{steps:?}");
            assert_eq!(
                run.result.expiry == ExpiryStep::skipped_for_selection(),
                asked.is_empty(),
                "{steps:?}: {:?}",
                run.result.expiry
            );
        }
    }

    #[test]
    fn a_failed_expiry_fails_the_run() {
        let run = run_steps_with(
            &mirror_live_config(),
            &whole_selection(),
            UsbLinkStep::NotChecked,
            unchanged(),
            ExpireRun::Performed {
                section: String::new(),
                failure: Some("a delete failed".into()),
            },
            false,
        );
        assert!(!run.result.success);
        assert!(run.result.expiry.failed());
        assert!(
            run.result
                .errors
                .iter()
                .any(|e| e
                    == "Retired expiry: a delete failed — see RETIRED SUBVOLUMES in the report"),
            "{:?}",
            run.result.errors
        );
    }

    #[test]
    fn an_expiry_held_by_the_clock_gap_warns_and_the_run_succeeds() {
        let run = run_steps_with(
            &mirror_live_config(),
            &whole_selection(),
            UsbLinkStep::NotChecked,
            unchanged(),
            ExpireRun::HeldByClockGap {
                section: "RETIRED SUBVOLUMES\n  NOTHING DELETED: x\n".into(),
            },
            false,
        );
        assert!(run.result.success, "{:?}", run.result.errors);
        assert_eq!(
            run.result.expiry.row(),
            format!("WARN  ({})", run_steps::CLOCK_GAP)
        );
    }

    // -- the static subvolumes of a run (bd 5237.8) ---------------------------

    fn with_static_table(mut config: Config) -> Config {
        config.sources[0].static_subvolumes = vec![crate::config::StaticSubvolumes {
            dir: ".snapshots".into(),
            pattern: "*.pristine-*".into(),
            target_subdir: "static/vm".into(),
        }];
        config
    }

    #[test]
    fn a_run_with_no_static_table_asks_the_host_nothing_and_says_none_configured() {
        let run = run_steps_with(
            &mirror_live_config(),
            &whole_selection(),
            UsbLinkStep::NotChecked,
            unchanged(),
            quiet_expiry(),
            false,
        );
        assert_eq!(run.result.static_subvolumes.row(), "N/A  (none configured)");
        assert!(run.result.success, "{:?}", run.result.errors);
    }

    #[test]
    fn a_static_table_whose_source_cannot_be_read_fails_the_run_after_the_expiry() {
        // The scripted host answers nothing about the source volume.
        let config = with_static_table(mirror_live_config());
        let run = run_steps_with(
            &config,
            &whole_selection(),
            UsbLinkStep::NotChecked,
            unchanged(),
            quiet_expiry(),
            false,
        );
        assert!(!run.result.success);
        assert!(run.result.static_subvolumes.failed());
        assert!(
            run.result
                .errors
                .iter()
                .any(|e| e.starts_with("Static subvolumes: ") && e.contains("nothing done")),
            "{:?}",
            run.result.errors
        );
        assert!(
            crate::report::format_report(&run.result, &config).contains("STATIC SUBVOLUMES"),
            "the failure is in the report's section"
        );
    }

    #[test]
    fn a_run_that_sends_nothing_does_not_run_the_static_step_and_a_selection_limits_it() {
        let config = with_static_table(mirror_live_config());
        // Snapshots only: nothing is sent, so nothing static is.
        let snap = BackupOptions {
            steps: BtrbkSteps::SnapshotOnly,
            ..whole_selection()
        };
        let runner = Scripted::new(&[]);
        let mut errors = Vec::new();
        let step = static_step(
            &config,
            (&labels(&["nvme-root"]), &labels(&["primary-22tb"])),
            &snap,
            &TestProgress::new(),
            &env(&runner),
            &mut errors,
        );
        assert_eq!(step, StaticStep::NotRun);
        assert!(runner.calls().is_empty() && errors.is_empty());
        // The table's source is not selected: nothing is asked.
        let step = static_step(
            &config,
            (&labels(&["other-src"]), &labels(&["primary-22tb"])),
            &whole_selection(),
            &TestProgress::new(),
            &env(&runner),
            &mut errors,
        );
        assert_eq!(step.row(), "N/A  (none configured)");
        assert!(runner.calls().is_empty() && errors.is_empty());
    }

    #[test]
    fn a_dry_run_of_everything_asks_for_a_dry_run_expiry() {
        let options = BackupOptions {
            dry_run: true,
            ..whole_selection()
        };
        let run = run_steps_with(
            &mirror_live_config(),
            &options,
            UsbLinkStep::NotChecked,
            unchanged(),
            quiet_expiry(),
            false,
        );
        assert_eq!(run.expiries, vec![true]);
        assert_eq!(run.result.expiry.row(), "OK  (n/a)");
    }

    #[test]
    fn an_expiry_whose_sync_failed_is_only_a_dry_run_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("btrbk.conf");
        let mut config = mirror_live_config();
        config.general.btrbk_conf = conf.to_string_lossy().into_owned();
        std::fs::write(
            &conf,
            crate::btrbk_conf::render_btrbk_conf(&config).unwrap(),
        )
        .unwrap();
        let options = BackupOptions {
            subvolume_sync: Some(failed_sync()),
            ..whole_selection()
        };
        let run = run_steps_with(
            &config,
            &options,
            UsbLinkStep::NotChecked,
            unchanged(),
            ExpireRun::Performed {
                section: "RETIRED SUBVOLUMES\n  would delete a\n".into(),
                failure: None,
            },
            false,
        );
        assert_eq!(run.expiries, vec![true], "never a deleting expiry");
        assert_eq!(
            run.result.expiry.row(),
            format!("SKIP  ({})", run_steps::SYNC_FAILED)
        );
    }

    /// A live run of `options` over `mirror_live_config` whose recovery-OS
    /// step answers `answer`: the result, and for each call of the step the
    /// labels of the targets it was handed and whether every btrbk command
    /// had run by then.
    fn run_recording(
        options: &BackupOptions,
        answer: recovery_os::Recording,
    ) -> (BackupResult, Vec<(Vec<String>, bool)>, TestProgress) {
        let config = mirror_live_config();
        let runner = Scripted::from_owned(clean_run_script(&config, options));
        let asked = std::sync::Mutex::new(Vec::new());
        let step = |drives: &Config, _: &dyn ProgressCallback| {
            let handed = drives.targets.iter().map(|t| t.label.clone()).collect();
            asked.lock().unwrap().push((handed, runner.calls().len()));
            answer.clone()
        };
        let nvme_mounted = |p: &Path| p == Path::new("/.btrfs-nvme");
        let env = StepEnv {
            is_mountpoint: &nvme_mounted,
            recovery_os: &step,
            ..env(&runner)
        };
        let progress = TestProgress::new();
        let result = run_backup_with(&config, options, &progress, &env).unwrap();
        let total = runner.calls().len();
        assert!(total >= 3, "{:?}", runner.calls());
        let asked = asked
            .into_inner()
            .unwrap()
            .into_iter()
            .map(|(handed, at)| (handed, at == total))
            .collect();
        (result, asked, progress)
    }

    #[test]
    fn a_live_run_records_the_recovery_drive_it_selected_after_btrbk() {
        let (result, asked, progress) = run_recording(
            &both_targets(),
            recording(RecordStatus::Ok, "nothing needs attention"),
        );
        assert!(result.success, "{:?}", result.errors);
        assert_eq!(
            asked,
            vec![(labels(&["recovery"]), true)],
            "once, the selected recovery drive only, after every btrbk command"
        );
        assert_eq!(result.recovery_os.row(), "OK  (nothing needs attention)");
        assert!(logged(
            &progress,
            LogLevel::Info,
            "Recovery OS: OK — nothing needs attention"
        ));
        assert!(
            logged(&progress, LogLevel::Info, "    marker-OK"),
            "the section is logged"
        );
        let (ok, line) = BackupJobOutcome::Ran(result).finish_line(false);
        assert!(ok);
        assert!(
            line.ends_with("\nrecovery OS OK: nothing needs attention"),
            "the GUI is told the record was made: {line}"
        );
    }

    #[test]
    fn a_recovery_os_needing_attention_warns_and_the_run_still_succeeds() {
        let detail = "stale — see RECOVERY OS in the report";
        let (result, _, progress) =
            run_recording(&both_targets(), recording(RecordStatus::Warn, detail));
        assert!(
            result.success,
            "a WARN is not a failure: {:?}",
            result.errors
        );
        assert!(result.recovery_os.has_warnings());
        assert!(!result.recovery_os.failed());
        assert!(logged(
            &progress,
            LogLevel::Warning,
            &format!("Recovery OS: WARN — {detail}")
        ));
        let data = crate::report::ReportData {
            raid_rows: Vec::new(),
            clear_rows: Vec::new(),
            capacity_and_smart: String::new(),
            latest_snapshots: String::new(),
        };
        let report = crate::report::format_report_from(&result, None, &data);
        assert!(
            report.contains("Status: COMPLETED WITH WARNINGS"),
            "{report}"
        );
        assert!(
            report.contains(&format!("  Recovery OS           WARN  ({detail})\n")),
            "{report}"
        );
        assert!(
            report.contains("\nRECOVERY OS\n  marker-WARN\n"),
            "{report}"
        );
        assert!(report.contains("btrbk send/receive    OK"), "{report}");
    }

    #[test]
    fn a_recovery_os_check_that_could_not_be_done_fails_the_run_but_not_btrbk() {
        let detail = "recovery could not be read: not a directory";
        let (result, _, progress) =
            run_recording(&both_targets(), recording(RecordStatus::Fail, detail));
        assert!(!result.success);
        assert!(result.recovery_os.failed());
        assert!(!result.recovery_os.has_warnings());
        assert_eq!(result.errors, vec![format!("Recovery OS: {detail}")]);
        assert!(logged(
            &progress,
            LogLevel::Error,
            &format!("Recovery OS: FAIL — {detail}")
        ));
        let data = crate::report::ReportData {
            raid_rows: Vec::new(),
            clear_rows: Vec::new(),
            capacity_and_smart: String::new(),
            latest_snapshots: String::new(),
        };
        let report = crate::report::format_report_from(&result, None, &data);
        assert!(report.contains("Status: FAILURES DETECTED"), "{report}");
        assert!(
            report.contains("btrbk send/receive    OK"),
            "a recovery-OS failure is not btrbk's: {report}"
        );
        let outcome = BackupJobOutcome::Ran(result);
        assert_eq!(outcome.exit_code(), 3);
        assert!(
            outcome
                .finish_line(false)
                .1
                .contains(&format!("\nrecovery OS FAIL: {detail}"))
        );
    }

    #[test]
    fn a_run_that_selected_no_recovery_drive_reads_none() {
        let (result, asked, _) = run_recording(&live_options(), quiet_recording());
        assert!(asked.is_empty(), "{asked:?}");
        assert_eq!(result.recovery_os, RecoveryOsStep::NotSelected);
        assert_eq!(
            result.recovery_os.row(),
            "N/A  (no recovery drive in this run)"
        );
        assert_eq!(result.recovery_os.message_line(), "");
        let (_, line) = BackupJobOutcome::Ran(result).finish_line(false);
        assert!(!line.contains("recovery OS"), "{line}");
    }

    #[test]
    fn a_dry_run_says_it_would_record_the_recovery_drive_and_reads_nothing() {
        let config = mirror_live_config();
        let runner = Scripted::from_owned(vec![]);
        let asked = std::cell::Cell::new(0);
        let step = |_: &Config, _: &dyn ProgressCallback| {
            asked.set(asked.get() + 1);
            quiet_recording()
        };
        let env = StepEnv {
            recovery_os: &step,
            ..env(&runner)
        };
        let progress = TestProgress::new();
        let options = BackupOptions {
            dry_run: true,
            ..both_targets()
        };
        let result = run_backup_with(&config, &options, &progress, &env).unwrap();
        assert_eq!(asked.get(), 0);
        assert_eq!(result.recovery_os, RecoveryOsStep::NotSelected);
        assert!(logged(
            &progress,
            LogLevel::Info,
            "DRY RUN (incremental): would record the recovery OSes of recovery"
        ));
        // The counter-case: no recovery drive selected, nothing said.
        let progress = TestProgress::new();
        let options = BackupOptions {
            dry_run: true,
            ..live_options()
        };
        run_backup_with(&config, &options, &progress, &env).unwrap();
        assert!(
            !progress
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|(_, m)| m.contains("recovery OSes")),
        );
    }

    #[test]
    fn a_cancel_after_btrbk_names_the_recovery_os_record_as_done() {
        let config = mirror_live_config();
        let runner = Scripted::from_owned(vec![]);
        let env = env(&runner);
        for (boot_archive, want) in [
            (
                true,
                "cancelled after the recovery OS record; not done: boot subvolumes, index",
            ),
            (
                false,
                "cancelled after the recovery OS record; not done: index",
            ),
        ] {
            let progress = TestProgress::cancellable();
            progress.cancel.as_ref().unwrap().cancel();
            let options = BackupOptions {
                steps: BtrbkSteps::SendOnly,
                boot_archive,
                index_after: true,
                ..both_targets()
            };
            let result = run_backup_with(&config, &options, &progress, &env).unwrap();
            assert!(
                matches!(result.recovery_os, RecoveryOsStep::Ran(_)),
                "it ran before the boundary"
            );
            assert!(
                result.errors.contains(&want.to_string()),
                "{:?}",
                result.errors
            );
        }
    }

    #[test]
    fn a_cancel_during_the_snapshot_step_leaves_the_recovery_os_record_not_done() {
        let mut config = steps_config();
        config.targets[1].role = TargetRole::Mirror;
        let sources = labels(&["nvme-root", "nvme-vm", "hdd"]);
        let both = labels(&["primary-22tb", "recovery"]);
        let f = btrbk_filters(&config, Some(&sources), Some(&both), &TestProgress::new())
            .unwrap()
            .join(" ");
        // The snapshot step answers or fails, whichever: the cancel is the point.
        let scripted = Scripted::from_owned(vec![(
            btrbk(&format!("--format=raw --preserve-snapshots snapshot {f}")),
            0,
            String::new(),
        )]);
        let progress = TestProgress::cancellable();
        let runner = CancelDuringSnapshot {
            inner: &scripted,
            token: progress.cancel.as_ref().unwrap(),
        };
        let options = BackupOptions {
            index_after: true,
            ..Default::default()
        };
        let done = run_pipeline(
            &config,
            &options,
            BackupMode::Incremental,
            &sources,
            &both,
            &progress,
            &env(&runner),
        );
        assert_eq!(
            done.errors.last().map(String::as_str),
            Some("cancelled after the snapshot step; not done: send, recovery OS record, index"),
            "{:?}",
            done.errors
        );
        // And the step itself is then cancelled, not run.
        let asked = std::cell::Cell::new(0);
        let step = |_: &Config, _: &dyn ProgressCallback| {
            asked.set(asked.get() + 1);
            quiet_recording()
        };
        let env = StepEnv {
            recovery_os: &step,
            ..env(&scripted)
        };
        let progress = TestProgress::new();
        assert_eq!(
            recovery_os_step(&config, &both, true, &progress, &env),
            RecoveryOsStep::Cancelled
        );
        assert_eq!(
            RecoveryOsStep::Cancelled.row(),
            "N/A  (cancelled — not run)"
        );
        assert_eq!(RecoveryOsStep::Cancelled.message_line(), "");
        assert_eq!(asked.get(), 0);
        assert!(matches!(
            recovery_os_step(&config, &both, false, &progress, &env),
            RecoveryOsStep::Ran(_)
        ));
        assert_eq!(asked.get(), 1);
    }

    // -- recovery-os record ---------------------------------------------------

    /// `mirror_live_config` with a second recovery drive, `other`.
    fn two_drive_config() -> Config {
        let mut config = mirror_live_config();
        let mut other = config.targets.last().unwrap().clone();
        other.label = "other".into();
        other.mount = "/nonexistent/das/other".into();
        config.targets.push(other);
        config
    }

    fn target_labels(config: &Config) -> Vec<String> {
        config.targets.iter().map(|t| t.label.clone()).collect()
    }

    #[test]
    fn record_selects_every_recovery_drive_or_exactly_those_named() {
        let config = two_drive_config();
        let all = record_selection(&config, &[]).unwrap();
        assert_eq!(target_labels(&all), labels(&["recovery", "other"]));
        let one = record_selection(&config, &labels(&["other"])).unwrap();
        assert_eq!(target_labels(&one), labels(&["other"]));
        // Config order, whatever the order asked.
        let both = record_selection(&config, &labels(&["other", "recovery"])).unwrap();
        assert_eq!(target_labels(&both), labels(&["recovery", "other"]));
        assert_eq!(
            record_selection(&config, &labels(&["recovery", "nope"])).unwrap_err(),
            "no target 'nope' in the configuration"
        );
        assert_eq!(
            record_selection(&config, &labels(&["primary-22tb"])).unwrap_err(),
            "target 'primary-22tb' is not a recovery drive (role = \"mirror\")"
        );
        assert_eq!(
            record_selection(&live_config(), &[]).unwrap_err(),
            "no role = \"mirror\" target in the configuration"
        );
    }

    #[test]
    fn record_locks_take_the_backup_lock_then_maintenance_and_wait_for_neither() {
        let dir = tempfile::tempdir().unwrap();
        let single = dir.path().join("das-backup.lock");
        let maint = dir.path().join("das-maintenance.lock");
        let held = try_record_locks_at(&single, &maint, "test")
            .unwrap()
            .unwrap();
        // Both held: a second one defers on the backup lock, and never
        // reaches the maintenance lock.
        let why = try_record_locks_at(&single, &maint, "test")
            .unwrap()
            .err()
            .unwrap();
        assert!(why.starts_with("a backup is running ("), "{why}");
        drop(held);
        // The maintenance lock alone held (a scrub): defers on it, naming it,
        // and lets the backup lock go again.
        let scrub = MaintenanceHeld::try_acquire_at(&maint, "scrub")
            .unwrap()
            .unwrap();
        let why = try_record_locks_at(&single, &maint, "test")
            .unwrap()
            .err()
            .unwrap();
        assert!(
            why.starts_with(&format!(
                "the DAS maintenance lock {} is held by",
                maint.display()
            )),
            "{why}"
        );
        assert!(
            scrub::FileLock::try_acquire(&single).unwrap().is_some(),
            "the backup lock was let go"
        );
        // The backup lock alone held (a backup): the maintenance lock is
        // never touched.
        drop(scrub);
        let backup = scrub::FileLock::try_acquire(&single).unwrap().unwrap();
        assert!(
            try_record_locks_at(&single, &maint, "test")
                .unwrap()
                .is_err()
        );
        assert!(
            MaintenanceHeld::try_acquire_at(&maint, "x")
                .unwrap()
                .is_some(),
            "the maintenance lock was never taken"
        );
        drop(backup);
        assert!(
            try_record_locks_at(&single, &maint, "test")
                .unwrap()
                .is_ok()
        );
    }

    /// A scripted [`RecordHost`]: what it was asked, in order.
    struct FakeRecordHost {
        locks: Result<Result<(), String>, String>,
        mount: Result<(), String>,
        mounted: Vec<String>,
        verify: Result<(), String>,
        answer: recovery_os::Recording,
        left_mounted: Vec<String>,
        steps: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl FakeRecordHost {
        fn new() -> Self {
            Self {
                locks: Ok(Ok(())),
                mount: Ok(()),
                mounted: vec!["/proc".into(), "/nonexistent/das/other".into()],
                verify: Ok(()),
                answer: quiet_recording(),
                left_mounted: Vec::new(),
                steps: Default::default(),
            }
        }
        fn steps(&self) -> Vec<String> {
            self.steps.lock().unwrap().clone()
        }
        fn step(&self, s: String) {
            self.steps.lock().unwrap().push(s);
        }
    }

    impl RecordHost for FakeRecordHost {
        fn acquire_locks(&self) -> Result<Result<Box<dyn HoldsMaintenance>, String>, String> {
            self.step("locks".into());
            match &self.locks {
                Ok(Ok(())) => Ok(Ok(Box::new(MaintenanceHeld::assumed()))),
                Ok(Err(why)) => Ok(Err(why.clone())),
                Err(e) => Err(e.clone()),
            }
        }
        fn mount_targets(
            &self,
            drives: &Config,
            _: &dyn ProgressCallback,
            _: &MaintenanceHeld,
        ) -> Result<Box<dyn Release>, String> {
            self.step(format!("mount {}", target_labels(drives).join(",")));
            self.mount.clone()?;
            Ok(Box::new(FakeMounts {
                name: "drives",
                left: self.left_mounted.clone(),
                steps: self.steps.clone(),
                notes: Vec::new(),
            }))
        }
        fn is_mounted(&self, mount: &Path) -> bool {
            self.mounted.iter().any(|m| Path::new(m) == mount)
        }
        fn verify(
            &self,
            _: &Config,
            labels: &[String],
            _: &dyn ProgressCallback,
        ) -> Result<(), String> {
            self.step(format!("verify {}", labels.join(",")));
            self.verify.clone()
        }
        fn record(&self, drives: &Config, _: &dyn ProgressCallback) -> recovery_os::Recording {
            self.step(format!("record {}", target_labels(drives).join(",")));
            self.answer.clone()
        }
    }

    fn record_job(host: &FakeRecordHost, labels: &[String]) -> RecordOutcome {
        record_recovery_os_job(host, &two_drive_config(), labels, &TestProgress::new())
    }

    /// What the GUI's job shows when a record job ends: success exactly when
    /// the CLI would exit 0, and the line says which drive state it found.
    #[test]
    fn a_record_outcome_says_in_one_line_how_it_ended_and_is_a_success_only_at_exit_0() {
        let ok = record_job(&FakeRecordHost::new(), &labels(&["recovery"]));
        let (success, line) = ok.finish_line();
        assert!(success, "{line}");
        assert_eq!(line, "Recovery OS: OK  (nothing inspected)");
        // A stale or warned drive is a finding: still a success, as exit 0.
        let host = FakeRecordHost {
            answer: recording(RecordStatus::Warn, "stale"),
            ..FakeRecordHost::new()
        };
        let (success, line) = record_job(&host, &labels(&["other"])).finish_line();
        assert!(success);
        assert_eq!(line, "Recovery OS: WARN  (stale)");
        // A lock held: not a success, and nothing was mounted.
        let host = FakeRecordHost {
            locks: Ok(Err("a backup is running".into())),
            ..FakeRecordHost::new()
        };
        let (success, line) = record_job(&host, &[]).finish_line();
        assert!(!success);
        assert_eq!(line, "Deferred: a backup is running; nothing was mounted");
        // Could not start, and aborted: the reason, as the CLI prints it.
        let (success, line) = record_job(&FakeRecordHost::new(), &labels(&["nope"])).finish_line();
        assert!(!success);
        assert!(line.contains("'nope'"), "{line}");
        let host = FakeRecordHost {
            mount: Err("no drives found".into()),
            ..FakeRecordHost::new()
        };
        let (success, line) = record_job(&host, &[]).finish_line();
        assert!(!success);
        assert_eq!(line, "Mount failed: no drives found");
        // A failed recording, a drive not mounted, and a mount left behind are
        // each exit 3 and so a failure, and each is named.
        let host = FakeRecordHost {
            answer: recording(RecordStatus::Fail, "unreadable"),
            ..FakeRecordHost::new()
        };
        let (success, line) = record_job(&host, &[]).finish_line();
        assert!(!success);
        assert_eq!(line, "Recovery OS: FAIL  (unreadable)");
        let host = FakeRecordHost {
            mounted: vec!["/proc".into()],
            ..FakeRecordHost::new()
        };
        let (success, line) = record_job(&host, &[]).finish_line();
        assert!(!success);
        assert!(line.contains("not mounted: other"), "{line}");
        let host = FakeRecordHost {
            left_mounted: vec!["/proc".into()],
            ..FakeRecordHost::new()
        };
        let (success, line) = record_job(&host, &[]).finish_line();
        assert!(!success);
        assert!(line.contains("still mounted: /proc"), "{line}");
    }

    #[test]
    fn record_mounts_checks_reads_and_unmounts_in_that_order() {
        let host = FakeRecordHost::new();
        let outcome = record_job(&host, &[]);
        assert_eq!(
            host.steps(),
            [
                "locks",
                "mount recovery,other",
                "verify recovery,other",
                "record recovery,other",
                "release drives"
            ]
        );
        assert_eq!(outcome.exit_code(), 0);
        // A drive needing attention is a finding: still 0.
        let host = FakeRecordHost {
            answer: recording(RecordStatus::Warn, "stale"),
            ..FakeRecordHost::new()
        };
        assert_eq!(record_job(&host, &labels(&["other"])).exit_code(), 0);
        assert_eq!(
            host.steps(),
            [
                "locks",
                "mount other",
                "verify other",
                "record other",
                "release drives"
            ]
        );
    }

    #[test]
    fn record_refuses_an_unknown_label_before_any_lock() {
        let host = FakeRecordHost::new();
        let outcome = record_job(&host, &labels(&["recovery", "nope"]));
        assert!(
            matches!(&outcome, RecordOutcome::CouldNotStart(w) if w.contains("'nope'")),
            "{outcome:?}"
        );
        assert_eq!(outcome.exit_code(), 1);
        assert!(host.steps().is_empty(), "{:?}", host.steps());
    }

    #[test]
    fn record_defers_on_a_held_lock_and_could_not_start_on_a_lock_error() {
        let host = FakeRecordHost {
            locks: Ok(Err("a backup is running".into())),
            ..FakeRecordHost::new()
        };
        let outcome = record_job(&host, &[]);
        assert!(matches!(&outcome, RecordOutcome::Deferred(w) if w == "a backup is running"));
        assert_eq!(outcome.exit_code(), 75);
        assert_eq!(host.steps(), ["locks"], "nothing mounted");
        let host = FakeRecordHost {
            locks: Err("permission denied".into()),
            ..FakeRecordHost::new()
        };
        let outcome = record_job(&host, &[]);
        assert!(
            matches!(&outcome, RecordOutcome::CouldNotStart(w)
                if w == "could not take the locks: permission denied"),
            "{outcome:?}"
        );
        assert_eq!(outcome.exit_code(), 1);
        assert_eq!(host.steps(), ["locks"]);
    }

    #[test]
    fn record_stops_on_a_drive_that_will_not_mount_or_is_not_the_right_one() {
        let host = FakeRecordHost {
            mount: Err("no drives found".into()),
            ..FakeRecordHost::new()
        };
        let outcome = record_job(&host, &[]);
        assert!(
            matches!(&outcome, RecordOutcome::Aborted(w) if w == "Mount failed: no drives found")
        );
        assert_eq!(outcome.exit_code(), 3);
        // None mounted: nothing read, what was mounted given back.
        let host = FakeRecordHost {
            mounted: Vec::new(),
            ..FakeRecordHost::new()
        };
        let outcome = record_job(&host, &[]);
        assert!(
            matches!(&outcome, RecordOutcome::Aborted(w)
                if w == "no recovery drive is mounted (not mounted: recovery, other)"),
            "{outcome:?}"
        );
        assert_eq!(outcome.exit_code(), 3);
        assert_eq!(
            host.steps(),
            ["locks", "mount recovery,other", "release drives"]
        );
        // The wrong filesystem: refused, nothing read, unmounted, and a mount
        // left behind is said.
        let host = FakeRecordHost {
            verify: Err("recovery: wrong UUID".into()),
            left_mounted: vec!["/proc".into()],
            ..FakeRecordHost::new()
        };
        let outcome = record_job(&host, &[]);
        match &outcome {
            RecordOutcome::Aborted(w) => {
                assert!(
                    w.starts_with("refusing to record: recovery: wrong UUID; "),
                    "{w}"
                );
                assert!(w.contains("/proc"), "{w}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(outcome.exit_code(), 3);
        assert_eq!(
            host.steps(),
            [
                "locks",
                "mount recovery,other",
                "verify recovery,other",
                "release drives"
            ]
        );
    }

    #[test]
    fn record_reads_the_drives_that_mounted_and_fails_for_one_that_did_not() {
        let host = FakeRecordHost {
            mounted: vec!["/proc".into()],
            ..FakeRecordHost::new()
        };
        let outcome = record_job(&host, &[]);
        assert_eq!(
            host.steps(),
            [
                "locks",
                "mount recovery,other",
                "verify recovery",
                "record recovery,other",
                "release drives"
            ],
            "only the mounted one is checked; the reading says the other was not mounted"
        );
        match &outcome {
            RecordOutcome::Ran {
                not_mounted,
                still_mounted,
                ..
            } => {
                assert_eq!(not_mounted, &labels(&["other"]));
                assert!(still_mounted.is_empty());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(outcome.exit_code(), 3, "a drive asked for was not recorded");
    }

    #[test]
    fn record_fails_when_the_reading_fails_or_a_drive_is_left_mounted() {
        let host = FakeRecordHost {
            answer: recording(RecordStatus::Fail, "could not record the result: x"),
            ..FakeRecordHost::new()
        };
        assert_eq!(record_job(&host, &[]).exit_code(), 3);
        let host = FakeRecordHost {
            left_mounted: vec!["/proc".into()],
            ..FakeRecordHost::new()
        };
        let outcome = record_job(&host, &[]);
        assert!(
            matches!(&outcome, RecordOutcome::Ran { still_mounted, .. } if still_mounted == &["/proc"])
        );
        assert_eq!(outcome.exit_code(), 3);
    }

    #[test]
    fn the_system_record_host_reads_mount_state_and_refuses_a_bare_mount_point() {
        // Read-only probes of this machine: /proc/mounts, nothing mounted.
        let host = SystemRecordHost { job: "test".into() };
        assert!(host.is_mounted(Path::new("/proc")));
        assert!(!host.is_mounted(Path::new("/nonexistent/das/other")));
        let config = two_drive_config();
        let why = host
            .verify(&config, &labels(&["other"]), &TestProgress::new())
            .unwrap_err();
        assert!(why.contains("NOT a mount point"), "{why}");
    }

    // --- subvolume coverage on the CLI/GUI path (bd DAS-Backup-Manager-sp78.1) ---

    #[test]
    fn a_coverage_warning_is_a_warning_in_the_report_and_never_a_failure() {
        let host = FakeHost {
            sync_coverage: Some(dropped_coverage()),
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert!(outcome.success(), "{outcome:?}");
        assert_eq!(outcome.exit_code(), 0);
        let (ok, _) = outcome.finish_line(false);
        assert!(ok, "JobFinished success stays true");
        assert!(host.recorded.lock().unwrap()[0].success);
        let text = host.report_texts.lock().unwrap()[0].clone();
        assert!(text.contains("Status: COMPLETED WITH WARNINGS"), "{text}");
        assert!(
            text.contains(
                "  Subvolume sync        OK\n  Subvolume coverage    WARN  (1 subvolume/target \
                 pair no longer backed up)\n"
            ),
            "{text}"
        );

        // The counter: clean coverage is a clean report.
        let host = FakeHost::default();
        let (outcome, _) = job(&host, false);
        assert_eq!(outcome.exit_code(), 0);
        let text = host.report_texts.lock().unwrap()[0].clone();
        assert!(text.contains("Status: ALL OPERATIONS SUCCESSFUL"), "{text}");
        assert!(
            text.contains("  Subvolume coverage    OK  (3 subvolume/target pairs, none dropped)\n"),
            "{text}"
        );

        // A failure outranks the warning.
        let host = FakeHost {
            sync_failed: true,
            sync_coverage: Some(dropped_coverage()),
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert!(!outcome.success());
        let text = host.report_texts.lock().unwrap()[0].clone();
        assert!(text.contains("Status: FAILURES DETECTED"), "{text}");
    }

    /// Review round 1: the CLI's stdout and the GUI's JobFinished text read a
    /// clean success while the report said COMPLETED WITH WARNINGS. The
    /// coverage warning is a line of the finish text, as the recovery-OS and
    /// boot lines are; success and the exit code stay as they were. Unlike
    /// those, it is said on a dry run too: the drop is there whether or not
    /// anything was recorded.
    #[test]
    fn a_coverage_warning_is_a_line_of_the_finish_text() {
        let want = "subvolume coverage WARN: 1 subvolume/target pair no longer backed up";
        for dry_run in [false, true] {
            let host = FakeHost {
                sync_coverage: Some(dropped_coverage()),
                ..Default::default()
            };
            let (outcome, _) = job(&host, dry_run);
            let (ok, text) = outcome.finish_line(dry_run);
            assert!(ok, "still a success");
            assert_eq!(outcome.exit_code(), 0);
            assert!(text.lines().any(|l| l == want), "dry_run={dry_run}: {text}");
        }
        let host = FakeHost::default();
        let (outcome, _) = job(&host, false);
        let (_, text) = outcome.finish_line(false);
        assert!(!text.contains("subvolume coverage"), "{text}");
        let host = FakeHost {
            sync_coverage: None,
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        let (_, text) = outcome.finish_line(false);
        assert!(
            text.lines()
                .any(|l| l == "subvolume coverage WARN: not checked: subvolume sync could not run"),
            "{text}"
        );
    }

    #[test]
    fn a_sync_with_no_coverage_reports_it_not_checked() {
        let host = FakeHost {
            sync_coverage: None,
            ..Default::default()
        };
        let (outcome, _) = job(&host, false);
        assert_eq!(outcome.exit_code(), 0);
        let text = host.report_texts.lock().unwrap()[0].clone();
        assert!(text.contains("Status: COMPLETED WITH WARNINGS"), "{text}");
        assert!(
            text.contains(
                "  Subvolume coverage    WARN  (not checked: subvolume sync could not run)\n"
            ),
            "{text}"
        );
    }

    /// The host records the coverage check on a backup run; a manual step
    /// compares and writes nothing.
    #[test]
    fn the_host_records_coverage_and_a_manual_step_only_compares() {
        let dir = tempfile::tempdir().unwrap();
        let host = system_host(dir.path());
        assert_eq!(sync_fixture(dir.path()), host.config_path);
        let db = dir.path().join("index.db");
        let mut before = make_test_config();
        before.general.db_path = db.to_string_lossy().into_owned();
        let progress = TestProgress::new();
        // A dry run records nothing, whatever the host asks.
        let (_, sync) = host.sync(&before, true, &progress);
        assert!(!db.exists(), "a dry run created the database");
        assert_eq!(
            sync.coverage.as_ref().unwrap().recording,
            crate::coverage::Recording::DryRun
        );
        let (_, sync) = host.sync(&before, false, &progress);
        assert_eq!(
            sync.coverage.as_ref().unwrap().recording,
            crate::coverage::Recording::Recorded,
            "{}",
            sync.report
        );
        let recorded = crate::db::read_coverage_read_only(&db).unwrap().unwrap();
        assert_eq!(recorded.state.checks, 1);
        // `sync_for_manual_step` (the binding) compares the same database.
        let _ = sync_for_manual_step(&host.config_path, &before, &progress);
        assert_eq!(
            crate::db::read_coverage_read_only(&db).unwrap().unwrap(),
            recorded
        );
        let logs = progress.logs.lock().unwrap();
        assert!(
            logs.iter()
                .any(|(_, m)| m.contains("not recorded (only a backup run records)")),
            "the manual step compared: {logs:?}"
        );
    }

    #[test]
    fn a_coverage_warning_is_logged_as_a_warning_and_never_refuses_a_manual_step() {
        let dir = tempfile::tempdir().unwrap();
        let path = sync_fixture(dir.path());
        let progress = TestProgress::new();
        // A database that cannot be read: the check is not made, a WARN.
        let config = sync_for_manual_step_with(
            &path,
            &make_test_config(),
            "2026-10-02",
            &listing(&["@srv"]),
            &|_| true,
            dir.path(),
            &progress,
        )
        .expect("a coverage warning is no refusal");
        assert_eq!(config.sources[0].volume, "/ssd");
        let logs = progress.logs.lock().unwrap();
        assert!(
            logs.iter().any(|(level, msg)| *level == LogLevel::Warning
                && msg.starts_with("SUBVOLUME COVERAGE: WARN  (not checked: index database ")),
            "{logs:?}"
        );
        assert!(
            logs.iter()
                .any(|(level, msg)| *level == LogLevel::Warning && msg == "SUBVOLUME SYNC"),
            "the whole section is logged at warning level: {logs:?}"
        );
    }

    #[test]
    fn sync_before_backup_carries_the_coverage_into_the_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = sync_fixture(dir.path());
        let db = dir.path().join("index.db");
        let (_, sync) = sync_before_backup(
            &path,
            &make_test_config(),
            false,
            "2026-10-02",
            &listing(&["@srv"]),
            &|_| true,
            crate::adopt::CoverageMode::Record { db: &db },
            &TestProgress::new(),
        );
        let coverage = sync.coverage.expect("the section carries the check");
        assert_eq!(coverage.kind, crate::coverage::CoverageKind::NoBaseline);
        assert!(
            sync.report.ends_with(&coverage.section()),
            "{}",
            sync.report
        );
        // A sync that could not run carries none.
        let (_, sync) = sync_before_backup(
            &dir.path().join("absent.toml"),
            &make_test_config(),
            false,
            "2026-10-02",
            &listing(&["@srv"]),
            &|_| true,
            crate::adopt::CoverageMode::Record { db: &db },
            &TestProgress::new(),
        );
        assert_eq!(sync.coverage, None);
        assert!(sync.failed);
    }
}
